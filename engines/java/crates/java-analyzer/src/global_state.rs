//! 服务器的全部可变状态和主循环。
//!
//! 主线程只做三件事：收消息、应用变更、分发任务。所有分析都在线程池里对着不可变快照做，
//! 结果经 `Task` 通道送回主线程再发给客户端。新的编辑到来时，数据库会取消仍在进行的查询，
//! 对应的请求以 `ContentModified` 回复，由客户端重发。

use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use anyhow::Context;
use base_db::{ProjectGraph, SourceRootKind};
use crossbeam_channel::{select, unbounded, Receiver, Sender};
use ide::{Analysis, AnalysisHost, Change, FileChange, FileId, FileKind};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::{notification::Notification as _, request::Request as _, Url};
use project_model::LoadedProject;
use rustc_hash::{FxHashMap, FxHashSet};
use vfs::{ChangeKind, ChangedFile, LoadedFile, Vfs};

use crate::{
    config::Config,
    declared_roots, handlers,
    library_files::LibraryFiles,
    library_snapshot, library_usages, lsp_ext, project_classpath,
    proto::{self, Doc},
    server_capabilities,
    task_pool::{TaskPool, Tier},
    transport::{ClientId, ClientMap, Inbound},
};

/// 工作线程送回主线程的结果。
pub enum Task {
    Response(ClientId, Response),
    Diagnostics {
        url: Url,
        version: Option<i32>,
        diagnostics: Vec<lsp_types::Diagnostic>,
        /// 本次诊断要推给哪些客户端（各客户端的 pullDiagnostics 能力可能不同）
        clients: Vec<ClientId>,
    },
    ProjectLoaded(Box<ProjectLoad>),
    Primed {
        files: usize,
        symbols: usize,
        millis: u128,
    },
    /// 预热被编辑打断，需要重新开始
    PrimeCancelled,
    /// 自带的文件监听发现磁盘上的文件变了
    FilesChanged(Vec<PathBuf>),
    /// `findUsages` 的库类扫描结束：载入这些库文件再回答请求（`None`：没有要载入的）
    LibraryUsagesPlanned {
        request: Request,
        plan: Option<library_usages::Plan>,
    },
    /// 依赖库的源码包下载结束（`None` 表示没下载到）
    SourcesDownloaded {
        jar: PathBuf,
        sources: Option<PathBuf>,
    },
    /// `replaceLibraries` 的新类路径在后台建好了
    LibrariesBuilt {
        client: ClientId,
        id: RequestId,
        /// 发起构建时的 `library_build_generation`：对不上说明被更新的快照或重新导入取代了
        generation: u64,
        snapshot: library_snapshot::Snapshot,
        graph: Arc<ProjectGraph>,
        class_path: Arc<base_db::ClassPaths>,
        fingerprint: u64,
        path_changed: u32,
        missing: Vec<String>,
        unresolved: Vec<Url>,
    },
}

pub struct ProjectLoad {
    pub project: LoadedProject,
    pub class_path: base_db::ClassPaths,
    pub files: Vec<LoadedFile>,
    /// Spring 配置文件
    pub configs: Vec<LoadedFile>,
    /// 发起这次导入的客户端配置里的源码兜底编码
    pub fallback_encoding: Option<&'static vfs::Encoding>,
    /// 见 [`vfs::load_lombok_configs`]
    pub lombok_configs: Vec<String>,
}

/// 发到工作线程上的只读视图。
pub struct Snapshot {
    pub analysis: Analysis,
    pub config: Arc<Config>,
    pub lang: base_db::Lang,
    pub vfs: Arc<RwLock<Vfs>>,
    pub libraries: Arc<LibraryFiles>,
    pub semantic_tokens: Arc<proto::SemanticTokensCache>,
    pub signatures: Arc<RwLock<Signatures>>,
    /// semadex: where the class path isn't known completely.
    pub gaps: Arc<crate::gaps::Gaps>,
}

/// 打开的文件里签名被改过的声明（见 [`ide::SignatureTracker`]）。
pub type Signatures = FxHashMap<FileId, ide::SignatureTracker>;

impl Snapshot {
    pub fn file_id(&self, url: &Url) -> anyhow::Result<FileId> {
        let path = proto::url_to_path(url)?;
        let file_id = {
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            vfs.file_id(&path).with_context(|| {
                base_db::tr!("未知的文件: {}", "Unknown file: {}", path.display())
            })?
        };
        // Not an unknown file when cancelled: the caller's next query reports the cancellation
        Ok(self.analysis.semantic_file(file_id).unwrap_or(file_id))
    }

    pub fn url(&self, file_id: FileId) -> Option<Url> {
        let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
        proto::path_to_url(vfs.file_path(file_id)).ok()
    }

    pub fn doc(&self, file_id: FileId) -> anyhow::Result<Doc> {
        if self.analysis.file_text(file_id)?.is_none() {
            // 不归分析器管的文件（客户端交过来的其他 YAML 等）：按 VFS 里的文本回空结果
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            if let Some(text) = vfs.file_contents(file_id) {
                return Ok(Doc::new(text.clone(), self.config.encoding));
            }
        }
        let text = self.analysis.file_text(file_id)?.context(base_db::trs!(
            "文件不在数据库里",
            "The file is not in the database"
        ))?;
        let index = self.analysis.line_index(file_id)?.context(base_db::trs!(
            "文件不在数据库里",
            "The file is not in the database"
        ))?;
        Ok(Doc {
            text,
            index,
            encoding: self.config.encoding,
        })
    }
}

type ResponseHandler = fn(&mut GlobalState, Response);

type Resources = Arc<Vec<base_db::ResourceFile>>;

/// [`GlobalState::take_file_changes`] 的结果：文件变更、上次调用之后打开的文件、资源文件的新全集、
/// 是否有客户端没打开的文件变了。
type FileChanges = (
    Vec<(FileId, Option<FileChange>)>,
    Vec<FileId>,
    Option<Resources>,
    bool,
);

/// [`GlobalState::after_class_path_replaced`] 的结果：文件角色、文件变更、打开的文件、
/// 资源文件的新全集。
type ClassPathChanges = (
    Vec<(FileId, FileKind)>,
    Vec<(FileId, Option<FileChange>)>,
    Vec<FileId>,
    Option<Resources>,
);

/// 合并 `java-analyzer/springBeanMarkersChanged`、`java-analyzer/springAopMarkersChanged`、
/// `java-analyzer/springEventMarkersChanged`、`java-analyzer/springConfigAssociationsChanged`、
/// `workspace/diagnostic/refresh` 和类路径重建的时间窗口。测试里放宽，免得负载高时测试连发的几次修改被拆到两个窗口里。
pub(crate) const BEAN_MARKERS_CHANGED_DELAY: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_millis(300)
};
/// 还有请求在用快照、暂时不能释放旧缓存时，隔多久再试。
const RELEASE_REPLACED_RETRY: Duration = Duration::from_millis(200);
const LOAD_TOKEN: &str = "java-analyzer/load";
const INDEX_TOKEN: &str = "java-analyzer/index";

/// 这些文件变化后需要重新导入工程。
fn is_build_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        name,
        "pom.xml"
            | "build.gradle"
            | "build.gradle.kts"
            | "settings.gradle"
            | "settings.gradle.kts"
            | "gradle.properties"
            | "libs.versions.toml"
            | "java-analyzer.toml"
            | "MODULE.bazel"
            | "WORKSPACE"
            | "WORKSPACE.bazel"
            | "BUILD"
            | "BUILD.bazel"
            | "maven_install.json"
            | ".bazelrc"
            | "build.xml"
            | "ivy.xml"
            | "build.properties"
            | "project.yaml"
            | "module.yaml"
    ) || name.ends_with(".bzl")
        || name.ends_with(".module-template.yaml")
        || name == "maven.config" && path.parent().and_then(Path::file_name) == Some(".mvn".as_ref())
}

/// semadex: whether a build of Gradle or Maven writes such a file.
fn is_generated(path: &Path) -> bool {
    let mut parts = path.iter().filter_map(|part| part.to_str()).peekable();
    while let Some(part) = parts.next() {
        let is_output = match part {
            "build" => parts.peek() == Some(&"generated"),
            "target" => parts
                .peek()
                .is_some_and(|next| next.starts_with("generated-")),
            _ => false,
        };
        if is_output {
            return true;
        }
    }
    false
}

/// 重新导入之后 VFS 里不再属于新工程的文件：新加载的源文件、配置文件和依赖库物化出来的文件
/// 除外。打开着的文件也会列出来：调用方只清掉它的磁盘内容，覆盖层保留，编辑器关闭时按删除处理。
fn stale_paths(
    vfs: &Vfs,
    loaded: &FxHashSet<PathBuf>,
    is_library_path: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    vfs.iter()
        .filter(|(_, path)| !loaded.contains(*path) && !is_library_path(path))
        .map(|(_, path)| path.to_path_buf())
        .collect()
}

pub struct GlobalState {
    /// 所有客户端：编号 → 发回通道。stdio 模式下 0 号是主连接，daemon 模式下从 1 号起。
    clients: ClientMap,
    /// 当前正在处理哪个客户端的消息（后台任务没有当前客户端时为 `None`）
    current_client: Option<ClientId>,
    /// 每个客户端自己的配置：来自各自的 `initialize`/`initializationOptions`，可再被
    /// `didChangeConfiguration` 修改。共享 daemon 时不同窗口的选项互不影响。
    client_configs: FxHashMap<ClientId, Arc<Config>>,
    /// 每个客户端的界面语言
    client_langs: FxHashMap<ClientId, base_db::Lang>,
    /// 独立 daemon 模式：没有 stdio 主客户端，最后一个客户端断开后延迟退出
    daemon: bool,
    /// 引擎/后台任务使用的配置：stdio 模式是主客户端配置，daemon 模式是首个客户端的配置。
    /// 导入工程需要所有根共用的选项（例如 maven/gradle 开关），后台任务也用它。
    engine_config: Arc<Config>,
    /// daemon 中提供 `engine_config` 的客户端；该客户端改配置时同步引擎配置
    engine_client: Option<ClientId>,
    /// daemon 空闲多久后退出
    idle_timeout: Duration,
    /// daemon 当前空闲截止时间；有客户端在线时为 `None`
    idle_deadline: Option<Instant>,
    /// 代码/工作区变化发生在导入进行中时，记下触发重载的客户端配置
    reload_config: Option<Arc<Config>>,
    /// 每个客户端各自的请求队列：请求 id 由客户端生成，可能冲突
    req_queues: FxHashMap<ClientId, lsp_server::ReqQueue<(String, Instant), ResponseHandler>>,
    task_tx: Sender<Task>,
    task_rx: Receiver<Task>,
    pool: TaskPool,
    host: AnalysisHost,
    vfs: Arc<RwLock<Vfs>>,
    pub(crate) config: Arc<Config>,
    libraries: Arc<LibraryFiles>,
    semantic_tokens: Arc<proto::SemanticTokensCache>,
    /// 打开的文件里签名被改过的声明：按新签名更新用法时用来知道旧签名
    signatures: Arc<RwLock<Signatures>>,
    /// 工作区根目录；可以有多个（多根工作区）
    roots: Vec<PathBuf>,
    /// 每个客户端声明的根目录：某个根不再被任何客户端引用时卸载它对应的工程
    client_roots: FxHashMap<ClientId, Vec<PathBuf>>,
    /// 每个打开的文件由哪些客户端打开：最后一个关闭或断开时才放掉编辑器里的文本
    open_by: FxHashMap<PathBuf, FxHashSet<ClientId>>,
    /// 已经从工作区移除、等下一次工程导入完成后清掉的根
    unload_roots: Vec<PathBuf>,
    project: Arc<ProjectGraph>,
    /// 导入得到的工程模型，不含 `library_snapshot` 里的外部库
    base_project: Arc<ProjectGraph>,
    /// 客户端通过 `java-analyzer/replaceLibraries` 提供的外部库
    library_snapshot: library_snapshot::Snapshot,
    /// 外部库容器内容的指纹：路径没变但目录重新编译过时用来判断是否需要重建类路径
    managed_fingerprint: Option<u64>,
    /// `replaceLibraries` 类路径构建的代号：新请求或重新导入后，旧的后台构建结果作废
    library_build_generation: u64,
    class_path: Arc<base_db::ClassPaths>,
    /// 各源码根的源文件编码：从磁盘读没在编辑器里打开的源文件时用
    source_encodings: vfs::SourceEncodings,
    build_files: Vec<PathBuf>,
    /// semadex: where the class path isn't known completely.
    gaps: Arc<crate::gaps::Gaps>,
    /// 编辑器里打开着的文件及其版本号
    open_files: FxHashMap<FileId, i32>,
    /// 刚在编辑器里打开、还没告诉分析层的 Java 文件（见 [`ide::Change::opened`]）
    pending_opens: Vec<FileId>,
    /// 没放进数据库的文件：见 [`Vfs::duplicate_spellings`]
    duplicate_spellings: FxHashSet<FileId>,
    loading: bool,
    reload_requested: bool,
    priming: bool,
    /// 已经发过 `shutdown` 的客户端：只拒绝它自己的后续请求，不影响其他窗口
    shutting_down: FxHashSet<ClientId>,
    /// 什么时候发 `java-analyzer/springBeanMarkersChanged`：这之前的修改合并成一次通知
    bean_markers_changed_at: Option<Instant>,
    /// 什么时候发 `java-analyzer/springAopMarkersChanged`：这之前的修改合并成一次通知
    aop_markers_changed_at: Option<Instant>,
    /// 什么时候发 `java-analyzer/springEventMarkersChanged`：这之前的修改合并成一次通知
    event_markers_changed_at: Option<Instant>,
    /// 什么时候发 `java-analyzer/springConfigAssociationsChanged`：这之前的修改合并成一次通知
    config_associations_changed_at: Option<Instant>,
    /// 什么时候发 `workspace/diagnostic/refresh`：自带的监听器每个文件一个事件，合并成一次请求
    diagnostic_refresh_at: Option<Instant>,
    /// 什么时候重建类路径：构建工具一次会覆盖很多依赖包，合并成一次重建
    class_path_refresh_at: Option<Instant>,
    /// 什么时候再试着释放被取代的旧缓存（见 [`Self::release_replaced_results`]）
    release_replaced_at: Option<Instant>,
    /// 客户端不支持动态注册文件监听时的兜底监听器
    watcher: Option<notify::RecommendedWatcher>,
    /// 打开时为空、等工程导入完再填初始内容的 `.java` 文件，以及打开它的客户端
    /// （初始内容模板/applyEdit 能力按该客户端的配置来）
    pending_skeletons: Vec<(PathBuf, ClientId)>,
    /// 已经填过初始内容的文件（清空后重新打开不再填）
    skeleton_done: rustc_hash::FxHashSet<PathBuf>,
    /// 排队下载源码包的 jar；一次只下载一个
    source_downloads: Vec<PathBuf>,
    downloading_sources: bool,
    /// 客户端用 `java-analyzer/attachSources` 挂上的源码包：jar → 源码包，重新导入工程后再挂上
    attached_sources: FxHashMap<PathBuf, PathBuf>,
    /// 工程导入期间收到、要等导入完成再处理的请求（结果依赖完整的类路径）；
    /// 记录发起它的客户端，shutdown 时只拒绝该客户端自己的延迟请求
    deferred_requests: Vec<(ClientId, Request)>,
    /// 为 `findUsages` 临时载入数据库的库文件：请求回答之后卸掉
    library_scans: FxHashMap<RequestId, LibraryScan>,
    /// 临时载入的库文件被几个搜索用着
    library_loads: FxHashMap<PathBuf, usize>,
}

/// 一次 `findUsages` 搜索临时载入的库文件。
struct LibraryScan {
    loaded: Vec<PathBuf>,
    /// 库类都载入了（没有超过上限）
    complete: bool,
}

impl GlobalState {
    fn empty(config: Arc<Config>, clients: ClientMap) -> GlobalState {
        let (task_tx, task_rx) = unbounded();
        GlobalState {
            clients,
            current_client: None,
            client_configs: FxHashMap::default(),
            client_langs: FxHashMap::default(),
            daemon: false,
            engine_config: config.clone(),
            engine_client: None,
            idle_timeout: Duration::ZERO,
            idle_deadline: None,
            reload_config: None,
            req_queues: FxHashMap::default(),
            task_tx,
            task_rx,
            pool: TaskPool::new(),
            host: AnalysisHost::new(),
            vfs: Arc::new(RwLock::new(Vfs::default())),
            config,
            libraries: Arc::new(LibraryFiles::new()),
            semantic_tokens: Arc::default(),
            signatures: Arc::default(),
            roots: Vec::new(),
            client_roots: FxHashMap::default(),
            open_by: FxHashMap::default(),
            unload_roots: Vec::new(),
            project: Arc::new(ProjectGraph::default()),
            base_project: Arc::new(ProjectGraph::default()),
            library_snapshot: library_snapshot::Snapshot::default(),
            managed_fingerprint: None,
            library_build_generation: 0,
            class_path: Arc::new(base_db::ClassPaths::default()),
            source_encodings: vfs::SourceEncodings::default(),
            build_files: Vec::new(),
            gaps: Arc::default(),
            open_files: FxHashMap::default(),
            pending_opens: Vec::new(),
            duplicate_spellings: FxHashSet::default(),
            loading: false,
            reload_requested: false,
            priming: false,
            shutting_down: FxHashSet::default(),
            bean_markers_changed_at: None,
            aop_markers_changed_at: None,
            event_markers_changed_at: None,
            config_associations_changed_at: None,
            diagnostic_refresh_at: None,
            class_path_refresh_at: None,
            release_replaced_at: None,
            watcher: None,
            pending_skeletons: Vec::new(),
            skeleton_done: Default::default(),
            source_downloads: Vec::new(),
            downloading_sources: false,
            attached_sources: FxHashMap::default(),
            deferred_requests: Vec::new(),
            library_scans: FxHashMap::default(),
            library_loads: FxHashMap::default(),
        }
    }

    pub fn new(
        sender: Sender<Message>,
        config: Config,
        roots: Vec<PathBuf>,
        clients: ClientMap,
    ) -> GlobalState {
        // 0 号客户端就是当前 stdio 连接本身
        clients.lock().unwrap().insert(ClientId(0), sender);
        let config = Arc::new(config);
        let mut state = Self::empty(config.clone(), clients);
        state.current_client = Some(ClientId(0));
        state.engine_client = Some(ClientId(0));
        state.client_langs.insert(ClientId(0), base_db::lang());
        state.client_configs.insert(ClientId(0), config);
        state.client_roots.insert(ClientId(0), roots.clone());
        state.roots = roots;
        state
    }

    /// 独立 daemon：没有任何 stdio 主客户端，等窗口通过 socket 接入。
    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn new_daemon(config: Config, clients: ClientMap, idle_timeout: Duration) -> GlobalState {
        let config = Arc::new(config);
        let mut state = Self::empty(config, clients);
        state.daemon = true;
        state.idle_timeout = idle_timeout;
        state.idle_deadline = Some(Instant::now() + idle_timeout);
        state
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            analysis: self.host.analysis(),
            config: self.config.clone(),
            lang: base_db::lang(),
            vfs: self.vfs.clone(),
            libraries: self.libraries.clone(),
            semantic_tokens: self.semantic_tokens.clone(),
            signatures: self.signatures.clone(),
            gaps: self.gaps.clone(),
        }
    }

    /// 针对某个客户端生成的快照：配置和界面语言都取该客户端自己的。
    fn snapshot_for(&self, client: ClientId) -> Snapshot {
        let mut snapshot = self.snapshot();
        if let Some(config) = self.client_configs.get(&client) {
            snapshot.config = config.clone();
        }
        snapshot.lang = self
            .client_langs
            .get(&client)
            .copied()
            .unwrap_or_else(base_db::lang);
        snapshot
    }

    pub fn run(
        mut self,
        connection: Option<Connection>,
        inbound_rx: Option<Receiver<Inbound>>,
    ) -> anyhow::Result<()> {
        self.register_watchers();
        self.start_project_load();
        // 共享模式下才有第 1 个及以后的连接；原模式用一个永不触发的通道占位。
        let never_rx = crossbeam_channel::never::<Inbound>();
        let inbound = inbound_rx.as_ref().unwrap_or(&never_rx);
        // 主连接（第一个窗口的 stdin）断开后，只要还有共享连接就继续服务。
        let never_msg = crossbeam_channel::never::<Message>();
        let mut primary_alive = connection.is_some();

        loop {
            if self.daemon {
                if self.clients.lock().unwrap().is_empty() {
                    // 最后一个客户端断开后开始空闲倒计时；有新客户端连上会取消
                    if self.idle_deadline.is_none() {
                        self.idle_deadline = Some(Instant::now() + self.idle_timeout);
                    }
                } else {
                    self.idle_deadline = None;
                }
            }
            let primary = match (&connection, primary_alive) {
                (Some(connection), true) => &connection.receiver,
                _ => &never_msg,
            };
            let bean_markers_timer = match self.bean_markers_changed_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let aop_markers_timer = match self.aop_markers_changed_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let event_markers_timer = match self.event_markers_changed_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let config_associations_timer = match self.config_associations_changed_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let diagnostic_refresh_timer = match self.diagnostic_refresh_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let class_path_refresh_timer = match self.class_path_refresh_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let release_replaced_timer = match self.release_replaced_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let idle_timer = match self.idle_deadline {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            select! {
                recv(primary) -> message => {
                    let Ok(message) = message else {
                        primary_alive = false;
                        self.remove_client(ClientId(0));
                        if self.clients.lock().unwrap().is_empty() {
                            return Ok(());
                        }
                        continue;
                    };
                    match message {
                        Message::Request(request) => self.on_request(request),
                        Message::Notification(notification) => {
                            if notification.method == lsp_types::notification::Exit::METHOD {
                                // 主窗口退出：其他共享窗口还活着就继续服务
                                primary_alive = false;
                                self.remove_client(ClientId(0));
                                if self.clients.lock().unwrap().is_empty() {
                                    return Ok(());
                                }
                                continue;
                            }
                            self.on_notification(notification);
                        }
                        Message::Response(response) => self.on_client_response(response),
                    }
                }
                recv(inbound) -> message => {
                    if let Ok(inbound) = message {
                        self.dispatch_inbound(inbound);
                        if !self.daemon
                            && !primary_alive
                            && inbound_rx.is_some()
                            && self.clients.lock().unwrap().is_empty()
                        {
                            return Ok(());
                        }
                    }
                }
                recv(self.task_rx) -> task => {
                    if let Ok(task) = task {
                        self.on_task(task);
                    }
                }
                recv(bean_markers_timer) -> _ => {
                    self.bean_markers_changed_at = None;
                    self.notify_clients_where::<lsp_ext::SpringBeanMarkersChanged>(
                        serde_json::json!({}),
                        |cfg| cfg.spring_bean_markers_changed,
                    );
                }
                recv(aop_markers_timer) -> _ => {
                    self.aop_markers_changed_at = None;
                    self.notify_clients_where::<lsp_ext::SpringAopMarkersChanged>(
                        serde_json::json!({}),
                        |cfg| cfg.spring_aop_markers_changed,
                    );
                }
                recv(event_markers_timer) -> _ => {
                    self.event_markers_changed_at = None;
                    self.notify_clients_where::<lsp_ext::SpringEventMarkersChanged>(
                        serde_json::json!({}),
                        |cfg| cfg.spring_event_markers_changed,
                    );
                }
                recv(config_associations_timer) -> _ => {
                    self.config_associations_changed_at = None;
                    self.notify_clients_where::<lsp_ext::SpringConfigAssociationsChanged>(
                        serde_json::json!({}),
                        |cfg| cfg.spring_config_associations_changed,
                    );
                }
                recv(diagnostic_refresh_timer) -> _ => {
                    self.diagnostic_refresh_at = None;
                    self.request_clients_where::<lsp_types::request::WorkspaceDiagnosticRefresh>(
                        (),
                        |cfg| cfg.pull_diagnostics && cfg.diagnostic_refresh,
                    );
                }
                recv(class_path_refresh_timer) -> _ => {
                    self.class_path_refresh_at = None;
                    self.reload_class_path();
                }
                recv(release_replaced_timer) -> _ => self.release_replaced_results(),
                recv(idle_timer) -> _ => {
                    if self.clients.lock().unwrap().is_empty() {
                        tracing::info!(
                            "daemon 空闲超时（{} ms），退出",
                            self.idle_timeout.as_millis()
                        );
                        return Ok(());
                    }
                    self.idle_deadline = None;
                }
            }
            self.process_changes();
            self.download_wanted_sources();
        }
    }

    /// 按所有客户端声明的根重算工作区根：返回是否有新增根、以及不再被引用的根。
    fn sync_roots(&mut self) -> (bool, Vec<PathBuf>) {
        let mut clients: Vec<ClientId> = self.client_roots.keys().copied().collect();
        clients.sort();
        let mut union: Vec<PathBuf> = Vec::new();
        for client in clients {
            for root in &self.client_roots[&client] {
                if !union.contains(root) {
                    union.push(root.clone());
                }
            }
        }
        let added = union.iter().any(|root| !self.roots.contains(root));
        let removed: Vec<PathBuf> = self
            .roots
            .iter()
            .filter(|root| !union.contains(root))
            .cloned()
            .collect();
        self.roots.retain(|root| union.contains(root));
        for root in union {
            if !self.roots.contains(&root) {
                self.roots.push(root);
            }
        }
        (added, removed)
    }

    /// 根被移除后先停掉旧监听器，等下一次工程导入完成再清理；免得旧监听器把已移除根下的文件又加回来。
    fn queue_unload(&mut self, roots: Vec<PathBuf>) {
        if roots.is_empty() {
            return;
        }
        self.watcher = None;
        for root in roots {
            if !self.unload_roots.contains(&root) {
                self.unload_roots.push(root);
            }
        }
    }

    /// 一个客户端不再打开这个文件；没有别的客户端开着它时，放掉编辑器里的文本，回到磁盘内容。
    fn release_open(&mut self, path: &Path, client: ClientId) {
        if let Some(owners) = self.open_by.get_mut(path) {
            owners.remove(&client);
            if !owners.is_empty() {
                return;
            }
            self.open_by.remove(path);
        }
        // 源码目录里的文件回到磁盘上的当前内容。VFS 的磁盘侧可能是旧的：打开之后才建的文件
        // 不一定有监听事件，磁盘侧还是空的，关闭会被当成删除。
        if self.project.source_root_of(path).is_some() {
            let contents = self.read_from_disk(path);
            self.vfs_mut().set_disk_contents(path, contents);
        }
        let file_id = self.vfs_mut().set_overlay(path, None);
        self.open_files.remove(&file_id);
        self.signatures
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&file_id);
        if let Ok(url) = proto::path_to_url(path) {
            self.semantic_tokens.remove(&url);
        }
    }

    /// 移除一个已断开的客户端及其会话状态；它声明的根不再被引用时触发卸载并重载剩余工程。
    fn remove_client(&mut self, client: ClientId) {
        let open: Vec<PathBuf> = self
            .open_by
            .iter()
            .filter(|(_, owners)| owners.contains(&client))
            .map(|(path, _)| path.clone())
            .collect();
        for path in open {
            self.release_open(&path, client);
        }
        self.clients.lock().unwrap().remove(&client);
        self.req_queues.remove(&client);
        self.shutting_down.remove(&client);
        self.client_configs.remove(&client);
        self.client_langs.remove(&client);
        let mut engine_reload = false;
        if self.engine_client == Some(client) {
            // 提供引擎配置的窗口断开了：改由仍在线的一个窗口提供，全部断开时等新窗口
            // initialize 重新指定。否则新窗口沿用旧窗口的 JDK/编码等设置。
            let previous_engine = self.engine_config.clone();
            // 只从已 initialize、有自己配置的在线客户端中选下一个引擎。刚连上但还没
            // initialize 的窗口不算：否则它会被误记为 engine，等它 initialize 时不再
            // 触发引擎配置切换和工程重载，新窗口会沿用旧窗口的 JDK / Maven 设置。
            let next = {
                let clients = self.clients.lock().unwrap();
                self.client_configs
                    .keys()
                    .copied()
                    .filter(|client| clients.contains_key(client))
                    .min()
            };
            self.engine_client = next;
            if let Some(next) = next {
                if let Some(config) = self.client_configs.get(&next).cloned() {
                    self.engine_config = config.clone();
                    // 当前正在处理的是离开窗口的消息，先切到新引擎的配置和语言，
                    // 这样随后触发的工程重载会用新引擎的设置。
                    self.config = config.clone();
                    config.apply_project_model_settings();
                    if let Some(&lang) = self.client_langs.get(&next) {
                        base_db::set_lang(lang);
                    }
                    engine_reload = config.project_model_differs_from(&previous_engine);
                }
            } else {
                self.config = self.engine_config.clone();
            }
        }
        let had_roots = self.client_roots.remove(&client).is_some();
        if self.daemon && self.clients.lock().unwrap().is_empty() {
            // daemon 先留着：等空闲超时再退出。期间重开的窗口（同一根）可直接复用已导入
            // 工程；只有新客户端声明不同根时，`sync_roots` 才会把旧根卸载。
            return;
        }
        let mut reload = engine_reload;
        if had_roots {
            let (_added, removed) = self.sync_roots();
            if !removed.is_empty() {
                self.queue_unload(removed);
                reload = true;
            }
        }
        if reload && !self.clients.lock().unwrap().is_empty() {
            if engine_reload {
                self.reload_config = Some(self.engine_config.clone());
            }
            self.start_project_load();
        }
    }

    /// 某个客户端自己的配置。
    fn client_config(&self, client: ClientId) -> Option<&Config> {
        self.client_configs
            .get(&client)
            .map(|config| config.as_ref())
    }

    /// 是否至少有一个（或 stdio 模式下只有一个）客户端满足配置条件。
    fn any_client_config(&self, predicate: impl Fn(&Config) -> bool) -> bool {
        let clients = self.clients.lock().unwrap();
        if clients.is_empty() {
            return !self.daemon && predicate(&self.config);
        }
        clients
            .keys()
            .any(|client| self.client_config(*client).is_some_and(&predicate))
    }

    /// 处理来自共享连接（daemon 下所有连接都是共享连接）的消息。
    fn dispatch_inbound(&mut self, inbound: Inbound) {
        let Inbound::Message(client, message) = inbound else {
            if let Inbound::Closed(client) = inbound {
                self.remove_client(client);
            }
            return;
        };
        // 处理这条消息期间，按该客户端自己的配置/语言运行；结束后恢复原状。
        let previous_client = self.current_client;
        let previous_config = self.config.clone();
        let previous_lang = base_db::lang();
        self.current_client = Some(client);
        if let Some(config) = self.client_configs.get(&client) {
            self.config = config.clone();
        }
        if let Some(&lang) = self.client_langs.get(&client) {
            base_db::set_lang(lang);
        }
        match message {
            Message::Request(request) => {
                if request.method == lsp_types::request::Initialize::METHOD {
                    self.on_secondary_initialize(client, request);
                } else {
                    self.on_request(request);
                }
            }
            Message::Notification(notification) => {
                if notification.method == lsp_types::notification::Exit::METHOD {
                    self.remove_client(client);
                } else {
                    self.on_notification(notification);
                }
            }
            Message::Response(response) => self.on_client_response(response),
        }
        self.current_client = previous_client;
        let mut restore_lang = previous_lang;
        if self.daemon && previous_client.is_none() {
            // 空闲时或处理完客户端消息后，回到在线引擎客户端（或仍保留的引擎配置）的配置/语言
            self.config = self.engine_config.clone();
            if let Some(lang) = self
                .engine_client
                .and_then(|client| self.client_langs.get(&client).copied())
            {
                restore_lang = lang;
            }
        } else {
            self.config = previous_config;
        }
        base_db::set_lang(restore_lang);
    }

    /// 后加入的窗口的 `initialize`：不新建分析状态，只把自己的根并入共享工作区，
    /// 同时读取并保存该客户端自己的 capabilities / initializationOptions / locale。
    fn on_secondary_initialize(&mut self, client: ClientId, request: Request) {
        let request_id = request.id.clone();
        let result = self.initialize_secondary(client, request);
        let response = match result {
            Ok(result) => Response {
                id: request_id,
                result: Some(result),
                error: None,
            },
            Err(err) => Response {
                id: request_id,
                result: None,
                error: Some(lsp_server::ResponseError {
                    code: ErrorCode::InternalError as i32,
                    message: format!("{err:#}"),
                    data: None,
                }),
            },
        };
        let sender = self.clients.lock().unwrap().get(&client).cloned();
        tracing::info!(
            "次级 initialize 回复: client={client:?}, sender_found={}, id={:?}",
            sender.is_some(),
            response.id
        );
        if let Some(sender) = sender {
            let _ = sender.send(Message::Response(response));
        }
        // 该客户端支持动态注册文件监听时，请它监听工作区变化（每个客户端各自注册）
        if self
            .client_config(client)
            .is_some_and(|c| c.dynamic_watchers)
        {
            self.register_watchers_for(client);
        }
    }

    fn initialize_secondary(
        &mut self,
        client: ClientId,
        request: Request,
    ) -> anyhow::Result<serde_json::Value> {
        let raw_caps = request
            .params
            .get("capabilities")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let params: lsp_types::InitializeParams = serde_json::from_value(request.params)?;
        let mut config = Config::new(
            &params.capabilities,
            &raw_caps,
            params.initialization_options.clone(),
        );
        config.client_name = params.client_info.as_ref().map(|info| info.name.clone());
        let capabilities = server_capabilities(&config)?;
        let config = Arc::new(config);
        let lang = base_db::lang_of_locale(params.locale.as_deref());
        base_db::set_lang(lang);
        self.client_langs.insert(client, lang);
        self.client_configs.insert(client, config.clone());
        self.config = config.clone();
        // 引擎配置提供者（daemon 里首个在线的窗口）决定全进程共用的工程导入选项。
        // 空闲后重连时如果它换了一组导入选项（JDK/编码/Maven/Gradle），旧工程要按新配置重载。
        let was_engine = self.engine_client.is_none();
        let previous_engine = self.engine_config.clone();
        if was_engine {
            self.engine_client = Some(client);
            self.engine_config = config.clone();
            config.apply_project_model_settings();
        }
        let engine_reload = was_engine && config.project_model_differs_from(&previous_engine);
        // 没有声明根的窗口不带来工程：daemon 的当前目录是最早那个窗口的，和它无关
        self.client_roots.insert(client, declared_roots(&params));
        let (added, removed) = self.sync_roots();
        let changed = added || !removed.is_empty();
        if !removed.is_empty() {
            self.queue_unload(removed);
        }
        if changed || engine_reload {
            if engine_reload {
                self.reload_config = Some(config.clone());
            }
            // 首次导入会把 begin 广播给所有窗口，导入完成时 end 也广播。
            let was_loading = self.loading;
            self.start_project_load();
            if was_loading {
                // 这次根只是并进了正在进行的导入：新窗口错过了 begin，补一条给它。
                self.start_progress_for(
                    client,
                    LOAD_TOKEN,
                    base_db::trs!("导入工程", "Importing project"),
                );
            }
        } else if self.loading {
            // 别的窗口已经触发了全量导入：让这个窗口也看到正在导入，避免它一直等。
            self.start_progress_for(
                client,
                LOAD_TOKEN,
                base_db::trs!("导入工程", "Importing project"),
            );
        } else if config.work_done_progress {
            // 工程早已导入完成：补一对 begin/end，让窗口的导入提示能收尾。
            self.start_progress_for(
                client,
                LOAD_TOKEN,
                base_db::trs!("导入工程", "Importing project"),
            );
            self.notify_to::<lsp_types::notification::Progress>(
                client,
                lsp_types::ProgressParams {
                    token: lsp_types::NumberOrString::String(LOAD_TOKEN.to_owned()),
                    value: lsp_types::ProgressParamsValue::WorkDone(
                        lsp_types::WorkDoneProgress::End(lsp_types::WorkDoneProgressEnd {
                            message: None,
                        }),
                    ),
                },
            );
        }
        Ok(serde_json::json!({
            "capabilities": capabilities,
            "serverInfo": { "name": "java-analyzer", "version": env!("CARGO_PKG_VERSION") },
        }))
    }

    // ------------------------------------------------------------------
    // 发送
    // ------------------------------------------------------------------

    fn send(&self, message: Message) {
        // 优先发给当前正在处理的客户端；客户端断开后发送会失败。stdio 模式下最后回退到
        // 0 号主连接；daemon 模式下后台任务没有当前客户端，就不发给任何人（需要广播的
        // 调用方会显式用 notify_all / notify_clients_where）。
        let sender = {
            let clients = self.clients.lock().unwrap();
            self.current_client
                .and_then(|client| clients.get(&client))
                .or_else(|| clients.get(&ClientId(0)))
                .cloned()
        };
        if let Some(sender) = sender {
            let _ = sender.send(message);
        }
    }

    /// 当前客户端的请求队列。请求 id 是客户端本地的，多个窗口之间可能重复。
    fn req_queue(&mut self) -> &mut lsp_server::ReqQueue<(String, Instant), ResponseHandler> {
        let client = self.current_client.unwrap_or(ClientId(0));
        self.req_queues.entry(client).or_default()
    }

    pub(crate) fn notify<N: lsp_types::notification::Notification>(&self, params: N::Params) {
        let params = serde_json::to_value(params).unwrap_or(serde_json::Value::Null);
        self.send(Message::Notification(Notification {
            method: N::METHOD.to_owned(),
            params,
        }));
    }

    /// 定向通知：只发给指定客户端。
    fn notify_to<N: lsp_types::notification::Notification>(
        &self,
        client: ClientId,
        params: N::Params,
    ) {
        let params = serde_json::to_value(params).unwrap_or(serde_json::Value::Null);
        self.send_to(
            client,
            Message::Notification(Notification {
                method: N::METHOD.to_owned(),
                params,
            }),
        );
    }

    fn request<R: lsp_types::request::Request>(
        &mut self,
        params: R::Params,
        handler: ResponseHandler,
    ) {
        let request = self
            .req_queue()
            .outgoing
            .register(R::METHOD.to_owned(), params, handler);
        self.send(Message::Request(request));
    }

    /// 定向请求：发给指定客户端，响应回到该客户端的 outgoing 队列。
    fn request_to<R: lsp_types::request::Request>(
        &mut self,
        client: ClientId,
        params: R::Params,
        handler: ResponseHandler,
    ) {
        let request = self
            .req_queues
            .entry(client)
            .or_default()
            .outgoing
            .register(R::METHOD.to_owned(), params, handler);
        self.send_to(client, Message::Request(request));
    }

    /// 回复一个请求。已经被取消（并回复过）的请求不再回复。
    fn respond(&mut self, response: Response) {
        let completed = self.req_queue().incoming.complete(&response.id);
        if let Some((method, start)) = completed {
            tracing::debug!("{method} 耗时 {:?}", start.elapsed());
            self.send(Message::Response(response));
        }
    }

    /// 把响应发回发起请求的客户端（工作线程的回复用这个，避免误发到当前客户端）。
    fn respond_to(&mut self, client: ClientId, response: Response) {
        let completed = self
            .req_queues
            .entry(client)
            .or_default()
            .incoming
            .complete(&response.id);
        if let Some((method, start)) = completed {
            tracing::debug!("{method} 耗时 {:?}", start.elapsed());
            self.send_to(client, Message::Response(response));
        }
    }

    /// 向指定客户端发送消息。客户端断开后发送会失败，主循环随后因接收端关闭而退出。
    fn send_to(&self, client: ClientId, message: Message) {
        // 严格按目标客户端发送；客户端已断开就丢弃，不能回退到 0 号主连接，
        // 否则 stdio+shared 混合模式下会把次级窗口的响应/通知错发给主窗口。
        let sender = self.clients.lock().unwrap().get(&client).cloned();
        if let Some(sender) = sender {
            let _ = sender.send(message);
        }
    }

    /// 通知所有客户端：共享工作区时诊断等结果要广播，不能只发给主窗口。
    fn notify_all<N: lsp_types::notification::Notification>(&self, params: N::Params) {
        let params = serde_json::to_value(params).unwrap_or(serde_json::Value::Null);
        let message = Message::Notification(Notification {
            method: N::METHOD.to_owned(),
            params,
        });
        let senders: Vec<Sender<Message>> =
            self.clients.lock().unwrap().values().cloned().collect();
        for sender in senders {
            let _ = sender.send(message.clone());
        }
    }

    /// 只发给满足配置条件的客户端（各客户端 capabilities/options 可能不同）。
    fn notify_clients_where<N: lsp_types::notification::Notification>(
        &self,
        params: N::Params,
        allowed: impl Fn(&Config) -> bool,
    ) {
        let params = serde_json::to_value(params).unwrap_or(serde_json::Value::Null);
        let message = Message::Notification(Notification {
            method: N::METHOD.to_owned(),
            params,
        });
        let senders: Vec<Sender<Message>> = {
            let clients = self.clients.lock().unwrap();
            clients
                .iter()
                .filter(|(client, _)| self.client_config(**client).is_some_and(&allowed))
                .map(|(_, sender)| sender.clone())
                .collect()
        };
        for sender in senders {
            let _ = sender.send(message.clone());
        }
    }

    pub(crate) fn show_message(&self, typ: lsp_types::MessageType, message: String) {
        if self.current_client.is_some() {
            self.notify::<lsp_types::notification::ShowMessage>(lsp_types::ShowMessageParams {
                typ,
                message,
            });
        } else {
            // daemon 空闲或后台导入期间没有当前客户端：广播给在线窗口
            self.notify_all::<lsp_types::notification::ShowMessage>(lsp_types::ShowMessageParams {
                typ,
                message,
            });
        }
    }

    fn begin_progress(&mut self, token: &str, title: &str) {
        let clients: Vec<ClientId> = self.clients.lock().unwrap().keys().copied().collect();
        for client in clients {
            self.start_progress_for(client, token, title);
        }
    }

    /// 给指定客户端开一条进度（多窗口共享时每个窗口各自一条）。
    fn start_progress_for(&mut self, client: ClientId, token: &str, title: &str) {
        if !self
            .client_config(client)
            .is_some_and(|cfg| cfg.work_done_progress)
        {
            return;
        }
        let token = lsp_types::NumberOrString::String(token.to_owned());
        self.request_to::<lsp_types::request::WorkDoneProgressCreate>(
            client,
            lsp_types::WorkDoneProgressCreateParams {
                token: token.clone(),
            },
            |_, _| {},
        );
        self.notify_to::<lsp_types::notification::Progress>(
            client,
            lsp_types::ProgressParams {
                token,
                value: lsp_types::ProgressParamsValue::WorkDone(
                    lsp_types::WorkDoneProgress::Begin(lsp_types::WorkDoneProgressBegin {
                        title: title.to_owned(),
                        cancellable: Some(false),
                        message: None,
                        percentage: None,
                    }),
                ),
            },
        );
    }

    fn end_progress(&self, token: &str, message: Option<String>) {
        let token = lsp_types::NumberOrString::String(token.to_owned());
        let clients: Vec<ClientId> = self.clients.lock().unwrap().keys().copied().collect();
        for client in clients {
            if !self
                .client_config(client)
                .is_some_and(|cfg| cfg.work_done_progress)
            {
                continue;
            }
            self.notify_to::<lsp_types::notification::Progress>(
                client,
                lsp_types::ProgressParams {
                    token: token.clone(),
                    value: lsp_types::ProgressParamsValue::WorkDone(
                        lsp_types::WorkDoneProgress::End(lsp_types::WorkDoneProgressEnd {
                            message: message.clone(),
                        }),
                    ),
                },
            );
        }
    }

    /// 请支持动态注册监听的客户端监听源码和构建文件的变化。
    fn register_watchers(&mut self) {
        let Some(client) = self.current_client else {
            return;
        };
        self.register_watchers_for(client);
    }

    fn register_watchers_for(&mut self, client: ClientId) {
        if !self
            .client_config(client)
            .is_some_and(|cfg| cfg.dynamic_watchers)
        {
            return;
        }
        let globs = [
            "**/*.java",
            "**/pom.xml",
            "**/.mvn/maven.config",
            "**/*.gradle",
            "**/*.gradle.kts",
            "**/gradle.properties",
            "**/libs.versions.toml",
            "**/java-analyzer.toml",
            "**/application*.properties",
            "**/application*.yml",
            "**/application*.yaml",
            "**/bootstrap*.properties",
            "**/bootstrap*.yml",
            "**/bootstrap*.yaml",
            "**/lombok.config",
            "**/.editorconfig",
            "**/META-INF/*spring-configuration-metadata.json",
        ];
        let watchers = globs
            .iter()
            .map(|glob| lsp_types::FileSystemWatcher {
                glob_pattern: lsp_types::GlobPattern::String((*glob).to_owned()),
                kind: None,
            })
            .collect();
        let options = lsp_types::DidChangeWatchedFilesRegistrationOptions { watchers };
        let registration = lsp_types::Registration {
            id: "java-analyzer-watched-files".to_owned(),
            method: lsp_types::notification::DidChangeWatchedFiles::METHOD.to_owned(),
            register_options: serde_json::to_value(options).ok(),
        };
        self.request_to::<lsp_types::request::RegisterCapability>(
            client,
            lsp_types::RegistrationParams {
                registrations: vec![registration],
            },
            |_, _| {},
        );
    }

    /// 向满足配置条件的每个客户端各发一条请求（各客户端 capabilities 可能不同）。
    fn request_clients_where<R: lsp_types::request::Request>(
        &mut self,
        params: R::Params,
        allowed: impl Fn(&Config) -> bool,
    ) where
        R::Params: Clone,
    {
        let clients: Vec<ClientId> = self.clients.lock().unwrap().keys().copied().collect();
        for client in clients {
            if self.client_config(client).is_some_and(&allowed) {
                self.request_to::<R>(client, params.clone(), |_, _| {});
            }
        }
    }

    // ------------------------------------------------------------------
    // 请求
    // ------------------------------------------------------------------

    fn on_request(&mut self, request: Request) {
        let client = self.current_client.unwrap_or(ClientId(0));
        let asks_for_problems = [
            lsp_types::request::DocumentDiagnosticRequest::METHOD,
            lsp_types::request::WorkspaceDiagnosticRequest::METHOD,
        ]
        .contains(&request.method.as_str());
        if asks_for_problems {
            // semadex: what these problems leave out.
            for message in self.gaps.notes() {
                let params = serde_json::json!({ "message": message });
                let note = Notification::new("semadex/note".to_owned(), params);
                self.send_to(client, Message::Notification(note));
            }
        }
        self.req_queue()
            .incoming
            .register(request.id.clone(), (request.method.clone(), Instant::now()));

        if self.shutting_down.contains(&client) {
            self.respond(Response::new_err(
                request.id,
                ErrorCode::InvalidRequest as i32,
                base_db::tr!("服务器正在关闭", "The server is shutting down"),
            ));
            return;
        }
        if request.method == lsp_types::request::Shutdown::METHOD {
            // 每个窗口的生命周期互相独立：只把发起 shutdown 的客户端记为关闭，
            // 并且只拒绝它自己的延迟请求，不能波及其他共享窗口
            self.shutting_down.insert(client);
            let deferred = std::mem::take(&mut self.deferred_requests);
            let (mine, others) = deferred
                .into_iter()
                .partition(|(owner, _)| *owner == client);
            self.deferred_requests = others;
            for (_, deferred) in mine {
                self.respond_to(
                    client,
                    Response::new_err(
                        deferred.id,
                        ErrorCode::InvalidRequest as i32,
                        base_db::tr!("服务器正在关闭", "The server is shutting down"),
                    ),
                );
            }
            self.respond(Response::new_ok(request.id, serde_json::Value::Null));
            return;
        }
        // 命令改的是主线程上的状态，直接在这里处理
        if request.method == lsp_types::request::ExecuteCommand::METHOD {
            let result = serde_json::from_value::<lsp_types::ExecuteCommandParams>(request.params)
                .map_err(anyhow::Error::from)
                .and_then(|params| self.execute_command(params));
            let response = match result {
                Ok(()) => Response::new_ok(request.id, serde_json::Value::Null),
                Err(err) => {
                    Response::new_err(request.id, ErrorCode::InvalidParams as i32, err.to_string())
                }
            };
            self.respond(response);
            return;
        }
        // 导入完成前类路径和工程模型不完整，答案可能是错的：先存起来
        if self.loading
            && (request.method == lsp_ext::ClassFile::METHOD
                || request.method == lsp_ext::Uses::METHOD
                || request.method == lsp_ext::SpringBeanMarkers::METHOD
                || request.method == lsp_ext::SpringAopMarkers::METHOD
                || request.method == lsp_ext::SpringAopAdvised::METHOD
                || request.method == lsp_ext::SpringEventMarkers::METHOD
                || request.method == lsp_ext::SpringConfigAssociations::METHOD
                || request.method == lsp_ext::ExtractInterfaceInfo::METHOD
                || request.method == lsp_ext::ExtractInterface::METHOD
                || request.method == lsp_ext::ChangeSignatureInfo::METHOD
                || request.method == lsp_ext::ChangeSignature::METHOD
                || request.method == lsp_ext::InvertBooleanInfo::METHOD
                || request.method == lsp_ext::InvertBoolean::METHOD
                || request.method == lsp_ext::IntroduceParameterObjectInfo::METHOD
                || request.method == lsp_ext::IntroduceParameterObject::METHOD
                || request.method == lsp_ext::ExtractSuperclassInfo::METHOD
                || request.method == lsp_ext::ExtractSuperclass::METHOD
                || request.method == lsp_ext::PullUpInfo::METHOD
                || request.method == lsp_ext::PullUp::METHOD
                || request.method == lsp_ext::PushDownInfo::METHOD
                || request.method == lsp_ext::PushDown::METHOD
                || request.method == lsp_ext::MoveInfo::METHOD
                || request.method == lsp_ext::Move::METHOD
                || request.method == lsp_ext::ReplaceLibraries::METHOD
                || request.method == project_classpath::METHOD)
        {
            self.deferred_requests.push((client, request));
            return;
        }
        self.dispatch(request);
    }

    /// 把请求交给对应的处理函数（在线程池上执行）。
    fn dispatch(&mut self, request: Request) {
        // 搜依赖库的用法：先在后台找出要载入的库类，载入之后再回答
        if request.method == lsp_ext::FindUsages::METHOD {
            if let Some(params) =
                serde_json::from_value::<lsp_ext::FindUsagesParams>(request.params.clone())
                    .ok()
                    .filter(|params| params.scope == lsp_ext::UsagesScope::All)
            {
                let snap = self.snapshot();
                let lang = snap.lang;
                let tx = self.task_tx.clone();
                self.pool.spawn(Tier::Background, move || {
                    // 后台任务不在消息处理线程上：带上发起请求的客户端语言
                    base_db::set_lang(lang);
                    let plan = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        library_usages::plan(&snap, &params)
                    }));
                    let plan = match plan {
                        Ok(Ok(plan)) => plan,
                        // 被编辑取消时照常回答，让客户端去重发
                        Ok(Err(err)) => {
                            if !err.is::<ide::Cancelled>() {
                                tracing::warn!("无法为 findUsages 载入库类: {err:#}");
                            }
                            None
                        }
                        Err(_) => None,
                    };
                    let _ = tx.send(Task::LibraryUsagesPlanned { request, plan });
                });
                return;
            }
        }
        self.dispatch_now(request);
    }

    /// 把临时要搜索的库文件载入数据库。已经在数据库里的（用户打开的）不动。
    fn load_library_files(&mut self, id: &RequestId, plan: library_usages::Plan) {
        let mut loaded = Vec::new();
        for path in plan.files {
            let known = self
                .vfs
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .file_id(&path)
                .is_some_and(|file_id| {
                    self.open_files.contains_key(&file_id) || self.library_loads.contains_key(&path)
                });
            if known {
                continue;
            }
            let Some(text) = vfs::read_file(&path, None) else {
                continue;
            };
            self.vfs_mut().set_disk_contents(&path, Some(text));
            *self.library_loads.entry(path.clone()).or_default() += 1;
            loaded.push(path);
        }
        self.apply_file_changes();
        self.library_scans.insert(
            id.clone(),
            LibraryScan {
                loaded,
                complete: plan.complete,
            },
        );
    }

    /// 回答了 `findUsages`：结果的 `complete` 以库类扫描是否完整为准，再卸掉临时载入的文件。
    fn finish_library_scan(&mut self, response: &mut Response) {
        let Some(scan) = self.library_scans.remove(&response.id) else {
            return;
        };
        if let Some(result) = response.result.as_mut().and_then(|r| r.as_object_mut()) {
            result.insert("complete".to_owned(), scan.complete.into());
        }
        for path in scan.loaded {
            let Some(count) = self.library_loads.get_mut(&path) else {
                continue;
            };
            *count -= 1;
            if *count > 0 {
                continue;
            }
            self.library_loads.remove(&path);
            let open = self
                .vfs
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .file_id(&path)
                .is_some_and(|file_id| self.open_files.contains_key(&file_id));
            if !open {
                self.vfs_mut().set_disk_contents(&path, None);
            }
        }
        self.apply_file_changes();
    }

    /// 把 VFS 里累积的变更写进数据库，不推送诊断也不发通知：
    /// 临时载入的库文件不是用户的编辑。
    fn apply_file_changes(&mut self) {
        let (files, opened, resources, _) = self.take_file_changes();
        if files.is_empty() && opened.is_empty() && resources.is_none() {
            return;
        }
        self.host.apply_change(Change {
            files,
            opened,
            resources,
            ..Change::default()
        });
    }

    fn dispatch_now(&mut self, request: Request) {
        // 只读工程模型，直接在主线程上回答
        if request.method == project_classpath::METHOD {
            self.answer_project_classpath(request);
            return;
        }
        // 改工程模型和缓存文件，在主线程上做
        if request.method == lsp_ext::AttachSources::METHOD {
            self.answer_attach_sources(request);
            return;
        }
        if request.method == lsp_ext::ReplaceLibraries::METHOD {
            self.answer_replace_libraries(request);
            return;
        }
        use lsp_types::request as req;
        let mut dispatcher = Dispatcher {
            state: self,
            request: Some(request),
        };
        dispatcher
            .on::<req::Completion>(Tier::High, handlers::completion)
            .on::<req::ResolveCompletionItem>(Tier::High, handlers::completion_resolve)
            .on::<req::SignatureHelpRequest>(Tier::High, handlers::signature_help)
            .on::<req::HoverRequest>(Tier::Normal, handlers::hover)
            .on::<req::GotoDefinition>(Tier::Normal, handlers::goto_definition)
            .on::<req::GotoDeclaration>(Tier::Normal, handlers::goto_declaration)
            .on::<req::GotoTypeDefinition>(Tier::Normal, handlers::goto_type_definition)
            .on::<req::GotoImplementation>(Tier::Background, handlers::goto_implementation)
            .on::<req::References>(Tier::Background, handlers::references)
            .on::<req::DocumentHighlightRequest>(Tier::Normal, handlers::document_highlight)
            .on::<req::DocumentSymbolRequest>(Tier::Normal, handlers::document_symbol)
            .on::<req::WorkspaceSymbolRequest>(Tier::Normal, handlers::workspace_symbol)
            .on::<req::WorkspaceSymbolResolve>(Tier::Normal, handlers::resolve_workspace_symbol)
            .on::<req::FoldingRangeRequest>(Tier::Normal, handlers::folding_range)
            .on::<req::SelectionRangeRequest>(Tier::Normal, handlers::selection_range)
            .on::<req::DocumentLinkRequest>(Tier::Normal, handlers::document_link)
            .on::<req::SemanticTokensFullRequest>(Tier::Normal, handlers::semantic_tokens_full)
            .on::<req::SemanticTokensFullDeltaRequest>(
                Tier::Normal,
                handlers::semantic_tokens_full_delta,
            )
            .on::<req::SemanticTokensRangeRequest>(Tier::Normal, handlers::semantic_tokens_range)
            .on::<req::DocumentDiagnosticRequest>(Tier::Normal, handlers::document_diagnostic)
            .on::<req::WorkspaceDiagnosticRequest>(Tier::Background, handlers::workspace_diagnostic)
            .on::<req::CallHierarchyPrepare>(Tier::Normal, handlers::call_hierarchy_prepare)
            .on::<req::CallHierarchyIncomingCalls>(Tier::Background, handlers::incoming_calls)
            .on::<req::CallHierarchyOutgoingCalls>(Tier::Normal, handlers::outgoing_calls)
            .on::<req::TypeHierarchyPrepare>(Tier::Normal, handlers::type_hierarchy_prepare)
            .on::<req::TypeHierarchySupertypes>(Tier::Normal, handlers::supertypes)
            .on::<req::TypeHierarchySubtypes>(Tier::Background, handlers::subtypes)
            .on::<req::PrepareRenameRequest>(Tier::Normal, handlers::prepare_rename)
            .on::<req::Rename>(Tier::Background, handlers::rename)
            .on::<req::CodeActionRequest>(Tier::Normal, handlers::code_action)
            .on::<req::CodeActionResolveRequest>(Tier::Normal, handlers::code_action_resolve)
            .on::<req::Formatting>(Tier::High, handlers::formatting)
            .on::<req::RangeFormatting>(Tier::High, handlers::range_formatting)
            .on::<req::OnTypeFormatting>(Tier::High, handlers::on_type_formatting)
            .on::<req::InlayHintRequest>(Tier::Normal, handlers::inlay_hint)
            .on::<req::CodeLensRequest>(Tier::Normal, handlers::code_lens)
            .on::<req::WillRenameFiles>(Tier::Normal, handlers::will_rename_files)
            .on::<req::CodeLensResolve>(Tier::Background, handlers::code_lens_resolve)
            .on::<lsp_ext::ClassFile>(Tier::Normal, handlers::class_file)
            .on::<lsp_ext::SpringBeanMarkers>(Tier::Background, handlers::spring_bean_markers)
            .on::<lsp_ext::SpringAopMarkers>(Tier::Background, handlers::spring_aop_markers)
            .on::<lsp_ext::SpringAopAdvised>(Tier::Background, handlers::spring_aop_advised)
            .on::<lsp_ext::SpringEventMarkers>(Tier::Background, handlers::spring_event_markers)
            .on::<lsp_ext::SpringConfigAssociations>(
                Tier::Background,
                handlers::spring_config_associations,
            )
            .on::<lsp_ext::SourceOrigin>(Tier::Normal, handlers::source_origin)
            .on::<lsp_ext::ExtractInterfaceInfo>(Tier::Normal, handlers::extract_interface_info)
            .on::<lsp_ext::ExtractInterface>(Tier::Normal, handlers::extract_interface)
            .on::<lsp_ext::ChangeSignatureInfo>(Tier::Normal, handlers::change_signature_info)
            .on::<lsp_ext::ChangeSignature>(Tier::Normal, handlers::change_signature)
            .on::<lsp_ext::InvertBooleanInfo>(Tier::Normal, handlers::invert_boolean_info)
            .on::<lsp_ext::InvertBoolean>(Tier::Normal, handlers::invert_boolean)
            .on::<lsp_ext::IntroduceParameterObjectInfo>(
                Tier::Normal,
                handlers::introduce_parameter_object_info,
            )
            .on::<lsp_ext::IntroduceParameterObject>(
                Tier::Normal,
                handlers::introduce_parameter_object,
            )
            .on::<lsp_ext::ExtractSuperclassInfo>(Tier::Normal, handlers::extract_superclass_info)
            .on::<lsp_ext::ExtractSuperclass>(Tier::Normal, handlers::extract_superclass)
            .on::<lsp_ext::PullUpInfo>(Tier::Normal, handlers::pull_up_info)
            .on::<lsp_ext::PullUp>(Tier::Normal, handlers::pull_up)
            .on::<lsp_ext::PushDownInfo>(Tier::Normal, handlers::push_down_info)
            .on::<lsp_ext::PushDown>(Tier::Normal, handlers::push_down)
            .on::<lsp_ext::MoveInfo>(Tier::Normal, handlers::move_info)
            .on::<lsp_ext::Move>(Tier::Normal, handlers::move_edit)
            .on::<lsp_ext::FindUsages>(Tier::Normal, handlers::find_usages)
            .on::<lsp_ext::Uses>(Tier::Background, handlers::uses)
            .on::<lsp_ext::Shape>(Tier::Background, handlers::shape)
            .on::<crate::tools::Task>(Tier::Background, crate::tools::run)
            .finish();
    }

    fn execute_command(&mut self, params: lsp_types::ExecuteCommandParams) -> anyhow::Result<()> {
        if params.command != handlers::ACCEPT_SIGNATURE_COMMAND {
            anyhow::bail!(base_db::tr!(
                "不认识的命令: {}",
                "Unknown command: {}",
                params.command
            ));
        }
        // 参数：[文件, 记录编号, 计算这个操作时下一条记录的编号]
        let args = &params.arguments;
        let url: Url = serde_json::from_value(args.first().cloned().unwrap_or_default())?;
        let entry = args.get(1).and_then(|v| v.as_u64()).unwrap_or(0);
        let since = args.get(2).and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
        let file_id = proto::url_to_path(&url)
            .ok()
            .and_then(|path| self.vfs_mut().file_id(&path));
        let mut signatures = self.signatures.write().unwrap_or_else(|e| e.into_inner());
        if let Some(tracker) = file_id.and_then(|id| signatures.get_mut(&id)) {
            tracker.accept(entry);
        }
        // 应用这次修改时改到的其它签名（覆写方法的形参列表）不算用户的修改
        for tracker in signatures.values_mut() {
            tracker.forget_since(since);
        }
        Ok(())
    }

    fn answer_project_classpath(&mut self, request: Request) {
        let response =
            match project_classpath::handle(&self.project, &self.class_path, request.params) {
                Ok(result) => Response::new_ok(request.id, result),
                Err((code, message)) => Response::new_err(request.id, code as i32, message),
            };
        self.respond(response);
    }

    fn answer_attach_sources(&mut self, request: Request) {
        let result = (|| -> anyhow::Result<lsp_ext::AttachSourcesResult> {
            let params: lsp_ext::AttachSourcesParams = serde_json::from_value(request.params)?;
            let jar = handlers::archive_path(&params.archive)?;
            let sources = match &params.sources {
                Some(sources) => Some(handlers::archive_path(sources)?).filter(|p| p.is_file()),
                None => project_model::local_sources(&jar),
            };
            let Some(sources) = sources else {
                return Ok(lsp_ext::AttachSourcesResult {
                    attached: false,
                    sources: None,
                });
            };
            self.attached_sources.insert(jar.clone(), sources.clone());
            self.use_downloaded_sources(&jar, sources.clone(), true);
            Ok(lsp_ext::AttachSourcesResult {
                attached: true,
                sources: proto::path_to_url(&sources).ok(),
            })
        })();
        let response = match result {
            Ok(result) => Response::new_ok(request.id, result),
            Err(err) => {
                Response::new_err(request.id, ErrorCode::InvalidParams as i32, err.to_string())
            }
        };
        self.respond(response);
    }

    fn answer_replace_libraries(&mut self, request: Request) {
        // 每个请求都让之前的后台构建作废：只有最新请求的结果可能被应用
        self.library_build_generation += 1;
        let generation = self.library_build_generation;
        let id = request.id.clone();
        let result = (|| -> anyhow::Result<()> {
            let params: lsp_ext::ReplaceLibrariesParams = serde_json::from_value(request.params)?;
            let (snapshot, missing) = library_snapshot::parse(params)?;
            let path_changed =
                library_snapshot::changed(&self.library_snapshot, &snapshot, &self.base_project);
            let (mut graph, unresolved) = library_snapshot::apply(&self.base_project, &snapshot);
            self.attach_sources_to_libraries(&mut graph);
            if snapshot.is_empty() && path_changed == 0 {
                let result = library_snapshot::result(&snapshot, &graph, missing, unresolved);
                self.library_snapshot = snapshot;
                self.managed_fingerprint = None;
                self.respond(Response::new_ok(id, result));
                return Ok(());
            }
            // 目录没有磁盘缓存：每次请求都重新索引（客户端的构建会写回同一个目录），
            // 再用指纹判断类的内容是否真的变了；没变就不重建类路径、不刷新诊断。
            // 目录容器要读并解析每个 class 文件，放到后台做，主循环才能继续处理编辑和取消。
            let client = self.current_client.unwrap_or(ClientId(0));
            let lang = base_db::lang();
            let tx = self.task_tx.clone();
            // 加库不改变模块，各模块用的 JDK 也就不变
            let plan = self.class_path.plan().clone();
            self.pool.spawn(Tier::Background, move || {
                base_db::set_lang(lang);
                let class_path = Arc::new(project_model::build_class_paths(&graph, &plan));
                let managed = library_snapshot::managed_library_ids(&graph, &snapshot);
                let fingerprint = class_path.fingerprint_of(&managed);
                let _ = tx.send(Task::LibrariesBuilt {
                    client,
                    id,
                    generation,
                    snapshot,
                    graph: Arc::new(graph),
                    class_path,
                    fingerprint,
                    path_changed,
                    missing,
                    unresolved,
                });
            });
            Ok(())
        })();
        if let Err(err) = result {
            self.respond(Response::new_err(
                request.id,
                ErrorCode::InvalidParams as i32,
                err.to_string(),
            ));
        }
    }

    fn on_client_response(&mut self, response: Response) {
        let handler = self.req_queue().outgoing.complete(response.id.clone());
        if let Some(handler) = handler {
            handler(self, response);
        }
    }

    // ------------------------------------------------------------------
    // 通知
    // ------------------------------------------------------------------

    fn on_notification(&mut self, notification: Notification) {
        use lsp_types::notification as notif;

        fn params<N: lsp_types::notification::Notification>(
            notification: Notification,
        ) -> Option<N::Params> {
            match serde_json::from_value(notification.params) {
                Ok(params) => Some(params),
                Err(err) => {
                    tracing::error!("{} 的参数无法解析: {err}", N::METHOD);
                    None
                }
            }
        }

        match notification.method.as_str() {
            notif::Cancel::METHOD => {
                let Some(p) = params::<notif::Cancel>(notification) else {
                    return;
                };
                let id: RequestId = match p.id {
                    lsp_types::NumberOrString::Number(id) => id.into(),
                    lsp_types::NumberOrString::String(id) => id.into(),
                };
                // 立刻回复"已取消"；任务稍后算完时发现请求已不在队列里，结果被丢弃
                let cancelled = self.req_queue().incoming.cancel(id);
                if let Some(response) = cancelled {
                    self.send(Message::Response(response));
                }
            }
            notif::DidOpenTextDocument::METHOD => {
                let Some(p) = params::<notif::DidOpenTextDocument>(notification) else {
                    return;
                };
                let Ok(path) = proto::url_to_path(&p.text_document.uri) else {
                    return;
                };
                self.open_by
                    .entry(path.clone())
                    .or_default()
                    .insert(self.current_client.unwrap_or(ClientId(0)));
                let empty = p.text_document.text.trim().is_empty();
                let file_id = self
                    .vfs_mut()
                    .set_overlay(&path, Some(p.text_document.text));
                let first_open = self
                    .open_files
                    .insert(file_id, p.text_document.version)
                    .is_none();
                // 内容和磁盘上一致时 VFS 不记变更；打开本身要告诉分析层（ide::Change::opened）
                if first_open && path.extension().is_some_and(|ext| ext == "java") {
                    self.pending_opens.push(file_id);
                }
                self.signatures
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(file_id, ide::SignatureTracker::new());
                if empty {
                    self.fill_new_file(path);
                }
            }
            notif::DidChangeTextDocument::METHOD => {
                let Some(p) = params::<notif::DidChangeTextDocument>(notification) else {
                    return;
                };
                let Ok(path) = proto::url_to_path(&p.text_document.uri) else {
                    return;
                };
                let encoding = self.config.encoding;
                let mut vfs = self.vfs_mut();
                let Some(file_id) = vfs.file_id(&path) else {
                    return;
                };
                let Some(current) = vfs.file_contents(file_id).cloned() else {
                    return;
                };
                let mut text = current.to_string();
                // 数据库里还是编辑之前的文本：第一处修改直接用它的语法树记录签名
                let analysis = self.host.analysis();
                let in_db = analysis
                    .file_text(file_id)
                    .ok()
                    .flatten()
                    .is_some_and(|db_text| db_text == current);
                let mut signatures = self.signatures.write().unwrap_or_else(|e| e.into_inner());
                let mut tracker = signatures.get_mut(&file_id);
                for (idx, change) in p.content_changes.into_iter().enumerate() {
                    match change.range {
                        None => {
                            text = change.text;
                            if let Some(tracker) = tracker.as_deref_mut() {
                                tracker.clear();
                            }
                        }
                        Some(range) => {
                            let doc = Doc::new(Arc::from(text.as_str()), encoding);
                            let range = doc.text_range(range);
                            if let Some(tracker) = tracker.as_deref_mut() {
                                let len = syntax::TextSize::from(change.text.len() as u32);
                                if idx == 0 && in_db {
                                    let _ = analysis
                                        .record_signature_edit(tracker, file_id, range, len);
                                } else {
                                    tracker.record_edit_in_text(&text, range, len);
                                }
                            }
                            text.replace_range(
                                usize::from(range.start())..usize::from(range.end()),
                                &change.text,
                            );
                        }
                    }
                }
                drop(signatures);
                drop(analysis);
                vfs.set_overlay(&path, Some(text));
                drop(vfs);
                self.open_files.insert(file_id, p.text_document.version);
            }
            notif::DidCloseTextDocument::METHOD => {
                let Some(p) = params::<notif::DidCloseTextDocument>(notification) else {
                    return;
                };
                let Ok(path) = proto::url_to_path(&p.text_document.uri) else {
                    return;
                };
                self.release_open(&path, self.current_client.unwrap_or(ClientId(0)));
                self.semantic_tokens.remove(&p.text_document.uri);
                if !self.config.pull_diagnostics {
                    self.notify::<notif::PublishDiagnostics>(lsp_types::PublishDiagnosticsParams {
                        uri: p.text_document.uri,
                        diagnostics: Vec::new(),
                        version: None,
                    });
                }
            }
            notif::DidSaveTextDocument::METHOD => {
                let Some(p) = params::<notif::DidSaveTextDocument>(notification) else {
                    return;
                };
                let Ok(path) = proto::url_to_path(&p.text_document.uri) else {
                    return;
                };
                // 保存之后磁盘上就是编辑器里的文本：记进 VFS 的磁盘侧。否则关闭文件时会回落到
                // 打开前的旧内容；新建的文件磁盘侧还是 None，关闭会被当成删除。
                let current = {
                    let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
                    vfs.file_id(&path)
                        .and_then(|id| vfs.file_contents(id).cloned())
                };
                let text = p.text.or_else(|| current.map(|text| text.to_string()));
                if let Some(text) = text.filter(|_| !self.is_misspelled(&path)) {
                    self.vfs_mut().set_disk_contents(&path, Some(text));
                }
                if is_build_file(&path) {
                    self.start_project_load();
                }
            }
            notif::DidChangeWatchedFiles::METHOD => {
                let Some(p) = params::<notif::DidChangeWatchedFiles>(notification) else {
                    return;
                };
                let paths = p
                    .changes
                    .iter()
                    .filter_map(|event| proto::url_to_path(&event.uri).ok())
                    .collect();
                self.on_paths_changed(paths);
            }
            notif::DidChangeWorkspaceFolders::METHOD => {
                let Some(p) = params::<notif::DidChangeWorkspaceFolders>(notification) else {
                    return;
                };
                let removed: Vec<PathBuf> = p
                    .event
                    .removed
                    .iter()
                    .filter_map(|f| proto::url_to_path(&f.uri).ok())
                    .collect();
                let client = self.current_client.unwrap_or(ClientId(0));
                let roots = self.client_roots.entry(client).or_default();
                roots.retain(|root| !removed.contains(root));
                for folder in &p.event.added {
                    if let Ok(path) = proto::url_to_path(&folder.uri) {
                        if !roots.contains(&path) {
                            roots.push(path);
                        }
                    }
                }
                let (added, removed_roots) = self.sync_roots();
                if !removed_roots.is_empty() {
                    self.queue_unload(removed_roots.clone());
                }
                if added || !removed_roots.is_empty() {
                    self.start_project_load();
                }
            }
            notif::DidChangeConfiguration::METHOD => {
                let Some(p) = params::<notif::DidChangeConfiguration>(notification) else {
                    return;
                };
                let client = self.current_client.unwrap_or(ClientId(0));
                let mut config = (*self.config).clone();
                let reload = config.update(p.settings);
                let config = Arc::new(config);
                self.config = config.clone();
                // 只改发起配置变更的客户端；daemon 中首个客户端同时是引擎配置的来源
                if let Some(existing) = self.client_configs.get_mut(&client) {
                    *existing = config.clone();
                }
                if self.engine_client == Some(client) {
                    self.engine_config = config.clone();
                }
                if reload && self.engine_client == Some(client) {
                    self.reload_config = Some(config);
                    self.start_project_load();
                }
            }
            _ => {}
        }
    }

    /// 磁盘上的文件变了（来自客户端的通知或自带的监听器）。以磁盘的当前状态为准，
    /// 不依赖事件类型：监听器的事件可能合并、乱序。
    fn on_paths_changed(&mut self, paths: Vec<PathBuf>) {
        let mut reload = false;
        let mut class_path_changed = false;
        for path in paths {
            if is_build_file(&path) || self.build_files.contains(&path) {
                reload = true;
            } else if self.is_class_path_entry(&path) {
                class_path_changed = true;
            } else if path.extension().is_some_and(|ext| ext == "java")
                || vfs::is_resource_file(&path)
            {
                let contents = self.read_from_disk(&path);
                // 从未见过、现在也不存在的文件不必登记
                if contents.is_none() && self.vfs_mut().file_id(&path).is_none() {
                    continue;
                }
                // semadex: the first or last of what a build writes to a folder.
                let root = self.project.source_root_of(&path).map(|(_, root)| root);
                reload |= is_generated(&path)
                    && match root {
                        Some(root) => contents.is_none() && !root.path.is_dir(),
                        None => contents.is_some(),
                    };
                self.vfs_mut().set_disk_contents(&path, contents);
            }
        }
        if class_path_changed && self.class_path_refresh_at.is_none() {
            self.class_path_refresh_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if reload {
            self.start_project_load();
        }
    }

    /// 源码根以下的部分和磁盘上的名字只差大小写：目录改过名，编辑器用的还是旧路径。
    /// 源码根本身的写法以工程模型为准，不检查。
    fn is_misspelled(&self, path: &Path) -> bool {
        self.project
            .source_root_of(path)
            .and_then(|(_, root)| path.strip_prefix(&root.path).ok())
            .is_some_and(|relative| {
                vfs::misspelled_components(path, relative.components().count()) > 0
            })
    }

    /// 磁盘上的当前内容，按文件所在模块的编码解码；文件不存在、或者磁盘上不是这个写法
    /// （见 [`Self::is_misspelled`]）时为 `None`。
    fn read_from_disk(&self, path: &Path) -> Option<String> {
        (path.is_file() && !self.is_misspelled(path))
            .then(|| vfs::read_file(path, self.source_encodings.for_path(path)))
            .flatten()
    }

    /// 路径是不是类路径上的某个容器（依赖 jar 等）。
    fn is_class_path_entry(&self, path: &Path) -> bool {
        if self.class_path.container_index(path).is_some() {
            return true;
        }
        // 客户端给的路径可能没有解析符号链接
        project_model::canonicalize(path)
            .ok()
            .is_some_and(|path| self.class_path.container_index(&path).is_some())
    }

    /// 类路径上的容器在磁盘上换了内容（构建工具覆盖了同一个 jar）：重建类路径并写进数据库。
    ///
    /// 类文件的读取本身会按包的时间戳重新打开，但 `ClassData` 等按类缓存的查询和文件的诊断
    /// 不会知道依赖包变了。把新的类路径写进输入，依赖它的查询才会重新执行。
    fn reload_class_path(&mut self) {
        // 工程正在导入：它结束时会把新的类路径写进来
        if self.loading {
            return;
        }
        let class_path = Arc::new(project_model::build_class_paths(
            &self.project,
            self.class_path.plan(),
        ));
        self.class_path = class_path.clone();
        // 物化过的库源码桩来自旧的类，重新打开时再生成
        self.libraries.clear();
        self.host.apply_change(Change {
            class_paths: Some(class_path),
            ..Change::default()
        });
        self.refresh_client();
    }

    /// 客户端不能替我们监听文件时，自己监听工作区和各源码根。
    fn start_fallback_watcher(&mut self) {
        use notify::Watcher;

        if !self.any_client_config(|cfg| !cfg.dynamic_watchers) {
            return;
        }
        let tx = self.task_tx.clone();
        let class_path = self.class_path.clone();
        let handler = move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            if matches!(event.kind, notify::EventKind::Access(_)) {
                return;
            }
            let paths: Vec<PathBuf> = event
                .paths
                .into_iter()
                .filter(|path| {
                    let in_git = path.components().any(|c| c.as_os_str() == ".git");
                    !in_git
                        && (is_build_file(path)
                            || vfs::is_resource_file(path)
                            || path.extension().is_some_and(|ext| ext == "java")
                            || class_path.container_index(path).is_some())
                })
                .collect();
            if !paths.is_empty() {
                let _ = tx.send(Task::FilesChanged(paths));
            }
        };
        let mut watcher = match notify::recommended_watcher(handler) {
            Ok(watcher) => watcher,
            Err(err) => {
                tracing::warn!("无法启动文件监听: {err}");
                return;
            }
        };
        let mut roots = self.roots.clone();
        for source_root in self.project.all_source_roots() {
            if !self.roots.iter().any(|root| source_root.starts_with(root)) {
                roots.push(source_root);
            }
        }
        for root in roots {
            if let Err(err) = watcher.watch(&root, notify::RecursiveMode::Recursive) {
                tracing::warn!("无法监听 {}: {err}", root.display());
            }
        }
        // 替换掉旧的监听器（工程重新导入后源码根可能变了）
        self.watcher = Some(watcher);
    }

    fn vfs_mut(&self) -> std::sync::RwLockWriteGuard<'_, Vfs> {
        self.vfs.write().unwrap_or_else(|e| e.into_inner())
    }

    /// 把客户端通过 `attachSources` 挂上的源码包应用到工程模型：重新导入、替换快照之后也要保留。
    fn attach_sources_to_libraries(&self, graph: &mut ProjectGraph) {
        for library in &mut graph.libraries {
            if let Some(sources) = self.attached_sources.get(&library.jar) {
                library.sources = Some(sources.clone());
            }
        }
    }

    /// 类路径换掉之后要放进 [`Change`] 的两部分：
    ///
    /// - 快照里撤掉的库：把打开着的库文件从 VFS 删掉，分析层随之丢弃它们的声明
    ///   （否则 `library_source_index` 还会索引它们，`lookup_class_from` 也会接受）；
    /// - 重算 VFS 里文件的角色：库文件的容器下标可能因为快照顺序变化而变了。
    ///
    /// 返回 `(kinds, files, opened, resources)`。调用前要先换好 `project` / `class_path`。
    fn after_class_path_replaced(&mut self) -> ClassPathChanges {
        let withdrawn: Vec<FileId> = {
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            vfs.iter()
                .filter(|(_, path)| self.libraries.is_library_path(path))
                .filter(|(_, path)| {
                    // 容器还在类路径里（工程自己的依赖、快照里的其它库）就保留
                    self.libraries.container_of(path).is_some_and(|(jar, jdk)| {
                        self.class_path
                            .container_of_jdk(&self.project, &jar, jdk.as_deref())
                            .is_none()
                    })
                })
                .map(|(id, _)| id)
                .collect()
        };
        if !withdrawn.is_empty() {
            let mut vfs = self.vfs_mut();
            for id in &withdrawn {
                let path = vfs.file_path(*id).to_path_buf();
                // 先删磁盘内容再删覆盖层：只记一次删除，而不是先修改再删除
                vfs.set_disk_contents(&path, None);
                vfs.set_overlay(&path, None);
            }
            drop(vfs);
            for id in &withdrawn {
                self.open_files.remove(id);
            }
            self.signatures
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|id, _| !withdrawn.contains(id));
        }
        let kinds: Vec<(FileId, FileKind)> = {
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            vfs.iter()
                .filter(|(_, path)| !vfs::is_resource_file(path))
                .map(|(id, path)| (id, self.file_kind(path)))
                .collect()
        };
        let (files, opened, resources, _) = self.take_file_changes();
        (kinds, files, opened, resources)
    }

    // ------------------------------------------------------------------
    // 变更
    // ------------------------------------------------------------------

    fn file_kind(&self, path: &Path) -> FileKind {
        if self.libraries.is_library_path(path) {
            let class_paths = &self.class_path;
            let container = match self.libraries.container_of(path) {
                Some((jar, jdk)) => {
                    class_paths.container_of_jdk(&self.project, &jar, jdk.as_deref())
                }
                // 重启后本次运行还没物化过这个文件（编辑器恢复的标签页），用磁盘上记下的来源。
                // 多个 jar 共用一个源码包时目录里只记着最后一个，所以还要确认那个 jar 里有这个类。
                None => self
                    .libraries
                    .recorded_class(path, |jar| class_paths.sources_of(&self.project, jar))
                    .and_then(|((jar, jdk), class)| {
                        let idx =
                            class_paths.container_of_jdk(&self.project, &jar, jdk.as_deref())?;
                        let (platform, _) = class_paths.locate(idx)?;
                        // 模块描述符不在类索引里；没有容器的文件用工作区的 JDK，别的平台上的要指明
                        let is_module = platform > 0 && class.ends_with("module-info");
                        (is_module
                            || class_paths
                                .containers_of(platform, &class)
                                .any(|c| c == idx))
                        .then_some(idx)
                    }),
            };
            return FileKind::Library { container };
        }
        match self.project.source_root_of(path) {
            Some((module, root)) => FileKind::Workspace {
                module: Some(module),
                root: root.kind,
            },
            None => FileKind::Workspace {
                module: None,
                root: SourceRootKind::Main,
            },
        }
    }

    /// 把 VFS 里累积的文件变更整理成数据库变更。依次是：文件变更、上次调用之后打开的文件
    /// （[`ide::Change::opened`]）、Spring 配置文件有变化时资源文件的新全集。
    fn take_file_changes(&mut self) -> FileChanges {
        let mut vfs = self.vfs_mut();
        let mut changes = vfs.take_changes();
        // 同一个磁盘文件只有一种写法进数据库；换了留下的那个时，两边都要更新
        let duplicates = vfs.duplicate_spellings();
        if !duplicates.is_empty() || !self.duplicate_spellings.is_empty() {
            changes.retain(|changed| !duplicates.contains(&changed.file_id));
            let hidden = duplicates.difference(&self.duplicate_spellings);
            changes.extend(hidden.map(|&file_id| ChangedFile {
                file_id,
                kind: ChangeKind::Delete,
            }));
            for &file_id in self.duplicate_spellings.difference(&duplicates) {
                if changes.iter().any(|changed| changed.file_id == file_id) {
                    continue;
                }
                if let Some(text) = vfs.file_contents(file_id) {
                    changes.push(ChangedFile {
                        file_id,
                        kind: ChangeKind::Create(text.clone()),
                    });
                }
            }
        }
        let unseen = changes.iter().any(|changed| {
            let path = vfs.file_path(changed.file_id);
            !self.open_files.contains_key(&changed.file_id)
                // `.editorconfig` 只影响格式化；源码根以外的 Java 文件只在打开时属于工程
                && !vfs::is_editorconfig(path)
                && (vfs::is_resource_file(path) || self.project.source_root_of(path).is_some())
                // 关闭从没读过磁盘的文件（刚保存、监听事件还没到）也记成删除，那不是磁盘上的改动
                && !(matches!(changed.kind, ChangeKind::Delete) && path.exists())
        });
        let (configs, changes): (Vec<_>, Vec<_>) = changes
            .into_iter()
            .partition(|changed| vfs::is_resource_file(vfs.file_path(changed.file_id)));
        let configs_changed = !configs.is_empty();
        let files = changes
            .into_iter()
            // 编辑器里打开的其他文件（客户端把 YAML 等文件类型也交给了服务器）不进数据库
            .filter(|changed| {
                vfs.file_path(changed.file_id)
                    .extension()
                    .is_some_and(|ext| ext == "java")
            })
            .map(|changed| {
                let change = match changed.kind {
                    ChangeKind::Create(text) | ChangeKind::Modify(text) => {
                        let path = vfs.file_path(changed.file_id);
                        let kind = self.file_kind(path);
                        Some(FileChange::at_path(&path.to_string_lossy(), text, kind))
                    }
                    ChangeKind::Delete => None,
                };
                (changed.file_id, change)
            })
            .collect();
        drop(vfs);
        self.duplicate_spellings = duplicates;
        let opened = std::mem::take(&mut self.pending_opens);
        let resources = configs_changed.then(|| self.all_resources());
        (files, opened, resources, unseen)
    }

    /// VFS 里全部 Spring 配置文件和配置元数据。
    fn all_resources(&self) -> Resources {
        let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
        let list = vfs
            .iter()
            .filter(|(id, path)| {
                vfs::is_resource_file(path) && !self.duplicate_spellings.contains(id)
            })
            .filter_map(|(file_id, path)| {
                Some(base_db::ResourceFile {
                    file_id,
                    name: path
                        .file_name()
                        .map(|n| n.to_string_lossy().into())
                        .unwrap_or_default(),
                    dir: base_db::file_dir(&path.to_string_lossy()),
                    module: self.module_containing(path),
                    text: vfs.file_contents(file_id)?.clone(),
                })
            })
            .collect();
        Arc::new(list)
    }

    /// 路径所在的模块：模块根是它的最长前缀的那个。
    fn module_containing(&self, path: &Path) -> Option<base_db::ModuleId> {
        self.project
            .modules
            .iter()
            .enumerate()
            .filter(|(_, module)| path.starts_with(&module.root))
            .max_by_key(|(_, module)| module.root.components().count())
            .map(|(i, _)| base_db::ModuleId(i as u32))
    }

    fn process_changes(&mut self) {
        let (files, opened, resources, unseen) = self.take_file_changes();
        if files.is_empty() && opened.is_empty() && resources.is_none() {
            return;
        }
        // 只是打开了文件、内容没变时分析层什么也不写，仍然要为刚打开的文件推送诊断
        let changed = !files.is_empty() || resources.is_some();
        self.host.apply_change(Change {
            files,
            opened,
            resources,
            ..Change::default()
        });
        self.push_diagnostics();
        // 客户端只在自己编辑文件时重新拉取诊断；磁盘上的改动（git、外部工具、自带的监听器）
        // 和关闭时丢弃的编辑它不知道，依赖这些文件的已打开文件要请它重新拉取
        if unseen
            && self.any_client_config(|cfg| cfg.pull_diagnostics && cfg.diagnostic_refresh)
            && self.diagnostic_refresh_at.is_none()
        {
            self.diagnostic_refresh_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if changed {
            self.notify_markers_changed();
        }
    }

    /// push 模型：为所有打开的文件重新计算诊断，只推给不支持拉取的客户端。
    fn push_diagnostics(&mut self) {
        let targets: Vec<ClientId> = self
            .clients
            .lock()
            .unwrap()
            .keys()
            .copied()
            .filter(|client| {
                self.client_config(*client)
                    .is_some_and(|cfg| !cfg.pull_diagnostics)
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let open: Vec<(FileId, i32)> = self.open_files.iter().map(|(id, v)| (*id, *v)).collect();
        for target in targets {
            // 不同客户端的语言/配置可能不同，各算各的诊断；只推给这一个客户端。
            for (file_id, version) in &open {
                let snap = self.snapshot_for(target);
                let tx = self.task_tx.clone();
                let (file_id, version) = (*file_id, *version);
                self.pool.spawn(Tier::Normal, move || {
                    base_db::set_lang(snap.lang);
                    // 被取消时什么都不发：打断它的那次编辑会触发下一轮
                    if let Ok(Some((url, diagnostics))) =
                        handlers::compute_diagnostics(&snap, file_id)
                    {
                        let _ = tx.send(Task::Diagnostics {
                            url,
                            version: Some(version),
                            diagnostics,
                            clients: vec![target],
                        });
                    }
                });
            }
        }
    }

    /// 输入或导入时修改接连到达：第一次修改之后等一小段时间再发，期间的修改都算在这一次里。
    fn notify_markers_changed(&mut self) {
        if self.any_client_config(|cfg| cfg.spring_bean_markers_changed)
            && self.bean_markers_changed_at.is_none()
        {
            self.bean_markers_changed_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if self.any_client_config(|cfg| cfg.spring_aop_markers_changed)
            && self.aop_markers_changed_at.is_none()
        {
            self.aop_markers_changed_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if self.any_client_config(|cfg| cfg.spring_event_markers_changed)
            && self.event_markers_changed_at.is_none()
        {
            self.event_markers_changed_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if self.any_client_config(|cfg| cfg.spring_config_associations_changed)
            && self.config_associations_changed_at.is_none()
        {
            self.config_associations_changed_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
    }

    /// 语义结果整体变了（工程重新导入、索引完成）：让客户端重新取。
    fn refresh_client(&mut self) {
        self.push_diagnostics();
        self.notify_markers_changed();
        if self.any_client_config(|cfg| cfg.pull_diagnostics && cfg.diagnostic_refresh) {
            self.diagnostic_refresh_at = None;
            self.request_clients_where::<lsp_types::request::WorkspaceDiagnosticRefresh>(
                (),
                |cfg| cfg.pull_diagnostics && cfg.diagnostic_refresh,
            );
        }
        if self.any_client_config(|cfg| cfg.semantic_tokens_refresh) {
            self.request_clients_where::<lsp_types::request::SemanticTokensRefresh>((), |cfg| {
                cfg.semantic_tokens_refresh
            });
        }
    }

    // ------------------------------------------------------------------
    // 工程导入与索引
    // ------------------------------------------------------------------

    /// 在独立线程上导入工程（可能要跑 mvn / gradle，耗时不可控）。
    fn start_project_load(&mut self) {
        if self.loading {
            self.reload_requested = true;
            return;
        }
        if self.roots.is_empty() {
            // 独立 daemon 在第一个窗口接入前没有工作区；等 initialize 之后再导入。
            self.reload_requested = false;
            self.reload_config = None;
            return;
        }
        self.loading = true;
        self.begin_progress(LOAD_TOKEN, base_db::trs!("导入工程", "Importing project"));

        // 每个窗口的根单独一组；没有窗口在线时（空闲期间的重新导入）留着的根算一组
        let mut windows: Vec<(ClientId, Vec<PathBuf>)> = self
            .client_roots
            .iter()
            .map(|(client, roots)| (*client, roots.clone()))
            .collect();
        windows.sort_by_key(|(client, _)| *client);
        let mut windows: Vec<Vec<PathBuf>> = windows.into_iter().map(|(_, roots)| roots).collect();
        if windows.iter().all(|roots| roots.is_empty()) {
            windows = vec![self.roots.clone()];
        }
        // 工程导入始终以引擎客户端的配置/语言为准；其他窗口改根或断开只触发重载，
        // 不能把自己的 JDK/Maven/编码等选项带进共享工程。
        let load_config = self
            .reload_config
            .take()
            .unwrap_or_else(|| self.engine_config.clone());
        load_config.apply_project_model_settings();
        let options = load_config.load_options();
        let fallback_encoding = load_config.fallback_encoding();
        let kotlin_stubs = load_config.user.kotlin_stubs.clone();
        let load_lang = self
            .engine_client
            .and_then(|client| self.client_langs.get(&client).copied())
            .unwrap_or_else(base_db::lang);
        let tx = self.task_tx.clone();
        let spawned = std::thread::Builder::new()
            .name("ja-project-load".to_owned())
            .spawn(move || {
                base_db::set_lang(load_lang);
                let mut project = project_model::load_window_projects(&windows, &options);
                if let Some(stubs) = &kotlin_stubs {
                    crate::kotlin_stubs::add_source_roots(&mut project.graph, stubs);
                }
                let class_path =
                    project_model::build_class_paths(&project.graph, &project.platforms);
                let encodings = vfs::SourceEncodings::new(project.graph.source_root_encodings())
                    .with_fallback(fallback_encoding);
                let files = vfs::load_java_files(&project.graph.all_source_roots(), &encodings);
                let module_roots: Vec<PathBuf> = project
                    .graph
                    .modules
                    .iter()
                    .map(|m| m.root.clone())
                    .collect();
                let mut configs = vfs::load_spring_configs(&module_roots);
                configs.extend(vfs::load_dir_configs(
                    &module_roots,
                    &project.graph.all_source_roots(),
                ));
                let loaded: Vec<PathBuf> = configs.iter().map(|file| file.path.clone()).collect();
                let lombok_configs =
                    vfs::load_lombok_configs(&project.graph.all_source_roots(), &loaded);
                let _ = tx.send(Task::ProjectLoaded(Box::new(ProjectLoad {
                    project,
                    class_path,
                    files,
                    configs,
                    fallback_encoding,
                    lombok_configs,
                })));
            });
        if let Err(err) = spawned {
            self.loading = false;
            self.end_progress(LOAD_TOKEN, None);
            self.show_message(
                lsp_types::MessageType::ERROR,
                base_db::tr!(
                    "无法启动工程导入: {err}",
                    "Failed to start the project import: {err}"
                ),
            );
        }
    }

    /// 新建的空 `.java` 文件：填上 package 声明和同名的类（`workspace/applyEdit`）。
    /// 工程还没导入完时先记下来，导入完再填（那时才知道源码根）。
    fn fill_new_file(&mut self, path: PathBuf) {
        let enabled = self.config.apply_edit && self.config.user.new_file_template.unwrap_or(true);
        if !enabled
            || path.extension().is_none_or(|e| e != "java")
            || self.skeleton_done.contains(&path)
        {
            return;
        }
        // 磁盘上已经有内容的文件（比如被清空了还没保存）不动
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > 0) {
            return;
        }
        if self.loading && self.project.modules.is_empty() {
            let owner = self.current_client.unwrap_or(ClientId(0));
            if !self
                .pending_skeletons
                .iter()
                .any(|(pending, _)| pending == &path)
            {
                self.pending_skeletons.push((path, owner));
            }
            return;
        }
        // 文件仍然开着并且还是空的
        let still_empty = {
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            vfs.file_id(&path).is_some_and(|id| {
                self.open_files.contains_key(&id)
                    && vfs.file_contents(id).is_some_and(|t| t.trim().is_empty())
            })
        };
        if !still_empty {
            return;
        }
        let Some(package) = handlers::package_for_new_file(&path, &self.project.all_source_roots())
        else {
            return;
        };
        let Some(text) = handlers::new_file_skeleton(&path, &package) else {
            return;
        };
        let Ok(uri) = Url::from_file_path(&path) else {
            return;
        };
        self.skeleton_done.insert(path);
        let start = lsp_types::Position::new(0, 0);
        let edit = lsp_types::TextEdit {
            range: lsp_types::Range::new(start, start),
            new_text: text,
        };
        let mut changes = std::collections::HashMap::new();
        changes.insert(uri, vec![edit]);
        self.request::<lsp_types::request::ApplyWorkspaceEdit>(
            lsp_types::ApplyWorkspaceEditParams {
                label: Some(base_db::trs!("新建 Java 文件", "New Java file").to_owned()),
                edit: lsp_types::WorkspaceEdit {
                    changes: Some(changes),
                    ..Default::default()
                },
            },
            |_, _| {},
        );
    }

    /// 后台下载跳转时发现缺少的源码包（一次一个，按请求顺序）。
    fn download_wanted_sources(&mut self) {
        self.source_downloads
            .extend(self.libraries.take_wanted_sources());
        if self.downloading_sources || self.source_downloads.is_empty() {
            return;
        }
        let jar = self.source_downloads.remove(0);
        let root = self
            .roots
            .first()
            .cloned()
            .unwrap_or_else(|| PathBuf::from("."));
        let tx = self.task_tx.clone();
        let lang = base_db::lang();
        self.downloading_sources = true;
        let spawned = std::thread::Builder::new()
            .name("download-sources".to_owned())
            .spawn(move || {
                base_db::set_lang(lang);
                let sources = project_model::download_sources(&jar, &root);
                let _ = tx.send(Task::SourcesDownloaded { jar, sources });
            });
        if spawned.is_err() {
            self.downloading_sources = false;
        }
    }

    /// 源码包下载好了（或者客户端挂上了源码包）：记进工程模型（悬停的文档、参数名随之更新），
    /// 已经生成的桩文件就地换成源码。`replace`：已经有源码包时也换成这一个。
    fn use_downloaded_sources(&mut self, jar: &Path, sources: PathBuf, replace: bool) {
        let mut base = (*self.base_project).clone();
        let mut base_changed = false;
        for library in &mut base.libraries {
            if library.jar == jar
                && (library.sources.is_none() || replace)
                && library.sources.as_ref() != Some(&sources)
            {
                library.sources = Some(sources.clone());
                base_changed = true;
            }
        }
        if base_changed {
            self.base_project = Arc::new(base);
        }
        // 只在快照里的库不在 base_project 里：合并之后也要挂上源码包
        let (mut graph, _) = library_snapshot::apply(&self.base_project, &self.library_snapshot);
        let mut graph_changed = false;
        for library in &mut graph.libraries {
            let candidate = self
                .attached_sources
                .get(&library.jar)
                .cloned()
                .or_else(|| {
                    (library.jar == jar && (library.sources.is_none() || replace))
                        .then(|| sources.clone())
                });
            if let Some(candidate) = candidate {
                if library.sources.as_ref() != Some(&candidate) {
                    library.sources = Some(candidate);
                    graph_changed = true;
                }
            }
        }
        if base_changed || graph_changed {
            self.project = Arc::new(graph);
            self.host.apply_change(Change {
                project: Some(self.project.clone()),
                ..Default::default()
            });
        }
        self.libraries.clear();
        let replaced = self.libraries.replace_stubs(
            jar,
            &sources,
            self.class_path
                .jdks(&self.project)
                .map(|jdk| jdk.home.as_path()),
        );
        tracing::info!(
            "{} 用上了源码包，替换了 {} 个桩文件",
            jar.display(),
            replaced.len()
        );
        // 开着的桩文件：磁盘内容变了，按文件变更处理（客户端也会重新加载）
        if !replaced.is_empty() {
            self.on_paths_changed(replaced);
        }
    }

    fn on_project_loaded(&mut self, load: ProjectLoad) {
        self.loading = false;
        // 重新导入会重建类路径：还在后台跑的 replaceLibraries 构建结果作废
        self.library_build_generation += 1;
        let ProjectLoad {
            project,
            class_path,
            files,
            configs,
            fallback_encoding,
            lombok_configs,
        } = load;
        for message in &project.messages {
            self.show_message(lsp_types::MessageType::WARNING, message.clone());
        }
        tracing::info!(
            "工程导入完成: {:?}, {} 个模块, {} 个依赖, {} 个源文件, {} 个二进制类",
            project.kind,
            project.graph.modules.len(),
            project.graph.libraries.len(),
            files.len(),
            class_path.class_count(),
        );
        self.source_encodings = vfs::SourceEncodings::new(project.graph.source_root_encodings())
            .with_fallback(fallback_encoding);
        let gaps = crate::gaps::Gaps::of(&project);
        let mut graph = project.graph;
        self.attach_sources_to_libraries(&mut graph);
        self.base_project = Arc::new(graph);
        let (mut graph, _) = library_snapshot::apply(&self.base_project, &self.library_snapshot);
        // 快照里的库不在 base_project 里：挂上的源码包在合并之后也要应用
        self.attach_sources_to_libraries(&mut graph);
        self.project = Arc::new(graph);
        // 没有外部库时沿用导入线程已经建好的类路径，避免重新索引一遍依赖
        if self.library_snapshot.is_empty() {
            self.class_path = Arc::new(class_path);
            self.managed_fingerprint = None;
        } else {
            self.class_path = Arc::new(project_model::build_class_paths(
                &self.project,
                class_path.plan(),
            ));
            let managed =
                library_snapshot::managed_library_ids(&self.project, &self.library_snapshot);
            self.managed_fingerprint = Some(self.class_path.fingerprint_of(&managed));
        }
        self.gaps = Arc::new(gaps);
        self.build_files = project.build_files;
        self.libraries.clear();

        // 不再打开的根：清掉它的文件，并换一个新的分析库，salsa 不会释放已删除文件的输入和
        // 结果。其余的重新导入沿用原来的分析库，没有变的文件不用重新解析。
        let removed_roots = std::mem::take(&mut self.unload_roots);
        let reset = !removed_roots.is_empty();
        if reset {
            let pruned: Vec<(FileId, PathBuf)> = {
                let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
                vfs.iter()
                    .filter(|(_, path)| {
                        removed_roots.iter().any(|root| path.starts_with(root))
                            && !self.roots.iter().any(|root| path.starts_with(root))
                            // 别的窗口可以打开自己的根之外的文件：它还开着，编辑器里的文本不能丢
                            && !self.open_by.contains_key(*path)
                    })
                    .map(|(id, path)| (id, path.to_path_buf()))
                    .collect()
            };
            let pruned_ids: FxHashSet<FileId> = pruned.iter().map(|(id, _)| *id).collect();
            let pruned_paths: FxHashSet<PathBuf> =
                pruned.iter().map(|(_, path)| path.clone()).collect();
            {
                let mut vfs = self.vfs_mut();
                for path in &pruned_paths {
                    vfs.set_disk_contents(path, None);
                    vfs.set_overlay(path, None);
                }
            }
            for path in &pruned_paths {
                if let Ok(url) = proto::path_to_url(path) {
                    self.semantic_tokens.remove(&url);
                }
            }
            self.open_files.retain(|id, _| !pruned_ids.contains(id));
            self.open_by.retain(|path, _| !pruned_paths.contains(path));
            self.pending_opens.retain(|id| !pruned_ids.contains(id));
            self.signatures
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|id, _| !pruned_ids.contains(id));
            self.pending_skeletons
                .retain(|(path, _)| !pruned_paths.contains(path));
            self.skeleton_done
                .retain(|path| !pruned_paths.contains(path));
            self.priming = false;
            self.host = AnalysisHost::new();
        }

        let kinds: Vec<(FileId, FileKind)> = {
            let loaded: FxHashSet<PathBuf> = files
                .iter()
                .chain(&configs)
                .map(|file| file.path.clone())
                .collect();
            let mut vfs = self.vfs_mut();
            for file in files.into_iter().chain(configs) {
                vfs.set_disk_contents(&file.path, Some(file.text));
            }
            // 新工程里没有的旧文件：清掉磁盘内容，让删除进入数据库。已关闭的文件立即删除；
            // 打开着的文件只剩覆盖层（请求还要用），编辑器关闭时再按删除处理。
            // 依赖库物化出来的文件来自类路径、不在导入的源文件列表里，不能删。
            for path in stale_paths(&vfs, &loaded, |path| self.libraries.is_library_path(path)) {
                vfs.set_disk_contents(&path, None);
            }
            vfs.iter()
                .filter(|(_, path)| !vfs::is_resource_file(path))
                .map(|(id, path)| (id, self.file_kind(path)))
                .collect()
        };
        let (mut files, mut opened, _, _) = self.take_file_changes();
        if reset {
            // 新的分析库是空的：留下的文件都要重新进库，打开的文件带上编辑器的当前内容
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            files = vfs
                .iter()
                .filter(|(id, path)| {
                    path.extension().is_some_and(|ext| ext == "java")
                        && !self.duplicate_spellings.contains(id)
                })
                .filter_map(|(id, path)| {
                    let text = vfs.file_contents(id)?.clone();
                    let kind = self.file_kind(path);
                    Some((
                        id,
                        Some(FileChange::at_path(&path.to_string_lossy(), text, kind)),
                    ))
                })
                .collect();
            opened = self.open_files.keys().copied().collect();
        }
        let change = Change {
            files,
            opened,
            kinds,
            project: Some(self.project.clone()),
            class_paths: Some(self.class_path.clone()),
            // 模块编号可能变了：资源文件总是整体重建
            resources: Some(self.all_resources()),
            lombok_configs: Some(Arc::new(
                lombok_configs.into_iter().map(Arc::from).collect(),
            )),
        };
        self.host.apply_change(change);
        self.end_progress(LOAD_TOKEN, None);
        // 导入期间存起来的请求；客户端已经取消、关闭或发起过 shutdown 的不再处理，
        // 按发起请求的客户端逐个派发（响应要回到对应的窗口）
        // 马上还要再导入一次时（例如导入期间又有窗口接入）留到那次之后：现在的工程里还没有它的根
        let deferred = if self.reload_requested && !self.roots.is_empty() {
            Vec::new()
        } else {
            std::mem::take(&mut self.deferred_requests)
        };
        for (client, request) in deferred {
            if self.shutting_down.contains(&client)
                || !self.clients.lock().unwrap().contains_key(&client)
            {
                continue;
            }
            let previous_client = self.current_client.replace(client);
            let previous_config = self.config.clone();
            let previous_lang = base_db::lang();
            if let Some(config) = self.client_configs.get(&client) {
                self.config = config.clone();
            }
            if let Some(&lang) = self.client_langs.get(&client) {
                base_db::set_lang(lang);
            }
            if !self.req_queue().incoming.is_completed(&request.id) {
                self.dispatch(request);
            }
            self.current_client = previous_client;
            self.config = previous_config;
            base_db::set_lang(previous_lang);
        }
        for (path, client) in std::mem::take(&mut self.pending_skeletons) {
            if self.shutting_down.contains(&client)
                || !self.clients.lock().unwrap().contains_key(&client)
            {
                continue;
            }
            let previous_client = self.current_client.replace(client);
            let previous_config = self.config.clone();
            let previous_lang = base_db::lang();
            if let Some(config) = self.client_configs.get(&client) {
                self.config = config.clone();
            }
            if let Some(&lang) = self.client_langs.get(&client) {
                base_db::set_lang(lang);
            }
            self.fill_new_file(path);
            self.current_client = previous_client;
            self.config = previous_config;
            base_db::set_lang(previous_lang);
        }

        if self.reload_requested {
            self.reload_requested = false;
            self.start_project_load();
        }
        self.start_fallback_watcher();
        self.start_priming();
        self.refresh_client();
    }

    /// 索引建好之后释放被取代的旧缓存。重新导入换掉了类路径和工程结构，旧的一整代结果
    /// （包括旧的类路径）按 salsa 的做法要等到下一次编辑才释放，在那之前多占一份内存。
    /// 还有请求在用快照时不打断它们，稍后再试。
    fn release_replaced_results(&mut self) {
        self.release_replaced_at = None;
        if self.host.release_replaced_results() {
            // 旧结果在这个线程上释放，空出来的页大多属于当初分配它们的 rayon/任务线程
            crate::release_idle_worker_memory(&self.pool);
        } else {
            self.release_replaced_at = Some(Instant::now() + RELEASE_REPLACED_RETRY);
        }
    }

    /// 后台预热：解析全部源文件、建立符号索引。
    fn start_priming(&mut self) {
        if self.priming {
            return;
        }
        self.priming = true;
        self.begin_progress(INDEX_TOKEN, base_db::trs!("建立索引", "Indexing"));
        let analysis = self.host.analysis();
        let lang = base_db::lang();
        let tx = self.task_tx.clone();
        self.pool.spawn(Tier::Background, move || {
            base_db::set_lang(lang);
            let start = Instant::now();
            let task = match analysis.prime_caches() {
                Ok((files, symbols)) => Task::Primed {
                    files,
                    symbols,
                    millis: start.elapsed().as_millis(),
                },
                Err(_) => Task::PrimeCancelled,
            };
            // 先放掉快照：收到 Primed 时要释放旧缓存（见 release_replaced_results）
            drop(analysis);
            let _ = tx.send(task);
        });
    }

    fn on_task(&mut self, task: Task) {
        match task {
            Task::Response(client, mut response) => {
                self.finish_library_scan(&mut response);
                self.respond_to(client, response);
            }
            Task::LibraryUsagesPlanned { request, plan } => {
                // 扫描期间客户端取消了请求：已经回复过，不必再搜
                if self.req_queue().incoming.is_completed(&request.id) {
                    return;
                }
                if let Some(plan) = plan {
                    self.load_library_files(&request.id, plan);
                }
                self.dispatch_now(request);
            }
            Task::Diagnostics {
                url,
                version,
                diagnostics,
                clients,
            } => {
                // 过期的结果（文件在计算期间又被改了）直接丢弃
                let current = proto::url_to_path(&url)
                    .ok()
                    .and_then(|path| self.vfs.read().ok()?.file_id(&path))
                    .and_then(|id| self.open_files.get(&id).copied());
                if version.is_some() && current != version {
                    return;
                }
                let params = serde_json::to_value(lsp_types::PublishDiagnosticsParams {
                    uri: url,
                    diagnostics,
                    version,
                })
                .unwrap_or(serde_json::Value::Null);
                let message = Message::Notification(Notification {
                    method: lsp_types::notification::PublishDiagnostics::METHOD.to_owned(),
                    params,
                });
                let senders: Vec<Sender<Message>> = {
                    let map = self.clients.lock().unwrap();
                    clients
                        .iter()
                        .filter(|client| {
                            !self.shutting_down.contains(client)
                                && self
                                    .client_config(**client)
                                    .is_some_and(|cfg| !cfg.pull_diagnostics)
                        })
                        .filter_map(|client| map.get(client).cloned())
                        .collect()
                };
                for sender in senders {
                    let _ = sender.send(message.clone());
                }
            }
            Task::ProjectLoaded(load) => self.on_project_loaded(*load),
            Task::SourcesDownloaded { jar, sources } => {
                self.downloading_sources = false;
                if let Some(sources) = sources {
                    self.use_downloaded_sources(&jar, sources, false);
                }
                self.download_wanted_sources();
            }
            Task::Primed {
                files,
                symbols,
                millis,
            } => {
                self.priming = false;
                crate::release_idle_worker_memory(&self.pool);
                self.release_replaced_results();
                tracing::info!("索引完成: {files} 个文件, {symbols} 个符号, {millis} ms");
                self.end_progress(
                    INDEX_TOKEN,
                    Some(base_db::tr!(
                        "{files} 个文件, {symbols} 个符号",
                        "{files} files, {symbols} symbols"
                    )),
                );
            }
            Task::FilesChanged(paths) => self.on_paths_changed(paths),
            Task::LibrariesBuilt {
                client,
                id,
                generation,
                snapshot,
                graph,
                class_path,
                fingerprint,
                path_changed,
                missing,
                unresolved,
            } => {
                // 请求已被取消（`$/cancelRequest` 已经回复过）：结果不再回复
                if self
                    .req_queues
                    .entry(client)
                    .or_default()
                    .incoming
                    .is_completed(&id)
                {
                    return;
                }
                let mut result = library_snapshot::result(&snapshot, &graph, missing, unresolved);
                if generation != self.library_build_generation {
                    // 更新的快照或重新导入取代了这次构建：不应用，changed 保持 0
                    self.respond_to(client, Response::new_ok(id, result));
                    return;
                }
                let contents_changed = self
                    .managed_fingerprint
                    .is_some_and(|previous| previous != fingerprint);
                result.changed = if path_changed > 0 {
                    path_changed
                } else if contents_changed {
                    1
                } else {
                    0
                };
                self.library_snapshot = snapshot;
                if path_changed > 0 || contents_changed {
                    self.managed_fingerprint = Some(fingerprint);
                    self.project = graph;
                    self.class_path = class_path;
                    self.libraries.clear();
                    let (kinds, files, opened, resources) = self.after_class_path_replaced();
                    self.host.apply_change(Change {
                        files,
                        opened,
                        kinds,
                        resources,
                        lombok_configs: None,
                        project: Some(self.project.clone()),
                        class_paths: Some(self.class_path.clone()),
                    });
                    self.refresh_client();
                }
                self.respond_to(client, Response::new_ok(id, result));
            }
            Task::PrimeCancelled => {
                // 已解析的部分留在缓存里，重来的代价只是剩余的文件
                self.priming = false;
                self.end_progress(INDEX_TOKEN, None);
                self.start_priming();
            }
        }
    }
}

/// 按方法名把请求路由到处理函数，并安排到线程池上执行。
struct Dispatcher<'a> {
    state: &'a mut GlobalState,
    request: Option<Request>,
}

impl Dispatcher<'_> {
    fn on<R>(
        &mut self,
        tier: Tier,
        handler: fn(Snapshot, R::Params) -> anyhow::Result<R::Result>,
    ) -> &mut Self
    where
        R: lsp_types::request::Request + 'static,
        R::Params: serde::de::DeserializeOwned + Send + 'static,
        R::Result: serde::Serialize,
    {
        let Some(request) = self.request.take_if(|request| request.method == R::METHOD) else {
            return self;
        };
        let id = request.id;
        let params: R::Params = match serde_json::from_value(request.params) {
            Ok(params) => params,
            Err(err) => {
                self.state.respond(Response::new_err(
                    id,
                    ErrorCode::InvalidParams as i32,
                    err.to_string(),
                ));
                return self;
            }
        };

        let client = self.state.current_client.unwrap_or(ClientId(0));
        let snap = self.state.snapshot_for(client);
        let tx = self.state.task_tx.clone();
        self.state.pool.spawn(tier, move || {
            base_db::set_lang(snap.lang);
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(snap, params)));
            let response = match outcome {
                Ok(Ok(result)) => match serde_json::to_value(result) {
                    Ok(value) => Response::new_ok(id, value),
                    Err(err) => {
                        Response::new_err(id, ErrorCode::InternalError as i32, err.to_string())
                    }
                },
                // 查询被新的编辑取消：让客户端重发
                Ok(Err(err)) if err.is::<ide::Cancelled>() => Response::new_err(
                    id,
                    ErrorCode::ContentModified as i32,
                    "content modified".to_owned(),
                ),
                // 操作本身不成立（重命名冲突等）：消息原样交给用户
                Ok(Err(err)) if err.is::<handlers::UserError>() => {
                    Response::new_err(id, ErrorCode::RequestFailed as i32, err.to_string())
                }
                Ok(Err(err)) => {
                    Response::new_err(id, ErrorCode::InternalError as i32, format!("{err:#}"))
                }
                Err(_) => Response::new_err(
                    id,
                    ErrorCode::InternalError as i32,
                    base_db::tr!(
                        "处理请求时发生内部错误",
                        "Internal error while handling the request"
                    ),
                ),
            };
            let _ = tx.send(Task::Response(client, response));
        });
        self
    }

    fn finish(&mut self) {
        if let Some(request) = self.request.take() {
            self.state.respond(Response::new_err(
                request.id,
                ErrorCode::MethodNotFound as i32,
                base_db::tr!(
                    "不支持的请求: {}",
                    "Unsupported request: {}",
                    request.method
                ),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rustc_hash::FxHashSet;
    use vfs::{ChangeKind, Vfs};

    use super::*;

    #[test]
    fn maven_config_is_a_build_file_only_under_dot_mvn() {
        assert!(is_build_file("/w/.mvn/maven.config".as_ref()));
        assert!(!is_build_file("/w/conf/maven.config".as_ref()));
        assert!(!is_build_file("/w/.mvn/jvm.config".as_ref()));
    }

    /// 重新导入后：新工程之外、已关闭的文件要删掉；打开着的文件留到编辑器关闭时；
    /// 依赖库物化出来的文件不参与。
    #[test]
    fn reimport_removes_files_that_left_the_project() {
        let mut vfs = Vfs::default();
        let kept = PathBuf::from("/w/src/app/Kept.java");
        let removed = PathBuf::from("/w/extra/src/app/Removed.java");
        let open_removed = PathBuf::from("/w/extra/src/app/OpenRemoved.java");
        let library = PathBuf::from("/cache/java-analyzer/sources/src/abc/java/util/List.java");
        for path in [&kept, &removed, &open_removed, &library] {
            vfs.set_disk_contents(path, Some("class C {}".into()));
        }
        vfs.set_overlay(&open_removed, Some("class OpenRemoved { int x; }".into()));
        vfs.take_changes();

        let loaded = FxHashSet::from_iter([kept]);
        let stale = stale_paths(&vfs, &loaded, |path| path.starts_with("/cache"));
        assert_eq!(stale, vec![removed.clone(), open_removed.clone()]);

        for path in &stale {
            vfs.set_disk_contents(path, None);
        }
        let changes = vfs.take_changes();
        let removed_id = vfs.file_id(&removed).unwrap();
        assert!(changes.iter().any(
            |change| change.file_id == removed_id && matches!(change.kind, ChangeKind::Delete)
        ));

        // 打开着的文件还在：覆盖层不受影响，编辑器关闭时才按删除处理
        let open_id = vfs.file_id(&open_removed).unwrap();
        assert!(vfs.exists(open_id));
        assert_eq!(
            &**vfs.file_contents(open_id).unwrap(),
            "class OpenRemoved { int x; }"
        );
        assert!(!changes.iter().any(|change| change.file_id == open_id));
        vfs.set_overlay(&open_removed, None);
        assert!(vfs
            .take_changes()
            .iter()
            .any(|change| change.file_id == open_id && matches!(change.kind, ChangeKind::Delete)));
    }

    #[test]
    fn send_to_does_not_fall_back_to_primary_client() {
        let config = Arc::new(Config::new(
            &lsp_types::ClientCapabilities::default(),
            &serde_json::Value::Null,
            None,
        ));
        let clients: ClientMap = Default::default();
        let (primary_tx, primary_rx) = crossbeam_channel::unbounded();
        clients.lock().unwrap().insert(ClientId(0), primary_tx);
        let state = GlobalState::empty(config, clients);
        state.send_to(
            ClientId(9),
            Message::Notification(Notification {
                method: "test/stale".to_owned(),
                params: serde_json::Value::Null,
            }),
        );
        assert!(
            primary_rx.try_recv().is_err(),
            "发给已断开客户端的消息不能回退给 0 号主客户端"
        );
    }
}

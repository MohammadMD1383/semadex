//! The Rust engine. It stands between the semadex core and three programs:
//!
//! - `ridx lsp` answers questions about code. The compiler wrote its index to disk, so it needs
//!   little memory and agrees with the compiler.
//! - `cargo check` finds errors (`cargo.rs`).
//! - `rust-analyzer` does refactorings and expands macros, and runs only while they are asked for
//!   (`analyzer.rs`).

mod analyzer;
mod api;
mod api_diff;
mod audit;
mod away;
mod cargo;
mod child;
mod coverage;
mod debug;
mod graph;
mod keeps;
mod manifest;
mod mend;

mod builds;
mod early;
mod facade;
mod moving;
mod nested;
mod profile;
mod shape;
mod signature;
mod testing;
mod text;
mod through;
mod trial;

use analyzer::Analyzer;
use cargo::{Coverage, Problem, Report, Workspace};
use child::{Answer, Server, failure, read, write};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The Rust release that ridx is built with and runs inside. Projects keep their own.
pub const TOOLCHAIN: &str = include_str!("../toolchain").trim_ascii();
/// The token of the only progress the core hears about.
const LOADING: &str = "rust-engine/load";
/// How many re-exports of a name are looked into.
const MOST_IMPORTS: usize = 40;
/// So many places are asked whether they use an item of a library.
const MOST_USES: usize = 300;
/// An index that nothing works on for so long isn't coming.
const IDLE: Duration = Duration::from_secs(60);
/// The core gives up after 60 seconds.
const LIMIT: Duration = Duration::from_secs(50);

/// Requests whose answer is a list that has to be complete. They wait until the index has caught
/// up with the files; the others are answered at once from the index and the text.
const EXHAUSTIVE: [&str; 13] = [
    "textDocument/references",
    "textDocument/implementation",
    "textDocument/rename",
    "textDocument/prepareRename",
    "textDocument/prepareCallHierarchy",
    "callHierarchy/incomingCalls",
    "callHierarchy/outgoingCalls",
    "textDocument/prepareTypeHierarchy",
    "typeHierarchy/supertypes",
    "typeHierarchy/subtypes",
    "workspace/symbol",
    "ridx/safeDelete",
    "ridx/structuralReplace",
];

struct Engine {
    core: Arc<Mutex<std::io::Stdout>>,
    bin: PathBuf,
    ridx: OnceLock<Server>,
    root: OnceLock<PathBuf>,
    /// Until the first index is there, ridx's progress is ours.
    loading: Arc<AtomicBool>,
    loaded: early::Loaded,
    /// Process groups that make an index.
    making: Mutex<Vec<i32>>,
    /// Text of the documents the core has open.
    docs: Mutex<HashMap<PathBuf, String>>,
    /// Goes up when files change.
    generation: AtomicU64,
    workspaces: Mutex<BTreeMap<PathBuf, Arc<Workspace>>>,
    /// The workspace of a folder.
    owners: Mutex<HashMap<PathBuf, Option<PathBuf>>>,
    analyzer: Mutex<Analyzer>,
    nested: nested::Nested,
    builds: builds::Builds,
    facades: facade::Facades,
    /// Taken by the build whose index is made.
    turn: Mutex<()>,
    /// Itself, for work that goes on after an answer.
    me: OnceLock<std::sync::Weak<Engine>>,
    /// What `rustc` says about each platform.
    platforms: Mutex<HashMap<String, Arc<HashSet<String>>>>,
    /// How the core introduced itself.
    params: OnceLock<Value>,
    /// The last change that was compiled before it was made, with what it leads to.
    tried: Mutex<Option<(trial::Texts, Report)>>,
    /// The warning that the main workspace could not be indexed.
    unindexed: Mutex<Option<String>>,
    /// When an index was last tried again that a missing target prevented.
    retried: Mutex<Option<Instant>>,
}

fn main() -> std::process::ExitCode {
    coverage::stand_in();
    profile::stand_in();
    trial::stand_in();
    if std::env::args().nth(1).as_deref() == Some("debug") {
        debug::main();
        return 0.into();
    }
    if std::env::args().nth(1).as_deref() == Some("cargo") {
        return away::cargo(&std::env::args().skip(2).collect::<Vec<_>>());
    }
    // `rust-engine --version` and the like would otherwise wait for input.
    if std::env::args().len() > 1 {
        println!("rust-engine {} for semadex; it speaks LSP on stdin and stdout", env!("CARGO_PKG_VERSION"));
        return 0.into();
    }
    let bin = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.to_owned())).unwrap_or_default();
    let e = Arc::new(Engine {
        core: Arc::new(Mutex::new(std::io::stdout())),
        analyzer: Mutex::new(Analyzer::new(bin.join(format!("rust-analyzer{}", std::env::consts::EXE_SUFFIX)))),
        bin,
        ridx: OnceLock::new(),
        root: OnceLock::new(),
        loading: Arc::new(AtomicBool::new(false)),
        loaded: Default::default(),
        making: Default::default(),
        docs: Default::default(),
        generation: AtomicU64::new(0),
        workspaces: Default::default(),
        owners: Default::default(),
        nested: Default::default(),
        builds: Default::default(),
        facades: Default::default(),
        turn: Default::default(),
        me: Default::default(),
        platforms: Default::default(),
        params: OnceLock::new(),
        tried: Default::default(),
        unindexed: Default::default(),
        retried: Default::default(),
    });
    let _ = e.me.set(Arc::downgrade(&e));
    let idle = e.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(10));
            // Taken: it is at work, so not idle.
            if let Ok(mut a) = idle.analyzer.try_lock() {
                a.stop_idle();
            }
            idle.builds.stop(true);
        }
    });
    let mut input = std::io::stdin().lock();
    while let Some(mut m) = read(&mut input) {
        let method = m["method"].as_str().unwrap_or("").to_owned();
        if method == "initialize"
            && let Some(root) = m["params"]["rootUri"].as_str().and_then(text::path_of)
        {
            away::begin(&root);
        }
        if let Some(a) = away::get() {
            a.inward(&mut m["params"]);
        }
        match m.get("id").filter(|i| !i.is_null()).cloned() {
            None if method == "exit" => break,
            None => e.notified(&method, &m["params"]),
            Some(id) => {
                let e = e.clone();
                let p = m["params"].clone();
                std::thread::spawn(move || {
                    let a = e.asked(&method, p);
                    let mut r = json!({"jsonrpc": "2.0", "id": id});
                    match a {
                        Ok(v) => r["result"] = v,
                        Err(v) => r["error"] = v,
                    }
                    e.say(&r);
                });
            }
        }
    }
    e.stop();
    0.into()
}

/// The only way out to the core.
fn tell(core: &Mutex<std::io::Stdout>, mut m: Value) {
    if let Some(a) = away::get() {
        a.outward(&mut m);
    }
    let _ = write(&mut *core.lock().unwrap_or_else(|e| e.into_inner()), &m);
}

/// An index belongs to the folder it was made in. In a copy of a project ridx would take it for its own, and either wait
/// for one of the copy or answer with places in the original.
pub fn drop_copied_indexes(workspace: &Path) {
    let target = workspace.join("target");
    let made = |d: &Path| -> Option<PathBuf> {
        let m: Value = serde_json::from_str(&std::fs::read_to_string(d.join("ridx_manifest.json")).ok()?).ok()?;
        Some(PathBuf::from(m["base_out_dir"].as_str()?))
    };
    let of_ridx = |d: &PathBuf| d.file_name().is_some_and(|n| n.to_string_lossy().starts_with("ridx"));
    let all: Vec<PathBuf> = std::fs::read_dir(&target).into_iter().flatten().flatten().map(|e| e.path()).filter(of_ridx).collect();
    let copied = |d: &PathBuf| made(d).is_some_and(|m| d.canonicalize().is_ok_and(|own| own != m.canonicalize().unwrap_or(m)));
    if all.iter().any(copied) {
        // What the compiler left for them names the other folder too.
        for d in all {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

impl Engine {
    fn say(&self, m: &Value) {
        tell(&self.core, m.clone());
    }

    fn progress(&self, token: &str, value: Value) {
        self.say(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": token, "value": value}}));
    }

    fn warn(&self, message: &str) {
        self.say(&json!({"jsonrpc": "2.0", "method": "window/showMessage", "params": {"type": 2, "message": message}}));
    }

    /// Says what the answer that follows doesn't cover.
    fn left_out(&self, message: &str) {
        self.say(&json!({"jsonrpc": "2.0", "method": "semadex/note", "params": {"message": message}}));
    }

    fn ridx(&self) -> Result<&Server, Value> {
        self.ridx.get().ok_or_else(|| failure("the engine is not initialized"))
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    fn root(&self) -> &Path {
        self.root.get().map_or(Path::new("/"), PathBuf::as_path)
    }

    fn stop(&self) {
        if let Ok(mut a) = self.analyzer.lock() {
            a.stop();
        }
        if let Some(r) = self.ridx.get() {
            r.stop();
        }
        self.builds.stop(false);
        for group in self.making.lock().unwrap().iter() {
            #[cfg(unix)]
            // SAFETY: plain system call; the group is one that was started here and has not ended.
            unsafe { libc::kill(-group, libc::SIGTERM) };
            #[cfg(windows)]
            let _ = Command::new("taskkill")
                .args(["/T", "/F", "/PID", &group.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }

    fn initialize(&self, mut params: Value) -> Answer {
        let root = params["rootUri"].as_str().and_then(text::path_of).ok_or_else(|| failure("rootUri is missing"))?;
        if analyzer::library().is_none() {
            return Err(failure(format!(
                "the Rust plugin reads compiler data of Rust {TOOLCHAIN}, which is not installed. Your project keeps its own \
                 toolchain; this one is only added: rustup toolchain install {TOOLCHAIN} --profile minimal --component rust-src"
            )));
        }
        let (core, loading) = (self.core.clone(), self.loading.clone());
        let hear = move |method: &str, p: &Value| {
            let params = match method {
                // Under our own token: one that ends after the loading is over would keep the core waiting.
                "$/progress" if loading.load(Ordering::SeqCst) && p["value"]["message"].is_string() => {
                    json!({"token": LOADING, "value": {"kind": "report", "message": p["value"]["message"]}})
                }
                "window/showMessage" if p["type"].as_u64().is_some_and(|t| t <= 2) => p.clone(),
                _ => return,
            };
            tell(&core, json!({"jsonrpc": "2.0", "method": method, "params": params}));
        };
        drop_copied_indexes(&root);
        let server = self.start_ridx(&root, "ridx", hear)?;
        params["initializationOptions"] = json!({"checkOnSave": false, "lowMemory": cargo::available_memory() < 2500});
        let _ = self.params.set(params.clone());
        let mut answer = server.request("initialize", params, LIMIT)?;
        let caps = &mut answer["capabilities"];
        caps["diagnosticProvider"] = json!({"interFileDependencies": true, "workspaceDiagnostics": true});
        caps["codeActionProvider"] =
            json!({"codeActionKinds": ["quickfix", "refactor", "source.organizeImports"], "resolveProvider": true});
        let of =
            |kind: &str| json!({"scheme": "file", "pattern": {"glob": if kind == "folder" { "**" } else { "**/*.rs" }, "matches": kind}});
        caps["workspace"]["fileOperations"]["willRename"] = json!({"filters": [of("file"), of("folder")]});
        caps["experimental"] = json!({"expandMacro": true, "newErrors": true});
        let _ = self.root.set(root);
        let _ = self.ridx.set(server);
        Ok(answer)
    }

    fn ridx_bin(&self) -> PathBuf {
        self.bin.join(format!("ridx{}", std::env::consts::EXE_SUFFIX))
    }

    /// A server that answers from the index in the folder `index` of `target`.
    fn start_ridx(&self, root: &Path, index: &str, hear: impl Fn(&str, &Value) + Send + 'static) -> Result<Server, Value> {
        let mut c = self.ridx_command(root, index);
        // Every change is indexed as soon as it is seen: the core only reports one when it has a question.
        c.arg("lsp").env("RIDX_REINDEX_ON_SAVE", "1").env("RIDX_CHECK_ON_SAVE", "0");
        Server::start("ridx", c, hear).map_err(|e| failure(format!("could not start {}: {e}", self.ridx_bin().display())))
    }

    fn ridx_command(&self, root: &Path, index: &str) -> Command {
        let ridx = self.ridx_bin();
        let mut c = cargo::command(ridx.to_str().unwrap_or("ridx"));
        c.current_dir(root).env("RIDX_INDEX_NAME", index);
        if cargo::is_nightly(root) {
            c.env("RUSTC_BOOTSTRAP", "1");
        }
        c
    }

    /// Builds the first index, or brings the one on disk up to date, while the core waits.
    fn load(self: &Arc<Self>) {
        self.progress(LOADING, json!({"kind": "begin", "title": "Indexing"}));
        self.loading.store(true, Ordering::SeqCst);
        let e = self.clone();
        std::thread::spawn(move || {
            let Ok(ridx) = e.ridx() else { return e.loaded.finish() };
            let main = e.root().join("Cargo.toml").is_file();
            if main {
                // ridx keeps to the features its index was made with, so other ones are chosen here.
                let settings = Workspace::new(e.root().to_owned()).settings();
                if !settings.is_default() {
                    let _ = e.index(e.root(), &settings.flags(), "ridx", LOADING);
                }
            }
            ridx.notify("initialized", json!({}));
            if main && let Err(m) = e.wait_indexed(ridx, e.root(), Duration::from_secs(24 * 3600)) {
                e.warn(&m);
                *e.unindexed.lock().unwrap() = Some(m);
            }
            e.loading.store(false, Ordering::SeqCst);
            e.progress(LOADING, json!({"kind": "end"}));
            e.loaded.finish();
            e.wake_builds();
        });
    }

    fn index(&self, root: &Path, flags: &[String], name: &str, token: &str) -> std::io::Result<std::process::ExitStatus> {
        let mut c = self.ridx_command(root, name);
        c.env("CARGO_TERM_PROGRESS_WHEN", "always").env("CARGO_TERM_PROGRESS_WIDTH", "100");
        // stdout belongs to the core.
        c.arg("index").arg(root).args(flags).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        c.process_group(0);
        let mut child = c.spawn()?;
        let group = child.id() as i32;
        self.making.lock().unwrap().push(group);
        if let Some(said) = child.stderr.take() {
            self.follow(token, said);
        }
        let ended = child.wait();
        self.making.lock().unwrap().retain(|g| *g != group);
        ended
    }

    /// Waits until a workspace has an index.
    fn wait_indexed(&self, ridx: &Server, root: &Path, limit: Duration) -> Result<(), String> {
        let end = Instant::now() + limit;
        let mut pause = 50;
        let mut idle: Option<Instant> = None;
        loop {
            let s = ridx.request("ridx/status", json!({}), LIMIT).map_err(|e| e["message"].as_str().unwrap_or("").to_owned())?;
            if let Some(r) = s["roots"].as_array().into_iter().flatten().find(|r| r["root"].as_str().is_some_and(|p| text::same_path(Path::new(p), root)))
            {
                let busy = r["building"] == json!(true) || r["pendingChanges"] == json!(true);
                if r["indexed"] == json!(true) && !busy {
                    return Ok(());
                }
                if let Some(e) = r["error"].as_str()
                    && r["building"] != json!(true)
                {
                    // A target that was missing may be there now, and no file tells of it.
                    let missing = e.contains("can't find crate for `core`") || e.contains("can't find crate for `std`");
                    let mut retried = self.retried.lock().unwrap();
                    if missing && retried.is_none_or(|at| at.elapsed() > IDLE / 6) {
                        *retried = Some(Instant::now());
                        let change = json!([{"uri": text::uri(&root.join("Cargo.toml")), "type": 2}]);
                        ridx.notify("workspace/didChangeWatchedFiles", json!({"changes": change}));
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                    if missing {
                        return Err(format!(
                            "{} could not be indexed: the target that .cargo/config.toml names is not there for Rust {TOOLCHAIN}, which the index is made with; `rustup target add TARGET --toolchain {TOOLCHAIN}` adds it",
                            root.display()
                        ));
                    }
                    let old = if r["indexed"] == json!(true) { "; answers come from an older index" } else { "" };
                    return Err(format!("{} could not be indexed{old}: {e}", root.display()));
                }
            }
            let works = |r: &Value| r["building"] == json!(true) || r["pendingChanges"] == json!(true);
            if s["roots"].as_array().into_iter().flatten().any(works) {
                idle = None;
            } else if idle.get_or_insert_with(Instant::now).elapsed() > IDLE {
                return Err(format!(
                    "{} has no index, and none is being made; delete {} and run `semadex stop`, then ask again",
                    root.display(),
                    root.join("target/ridx").display()
                ));
            }
            if Instant::now() > end {
                return Err(format!("{} is still being indexed; ask again in a moment", root.display()));
            }
            std::thread::sleep(Duration::from_millis(pause));
            pause = (pause * 2).min(500);
        }
    }

    fn notified(self: &Arc<Self>, method: &str, p: &Value) {
        let Ok(ridx) = self.ridx() else { return };
        let mut p = p.clone();
        if method == "workspace/didChangeWatchedFiles"
            && let Some(a) = away::get()
            && a.refresh()
            && let Some(l) = p["changes"].as_array_mut()
        {
            l.push(json!({"uri": text::uri(&self.root().join("Cargo.toml")), "type": 2}));
        }
        let p = &p;
        let path = p["textDocument"]["uri"].as_str().and_then(text::path_of);
        // ridx reads these from the disk.
        let only_ours = path.as_deref().is_some_and(manifest::is_manifest);
        match method {
            "initialized" => return self.load(),
            "textDocument/didOpen" => {
                if let (Some(f), Some(t)) = (path, p["textDocument"]["text"].as_str()) {
                    self.docs.lock().unwrap().insert(f, t.to_owned());
                }
            }
            "textDocument/didChange" => {
                if let (Some(f), Some(t)) = (path, p["contentChanges"][0]["text"].as_str()) {
                    self.docs.lock().unwrap().insert(f, t.to_owned());
                }
            }
            "textDocument/didClose" => {
                if let Some(f) = path {
                    self.docs.lock().unwrap().remove(&f);
                }
            }
            "workspace/didChangeWatchedFiles" => self.files_changed(p),
            _ => {}
        }
        if !only_ours {
            ridx.notify(method, p.clone());
            self.builds.notify(method, p);
        }
    }

    /// The Cargo workspace of a file in the project. One that is not the main one is loaded when
    /// it is first asked about.
    fn workspace(&self, file: &Path) -> Option<Arc<Workspace>> {
        if !file.starts_with(self.root()) {
            return None;
        }
        let dir = file.parent()?.to_owned();
        let known = self.owners.lock().unwrap().get(&dir).cloned();
        let owner = known.unwrap_or_else(|| {
            let o = cargo::workspace_of(file);
            self.owners.lock().unwrap().insert(dir, o.clone());
            o
        })?;
        let mut all = self.workspaces.lock().unwrap();
        Some(all.entry(owner.clone()).or_insert_with(|| Arc::new(Workspace::new(owner))).clone())
    }

    /// Waits for the index a question needs.
    fn prepare(&self, ridx: &Server, method: &str, p: &Value) -> Result<(), Value> {
        let uri = p["textDocument"]["uri"].as_str().or(p["item"]["uri"].as_str());
        let file = uri.and_then(text::path_of);
        let ws = file.as_deref().and_then(|f| self.workspace(f)).map(|w| w.root.clone());
        let main = self.root();
        if let Some(w) = ws.as_deref().filter(|w| *w != main)
            && self.needs_loading(ridx, w)?
        {
            return self.load_patiently(ridx, w).map_err(failure);
        }
        if EXHAUSTIVE.contains(&method) {
            let w = ws.as_deref().unwrap_or(main);
            if w.join("Cargo.toml").is_file()
                && let Err(m) = self.wait_indexed(ridx, w, LIMIT)
            {
                // With an older index there is still an answer, and `check` says what is wrong.
                if !m.contains("older index") {
                    return Err(failure(m));
                }
            }
        }
        Ok(())
    }

    fn asked(self: &Arc<Self>, method: &str, p: Value) -> Answer {
        if let Some(a) = self.ask_early(method, &p) {
            return a;
        }
        match method {
            "initialize" => return self.initialize(p),
            "shutdown" => return Ok(Value::Null),
            "textDocument/diagnostic" => return self.diagnostics(&p),
            "workspace/diagnostic" => return self.all_diagnostics(),
            "textDocument/codeAction" => return self.actions(&p),
            "codeAction/resolve" => return self.resolve(p),
            "workspace/willRenameFiles" => return self.files_move(&p),
            "semadex/expandMacro" => return self.expand(&p),
            "semadex/newErrors" => return self.new_errors(&p),
            "semadex/task" if p["task"] == "coverage" => return coverage::run(self, &p),
            "semadex/task" if matches!(p["task"].as_str(), Some("unused" | "affected-tests" | "dependencies")) => {
                return graph::run(self, &p);
            }
            "semadex/task" if p["task"] == "api-diff" => return api_diff::run(self, &p),
            "semadex/task" if p["task"] == "audit" => return audit::run(self, &p),
            "semadex/task" if p["task"] == "profile" => return profile::run(self, &p),
            "semadex/task" => return shape::run(self, &p),
            _ => {}
        }
        if let Some(a) = manifest::ask::asked(self, method, &p) {
            return a;
        }
        // ridx knows this of programs, not of build scripts.
        if matches!(method, "textDocument/rename" | "textDocument/prepareRename")
            && let Ok(f) = Self::file_of(&p)
            && f.file_name().is_some_and(|n| n == "build.rs")
            && let Ok(content) = self.content(&f)
            && text::word_at(&content, name_start(&content, &p["position"])) == "main"
        {
            return Err(failure("Cannot rename `main`: Cargo starts the build script there"));
        }
        let ridx = self.ridx()?;
        self.prepare(ridx, method, &p)?;
        let mut p = p;
        if matches!(method, "textDocument/references" | "textDocument/implementation")
            && Self::file_of(&p).is_ok_and(|f| !f.starts_with(self.root()))
        {
            // ridx knows what the project uses of a library, and answers from there.
            match self.first_use(ridx, &p) {
                Some(used) => p = used,
                None if method == "textDocument/references" => return Ok(json!([])),
                None => {}
            }
        }
        let name = p["query"].as_str().unwrap_or("").to_lowercase();
        if method == "workspace/symbol"
            && let Some(q) = p["query"].as_str().filter(|q| !q.is_empty() && !q.contains("::"))
        {
            // Functions too, and not only when no type matches. Of libraries only what is called exactly so.
            p["query"] = json!(format!("{q}#*"));
        }
        if method == "workspace/symbol" && !name.is_empty() {
            self.load_declaring(ridx, |n| n.to_lowercase() == name);
        }
        let mut a = self.ask_builds(ridx, method, &p)?;
        if method == "textDocument/definition" {
            self.without_methods(ridx, &p, &mut a);
        }
        if method == "workspace/symbol" && !name.is_empty() && a.as_array().is_none_or(Vec::is_empty) {
            self.load_declaring(ridx, |n| n.to_lowercase().contains(&name));
            a = self.ask_builds(ridx, method, &p)?;
        }
        self.complete(ridx, method, &p, &mut a)?;
        if method == "textDocument/references" && a.as_array().is_none_or(Vec::is_empty) {
            a = self.asked_at_use(ridx, &p)?;
        }
        if method == "textDocument/references"
            && p["context"]["includeDeclaration"] != json!(true)
            && a.as_array().is_some_and(|l| !l.is_empty())
        {
            // What a derive makes of an item stands where the item does.
            let ask = json!({"textDocument": p["textDocument"], "position": p["position"]});
            let d = ridx.request("textDocument/definition", ask, LIMIT).unwrap_or_default();
            let place = |l: &Value| (nested::uri_of(l).clone(), nested::start_of(l).clone());
            let own: Vec<_> = if d.is_array() { d.as_array().into_iter().flatten().map(place).collect() } else { vec![place(&d)] };
            a.as_array_mut().expect("seen").retain(|l| !own.contains(&place(l)));
        }
        let item = &p["item"];
        if method == "callHierarchy/incomingCalls"
            && a.as_array().is_none_or(Vec::is_empty)
            && item["uri"].as_str().and_then(text::path_of).is_some_and(|f| !f.starts_with(self.root()))
        {
            // Of a function of a library ridx knows only the usages.
            let ask = json!({"textDocument": {"uri": item["uri"]}, "position": item["selectionRange"]["start"],
                "context": {"includeDeclaration": false}});
            a = self.holders(ridx, self.root(), &self.asked("textDocument/references", ask)?, true);
        }
        self.add_through_trait(ridx, method, &p, &mut a);
        self.note_uncompiled(method, &p, &a);
        if matches!(method, "textDocument/definition" | "textDocument/hover")
            && (a.is_null() || a.as_array().is_some_and(Vec::is_empty))
            && let Ok(f) = Self::file_of(&p)
        {
            if self.is_stray(&f) {
                return Err(failure(
                    "nothing is known of this file, because Cargo does not compile it: it is no target, and no `mod` includes it",
                ));
            }
            if self.is_switched_off(&f, &p) || self.is_only_text(ridx, &f, &p) {
                return Err(failure(format!("nothing is known of this place, because `cfg` switches it off.{}", builds::COVER)));
            }
        }
        if let (true, Some(l)) = (matches!(method, "textDocument/implementation" | "typeHierarchy/subtypes"), a.as_array_mut()) {
            let own = |l: &Value| nested::uri_of(l).as_str().and_then(text::path_of).is_some_and(|f| f.starts_with(self.root()));
            l.sort_by_key(|l| !own(l));
        }
        if method.starts_with("typeHierarchy/") {
            self.mend_hierarchy(&mut a);
        }
        if method == "textDocument/hover" {
            self.tidy_hover(&p, &mut a);
        }
        if method == "textDocument/completion" {
            // `p.arc` for `Arc::new(p)` is for people who type; among the members it only misleads.
            let list = if a.is_array() { a.as_array_mut() } else { a["items"].as_array_mut() };
            list.into_iter().for_each(|l| l.retain(|i| i["kind"] != json!(15)));
        }
        if method == "textDocument/documentSymbol" {
            mark_impls(&mut a);
        }
        if method == "workspace/symbol" {
            // The whole path, so that `a::Type` and `b::Type` can be told apart.
            let Value::Array(all) = &mut a else {
                return Ok(a);
            };
            all.iter_mut().for_each(mend_path);
            // What a macro makes stands nowhere, and would hide a library's item of that name.
            all.retain(|s| {
                let own = s["location"]["uri"].as_str().and_then(text::path_of).filter(|f| f.starts_with(self.root()));
                let (Some(t), Some(n)) = (own.and_then(|f| self.content(&f).ok()), s["name"].as_str()) else { return true };
                let there = text::word_at(&t, text::offset(&t, &s["location"]["range"]["start"]));
                there.is_empty() || there == n || !matches!(s["kind"].as_u64(), Some(6 | 12 | 26))
            });
            // A trait and the macro that derives it have one name, and the trait is meant.
            let key = |s: &Value| (s["name"].clone(), s["containerPath"].clone());
            let traits: Vec<_> = all.iter().filter(|s| s["kind"] == json!(11)).map(key).collect();
            all.retain(|s| s["kind"] != json!(13) || !traits.contains(&key(s)));
            // `Mutex` also gives `MaxChunkLengthExceeded`, whose letters come in that order.
            let holds = |s: &Value| s["name"].as_str().is_some_and(|n| n.to_lowercase().contains(&name));
            if all.iter().any(holds) {
                all.retain(holds);
            }
            // A `use` that passes an item on is no declaration when the item itself is there.
            let mut lines = HashMap::new();
            let mut import = |s: &Value| s["containerPath"].as_str().is_some_and(|c| c.contains("{use#")) || is_use(s, &mut lines);
            let declared: Vec<Value> = all.iter().filter(|s| !import(s)).map(|s| s["name"].clone()).collect();
            let (mut uses, rest): (Vec<Value>, Vec<Value>) = all.drain(..).partition(|s| declared.contains(&s["name"]) && import(s));
            *all = rest;
            // They make a name known in one more module. What a crate passes on at its root counts most.
            uses.sort_by_key(|u| u["containerPath"].as_str().unwrap_or("").matches("::").count());
            for u in uses.iter().filter(|u| u["name"].as_str().is_some_and(|n| n.to_lowercase() == name)).take(MOST_IMPORTS) {
                let place = &u["location"];
                let ask = json!({"textDocument": {"uri": place["uri"]}, "position": place["range"]["start"]});
                let to = ridx.request("textDocument/definition", ask, LIMIT).unwrap_or_default();
                let module = u["containerPath"].as_str().unwrap_or("").split("::{use#").next().unwrap_or("").to_owned();
                let first = |v: &Value| {
                    if v.is_array() { v[0].clone() } else { v.clone() }
                };
                let (to, line) = (first(&to)["uri"].clone(), first(&to)["range"]["start"]["line"].clone());
                if let Some(s) = all.iter_mut().find(|s| s["location"]["uri"] == to && s["location"]["range"]["start"]["line"] == line) {
                    match s["data"]["alsoIn"].as_array_mut() {
                        Some(l) if !l.contains(&json!(module)) => l.push(json!(module)),
                        Some(_) => {}
                        None => s["data"] = json!({"alsoIn": [module]}),
                    }
                }
            }
            for s in all {
                let known: Vec<String> =
                    s["data"]["alsoIn"].as_array().into_iter().flatten().filter_map(|m| Some(m.as_str()?.to_owned())).collect();
                if let (Some(n), Some(path)) = (s["name"].as_str(), s["containerPath"].as_str())
                    && n.to_lowercase() == name
                    && s["location"]["uri"].as_str().and_then(text::path_of).is_some_and(|f| !f.starts_with(self.root()))
                {
                    let mut more = self.facades.others(self.root(), n, path, &known);
                    // A function of a type is known wherever the type is.
                    if let Some((outer, of)) = path.rsplit_once("::").filter(|(_, of)| of.starts_with(char::is_uppercase)) {
                        more.extend(self.facades.others(self.root(), of, outer, &[]).into_iter().map(|m| format!("{m}::{of}")));
                    }
                    if !more.is_empty() {
                        s["data"]["alsoIn"] = json!(known.into_iter().chain(more).collect::<Vec<_>>());
                    }
                }
                if s["containerPath"].as_str().is_some_and(|c| !c.is_empty()) {
                    s["containerName"] = json!(s["containerPath"].as_str().unwrap_or("").split("::{use#").next());
                }
            }
        }
        Ok(a)
    }

    pub fn tidy_hover(&self, p: &Value, a: &mut Value) {
        let Some(Value::String(t)) = a.pointer_mut("/contents/value") else { return };
        // How many usages there are is `refs`' business.
        *t = t.lines().filter(|l| !l.starts_with("**Blast Radius:**")).collect::<Vec<_>>().join("\n");
        for (from, to) in ["core", "alloc", "std", "test", "proc_macro"].map(|c| (format!("{c}::rust::library::{c}::src"), c)) {
            *t = t.replace(&from, to);
        }
        let Some(content) = Self::file_of(p).ok().and_then(|f| self.content(&f).ok()) else { return };
        let name = text::word_at(&content, text::offset(&content, &p["position"]));
        // Of what a macro call declares, ridx shows the rest of the call.
        if !name.is_empty()
            && t.contains(&format!("::{name}` · crate"))
            && let Some(start) = t.find(&format!("```rust\n{name}")).map(|n| n + 8)
            && let Some(end) = t[start..].find("\n```").map(|n| start + n)
            && !t[start + name.len()..].starts_with(text::is_name_char)
        {
            t.replace_range(start..end, &format!("{name}  // declared by this macro call"));
        }
    }

    /// A place of the project that uses what is declared at a place of a library, as the same question.
    fn first_use(self: &Arc<Self>, ridx: &Server, p: &Value) -> Option<Value> {
        let file = Self::file_of(p).ok()?;
        let content = self.content(&file).ok()?;
        let name = text::word_at(&content, text::offset(&content, &p["position"]));
        let mut left = MOST_USES;
        for f in text::files_below(self.root()).filter(|f| !name.is_empty() && f.extension().is_some_and(|e| e == "rs")) {
            let Ok(t) = self.content(&f) else { continue };
            for at in builds::names(&t, name) {
                let mut ask = p.clone();
                ask["textDocument"] = json!({"uri": text::uri(&f)});
                ask["position"] = text::position(&t, at);
                let place = json!({"textDocument": ask["textDocument"], "position": ask["position"]});
                let d = self.ask_builds(ridx, "textDocument/definition", &place).unwrap_or_default();
                let d = if d.is_array() { &d[0] } else { &d };
                let same = d["range"]["start"]["line"] == p["position"]["line"];
                if same && d["uri"].as_str().and_then(text::path_of).is_some_and(|to| to == file) {
                    return Some(ask);
                }
                left -= 1;
                if left == 0 {
                    return None;
                }
            }
        }
        None
    }

    /// Whether nothing makes a file part of a crate. The cases of a crate such as `trybuild` are built by its own means.
    fn is_stray(&self, file: &Path) -> bool {
        let Some(w) = self.workspace(file).filter(|_| file.starts_with(self.root())) else { return false };
        let stem = |p: &Path| p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let module = if stem(file) == "mod" { file.parent().map(stem).unwrap_or_default() } else { stem(file) };
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        let includes = |t: &str| {
            t.contains(&*name)
                || t.contains(&module)
                    && builds::names(t, &module).iter().any(|at| t[..*at].trim_end_matches("r#").trim_end().ends_with("mod"))
        };
        file.extension().is_some_and(|e| e == "rs")
            && !self.is_opened(file)
            && !text::files_below(self.root())
                .filter(|f| f != file && f.extension().is_some_and(|e| e == "rs"))
                .any(|f| self.content(&f).is_ok_and(|t| includes(&t)))
            && !cargo::targets(&w.root).iter().any(|t| t.root == file)
    }

    /// ridx takes the method `usize` for the type in `start: usize`, and for a field of its name in code it has not
    /// compiled yet. But a method is only reached behind `.` or a path.
    fn without_methods(self: &Arc<Self>, ridx: &Server, p: &Value, a: &mut Value) {
        let Ok(file) = Self::file_of(p) else { return };
        let Ok(content) = self.content(&file) else { return };
        let at = name_start(&content, &p["position"]);
        let name = text::word_at(&content, at).to_owned();
        let before = content[..at].trim_end_matches("r#").trim_end();
        if name.is_empty()
            || before.ends_with("::")
            || before.ends_with('.') && !before.ends_with("..")
            || before.ends_with("fn")
            || a.as_array().is_some_and(Vec::is_empty)
        {
            return;
        }
        let is_method = |l: &Value| {
            let Some(there) = nested::uri_of(l).as_str().and_then(text::path_of) else { return false };
            self.content(&there).is_ok_and(|t| signature::is_method(&t, text::offset(&t, nested::start_of(l))))
        };
        let gone = match a {
            Value::Array(l) => {
                let all = l.len();
                l.retain(|l| !is_method(l));
                l.len() < all && l.is_empty()
            }
            Value::Object(_) if is_method(a) => true,
            _ => false,
        };
        if !gone || !builds::names(&content, &name).contains(&at) {
            return;
        }
        let place = |file: &Path, t: &str, at: usize| {
            let (from, to) = (text::position(t, at), text::position(t, at + name.len()));
            json!([{"uri": text::uri(file), "range": {"start": from, "end": to}}])
        };
        *a = json!([]);
        if let Some(of) = signature::struct_with_field(&content, at) {
            let ask = json!({"textDocument": p["textDocument"], "position": text::position(&content, of)});
            let d = self.ask_builds(ridx, "textDocument/definition", &ask).unwrap_or_default();
            let d = if d.is_array() { d[0].clone() } else { d };
            if let Some(there) = nested::uri_of(&d).as_str().and_then(text::path_of)
                && let Ok(t) = self.content(&there)
                && let Some(field) = signature::field_of(&t, text::offset(&t, nested::start_of(&d)), &name)
            {
                *a = place(&there, &t, field);
            }
        } else if let Some(docs) = analyzer::library().map(|l| l.join("core/src/primitive_docs.rs"))
            && let Ok(t) = std::fs::read_to_string(&docs)
            && let Some(i) = t.find(&format!("rustc_doc_primitive = \"{name}\""))
        {
            *a = place(&docs, &t, i + "rustc_doc_primitive = \"".len());
        }
    }

    /// The usages of what a place uses, where ridx knows none of that place: in code that `cfg` leaves out, or inside
    /// some macros. Only at a declaration does "none" mean that nothing uses it.
    fn asked_at_use(self: &Arc<Self>, ridx: &Server, p: &Value) -> Answer {
        let file = Self::file_of(p)?;
        let content = self.content(&file)?;
        let at = text::offset(&content, &p["position"]);
        let name = text::word_at(&content, at);
        let start = name_start(&content, &p["position"]);
        if name.is_empty() || nested::DECLARES.contains(&content[..start].split_whitespace().last().unwrap_or("")) {
            return Ok(json!([]));
        }
        let ask = json!({"textDocument": p["textDocument"], "position": p["position"]});
        let d = self.ask_builds(ridx, "textDocument/definition", &ask)?;
        let d = if d.is_array() { d[0].clone() } else { d };
        let uri = d["uri"].as_str().or(d["targetUri"].as_str()).unwrap_or("").to_owned();
        let to = [&d["targetSelectionRange"], &d["range"]].into_iter().find(|r| r.is_object()).cloned().unwrap_or_default();
        let Some(other) = text::path_of(&uri) else {
            if self.is_switched_off(&file, p) || self.is_only_text(ridx, &file, p) {
                return Err(failure(format!("what `{name}` is here isn't known, because `cfg` switches it off.{}", builds::COVER)));
            }
            return Err(failure(format!("what `{name}` is here isn't known, so its usages aren't either")));
        };
        if other == file && to["start"]["line"] == p["position"]["line"] {
            return Ok(json!([]));
        }
        let there = self.content(&other)?;
        if other.ends_with("core/src/primitive_docs.rs") || text::word_at(&there, text::offset(&there, &to["start"])) != name {
            return Err(failure(format!("the usages of `{name}` are not indexed: it is a part of the language")));
        }
        let mut more = p.clone();
        more["textDocument"] = json!({"uri": uri});
        more["position"] = to["start"].clone();
        self.prepare(ridx, "textDocument/references", &more)?;
        let mut a = self.ask_builds(ridx, "textDocument/references", &more)?;
        self.complete(ridx, "textDocument/references", &more, &mut a)?;
        let here = json!({"start": text::position(&content, start), "end": text::position(&content, start + name.len())});
        let mut all = a.as_array().cloned().unwrap_or_default();
        if !all.iter().any(|l| l["uri"] == p["textDocument"]["uri"] && l["range"]["start"] == here["start"]) {
            all.push(json!({"uri": p["textDocument"]["uri"], "range": here}));
        }
        Ok(json!(all))
    }

    /// ridx gives the standard library's traits a path inside the project, and lists a trait a
    /// second time under its full name when a derive of a library mentions it.
    fn mend_hierarchy(&self, a: &mut Value) {
        let Value::Array(all) = a else { return };
        let names: Vec<String> = all.iter().filter_map(|i| i["name"].as_str()).map(str::to_owned).collect();
        all.retain(|i| i["name"].as_str().and_then(|n| n.rsplit_once("::")).is_none_or(|(_, last)| !names.iter().any(|n| n == last)));
        let inside = text::uri(&self.root().join("library"));
        for i in all {
            if let Some(rest) = i["uri"].as_str().and_then(|u| u.strip_prefix(&inside)).map(str::to_owned)
                && !i["uri"].as_str().and_then(text::path_of).is_some_and(|p| p.exists())
                && let Some(library) = analyzer::library()
            {
                i["uri"] = json!(format!("{}{rest}", text::uri(library)));
            }
        }
    }

    /// Takes the warning about the index back when it no longer holds.
    fn look_at_index(&self) {
        let mut told = self.unindexed.lock().unwrap();
        let Some(m) = &*told else { return };
        let Ok(ridx) = self.ridx() else { return };
        if self.wait_indexed(ridx, self.root(), Duration::from_secs(5)).is_ok() {
            self.say(&json!({"jsonrpc": "2.0", "method": "semadex/noticeOver", "params": {"message": m}}));
            *told = None;
        }
    }

    fn report(&self, w: &Workspace) -> Result<Arc<Report>, Value> {
        self.look_at_index();
        let r = w.check(self.generation())?;
        r.gaps.iter().for_each(|g| self.left_out(g));
        Ok(r)
    }

    fn file_of(p: &Value) -> Result<PathBuf, Value> {
        p["textDocument"]["uri"].as_str().and_then(text::path_of).ok_or_else(|| failure("this is not a file"))
    }

    fn diagnostics(&self, p: &Value) -> Answer {
        let file = Self::file_of(p)?;
        // Libraries compiled when they were published.
        let items = match self.workspace(&file) {
            None if file.starts_with(self.root()) => {
                vec![uncovered(&away::missing(self.root()), 2)]
            }
            None => Vec::new(),
            Some(w) => {
                let r = self.report(&w)?;
                match manifest::is_manifest(&file) {
                    true => self.in_manifest(&w, &r, &file),
                    false => items(self.root(), &r, &file, 2),
                }
            }
        };
        Ok(json!({"kind": "full", "items": items}))
    }

    fn in_manifest(&self, w: &Workspace, r: &Report, file: &Path) -> Vec<Value> {
        let mut all: Vec<&Problem> = r.problems.get(file).into_iter().flatten().collect();
        let own = w.manifests(self.generation());
        // Cargo knows best where both have something to say.
        let line = |p: &Problem| p.lsp["range"]["start"]["line"].clone();
        let told: Vec<Value> = all.iter().map(|p| line(p)).collect();
        // Of a manifest that can't be read not much is known.
        all.extend(own.get(file).into_iter().flatten().filter(|p| r.stopped.is_none() && !told.contains(&line(p))));
        all.iter().map(|p| p.lsp.clone()).collect()
    }

    /// What the last change broke. `null` when it is not known how things were before it.
    fn new_errors(&self, p: &Value) -> Answer {
        let Some(w) = self.workspace(&Self::file_of(p)?) else {
            return Ok(Value::Null);
        };
        // The change that was just compiled, if nothing else happened since.
        if let Some((texts, report)) = self.tried.lock().unwrap().take()
            && w.known(self.generation().wrapping_sub(1)).is_some()
            && texts.iter().all(|(f, t)| std::fs::read_to_string(f).is_ok_and(|now| now == *t))
        {
            w.learn(self.generation(), report);
            return Ok(json!({"items": []}));
        }
        let Some(new) = w.new_errors(self.generation())? else {
            return Ok(Value::Null);
        };
        let items: Vec<Value> = new.iter().map(|(f, found)| json!({"uri": text::uri(f), "items": found})).collect();
        Ok(json!({"items": items}))
    }

    /// Forgets what is known about files that changed.
    fn files_changed(&self, p: &Value) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let changed = p["changes"].as_array().into_iter().flatten().filter_map(|c| text::path_of(c["uri"].as_str()?));
        let changed: Vec<PathBuf> = changed.collect();
        if changed.iter().any(|f| f.file_name().is_some_and(|n| n == "Cargo.toml")) {
            self.owners.lock().unwrap().clear();
            self.builds.forget();
        }
        self.note_changes(&changed);
        if let Ok(a) = self.analyzer.lock() {
            a.files_changed(p);
        }
    }

    /// Errors that files written by the engine itself brought.
    fn after_writing(&self, w: &Workspace, files: &[&PathBuf]) -> Result<Option<Vec<String>>, Value> {
        let changes: Vec<Value> = files.iter().map(|f| json!({"uri": text::uri(f), "type": 2})).collect();
        let changes = json!({"changes": changes});
        self.files_changed(&changes);
        self.builds.notify("workspace/didChangeWatchedFiles", &changes);
        self.ridx()?.notify("workspace/didChangeWatchedFiles", changes);
        let Some(new) = w.new_errors(self.generation())? else { return Ok(None) };
        let line = |f: &Path, d: &Value| {
            let at = &d["range"]["start"];
            let f = f.strip_prefix(self.root()).unwrap_or(f).display();
            format!(
                "{f}:{}:{}: {}",
                at["line"].as_u64().unwrap_or(0) + 1,
                at["character"].as_u64().unwrap_or(0) + 1,
                d["message"].as_str().unwrap_or("")
            )
        };
        Ok(Some(new.iter().flat_map(|(f, all)| all.iter().map(move |d| line(f, d))).collect()))
    }

    fn all_diagnostics(&self) -> Answer {
        let mut out = Vec::new();
        let main = self.root().to_owned();
        if main.join("Cargo.toml").is_file()
            && let Some(w) = self.workspace(&main.join("Cargo.toml"))
        {
            let r = self.report(&w)?;
            let files = text::files_below(&main);
            for f in files.filter(|f| f.extension().is_some_and(|e| e == "rs") || manifest::is_manifest(f)) {
                // Files of other workspaces are left out, so the core asks for them one by one.
                if self.workspace(&f).is_some_and(|o| o.root == w.root) {
                    if manifest::is_manifest(&f) {
                        out.push(json!({"uri": text::uri(&f), "version": null, "kind": "full", "items": self.in_manifest(&w, &r, &f)}));
                        continue;
                    }
                    // Without Cargo there is no manifest in the project that could tell why nothing was checked.
                    let hidden = r.stopped.is_some() && away::get().is_some();
                    let floor = if hidden || r.is_blocked_root(&f) { 2 } else { 3 };
                    out.push(json!({"uri": text::uri(&f), "version": null, "kind": "full", "items": items(&main, &r, &f, floor)}));
                }
            }
        }
        Ok(json!({"items": out}))
    }

    /// Text of a file as the core sees it.
    fn content(&self, f: &Path) -> Result<String, Value> {
        if let Some(t) = self.docs.lock().unwrap().get(f) {
            return Ok(t.clone());
        }
        std::fs::read_to_string(f).map_err(|e| failure(format!("{}: {e}", f.display())))
    }

    fn actions(self: &Arc<Self>, p: &Value) -> Answer {
        let ridx = self.ridx()?;
        let only: Vec<&str> = p["context"]["only"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let file = Self::file_of(p)?;
        let Some(w) = self.workspace(&file) else {
            return Ok(json!([]));
        };
        if only.iter().any(|o| o.starts_with("source")) {
            return Ok(json!(unused_imports(&*self.report(&w)?, &file)));
        }
        // Only what is already known: the core asks for the problems first when it wants fixes.
        let mut out = match w.known(self.generation()) {
            Some(r) => compiler_fixes(r.problems.get(&file).map_or(&[], Vec::as_slice), &p["range"]),
            None => Vec::new(),
        };
        if manifest::is_manifest(&file) {
            out.extend(compiler_fixes(w.manifests(self.generation()).get(&file).map_or(&[], Vec::as_slice), &p["range"]));
            return Ok(json!(out));
        }
        let fixing = !out.is_empty();
        if fixing && !only.is_empty() {
            return Ok(json!(out));
        }
        if only.is_empty() {
            out.extend(self.safe_delete(ridx, p));
        }
        if only.is_empty() || only.iter().any(|o| SIGNATURE.starts_with(o)) {
            out.extend(change_signature(&self.content(&file)?, p));
        }
        if only.is_empty() || only.iter().any(|o| MOVE.starts_with(o)) {
            out.extend(move_item(&self.content(&file)?, &file, self.root(), p));
            out.extend(self.pull_up(&file, p));
        }
        if only.is_empty() || only.iter().any(|o| NEW_TEST.starts_with(o)) {
            out.extend(self.new_test(&file, p));
        }
        if only == [SIGNATURE] || only == [MOVE] || only == [NEW_TEST] {
            return Ok(json!(out));
        }
        // An error with a known fix is mended first; that needs no second analysis of the project.
        if !fixing {
            let content = self.content(&file)?;
            let mut a = self.analyzer.lock().unwrap_or_else(|e| e.into_inner());
            match a.actions(&w.root, || w.settings(), &file, &content, p) {
                Ok(mut more) => {
                    drop(a);
                    let is = |a: &Value, id: &str| a["data"]["id"].as_str() == Some(id);
                    if more.iter().any(|a| is(a, "inline_macro") || is(a, "inline_call")) {
                        // Library code reaches private and unstable parts of its library.
                        let ours = self.is_ours(ridx, p);
                        // Anywhere inside a macro call the call itself is offered.
                        let on_macro = content[text::name_end(&content, text::offset(&content, &p["range"]["start"]))..].starts_with('!');
                        more.retain(|a| !(is(a, "inline_call") && !ours || is(a, "inline_macro") && !(ours && on_macro)));
                    }
                    // rust-analyzer takes the first expression in what surrounds the range.
                    let selected = &content[text::offset(&content, &p["range"]["start"])..text::offset(&content, &p["range"]["end"])];
                    if !selected.trim().is_empty() && !is_expression(selected) {
                        more.retain(|a| !["extract_variable", "extract_constant", "extract_static"].iter().any(|i| is(a, i)));
                    }
                    out.extend(more);
                }
                Err(e) => {
                    drop(a);
                    // ridx has the most common refactorings too.
                    let more = ridx.request("textDocument/codeAction", p.clone(), LIMIT)?;
                    out.extend(more.as_array().into_iter().flatten().filter(|a| a["edit"].is_object() || a["data"].is_object()).cloned());
                    if out.is_empty() {
                        return Err(e);
                    }
                }
            }
        }
        self.refuse_changed_meaning(&file, p, &mut out);
        Ok(json!(out))
    }

    /// Takes back offers whose result compiles but does something else.
    fn refuse_changed_meaning(self: &Arc<Self>, file: &Path, p: &Value, out: &mut [Value]) {
        let Ok(content) = self.content(file) else { return };
        let at = |k: &str| text::offset(&content, &p["range"][k]);
        let drops = |t: &str| {
            let is = |f: PathBuf| {
                let text = std::fs::read_to_string(f).unwrap_or_default();
                text.lines().any(|l| l.contains("Drop for ") && l.split(|c: char| !text::is_name_char(c)).any(|w| w == t))
            };
            let rust = |f: &PathBuf| f.extension().is_some_and(|e| e == "rs");
            t.starts_with(char::is_uppercase) && text::files_below(self.root()).filter(rust).any(is)
        };
        let types = keeps::Types { kind: &|at| self.kind_at(file, &content, at), drops: &drops };
        for a in out.iter_mut() {
            let why = if a["title"].as_str().is_some_and(|t| t == "Inline variable" || t.starts_with("Inline `")) {
                keeps::inlined(&content, name_start(&content, &p["range"]["start"]), &types)
            } else if a["data"]["id"] == json!("extract_function") {
                keeps::extracted(&content, at("start")..at("end"), &types)
            } else if a["data"]["id"] == json!("extract_variable") {
                keeps::taken_out(&content, at("start")..at("end"))
            } else {
                None
            };
            if let Some(why) = why {
                a["disabled"] = json!({"reason": why});
            }
        }
    }

    /// Whether the name at a place is declared in this project.
    fn is_ours(&self, ridx: &Server, p: &Value) -> bool {
        self.is_ours_at(ridx, json!({"textDocument": p["textDocument"], "position": p["range"]["start"]}))
    }

    fn is_ours_at(&self, ridx: &Server, ask: Value) -> bool {
        let Ok(d) = ridx.request("textDocument/definition", ask, LIMIT) else {
            return false;
        };
        let at = if d.is_array() { d[0].clone() } else { d };
        let at = at["uri"].as_str().or(at["targetUri"].as_str()).and_then(text::path_of);
        at.is_some_and(|f| f.starts_with(self.root()))
    }

    /// Deleting the item whose name is at the place, or why that can't be done.
    fn safe_delete(&self, ridx: &Server, p: &Value) -> Option<Value> {
        let file = Self::file_of(p).ok()?;
        let content = self.content(&file).ok()?;
        let at = text::offset(&content, &p["range"]["start"]);
        let name = text::word_at(&content, at);
        let line_start = content[..at].rfind('\n').map_or(0, |i| i + 1);
        let declares = |t: &str| {
            let word = t.split_whitespace().last().unwrap_or("");
            nested::DECLARES.contains(&word)
        };
        let start = content[..at].rfind(|c: char| !text::is_name_char(c)).map_or(0, |i| i + 1).max(line_start);
        if name.is_empty() || !declares(content.get(line_start..start)?) {
            return None;
        }
        let ask = json!({"textDocument": p["textDocument"], "position": text::position(&content, start)});
        self.prepare(ridx, "ridx/safeDelete", &ask).ok()?;
        let mut r = ridx.request("ridx/safeDelete", ask.clone(), LIMIT).ok()?;
        match self.uses_elsewhere(ridx, &ask) {
            Ok(more) if more.is_empty() => {}
            Ok(more) => {
                let mut uses = r["remainingUses"].as_array().cloned().unwrap_or_default();
                uses.extend(more);
                r = json!({"reason": r["reason"].as_str().unwrap_or("used"), "remainingUses": uses});
            }
            Err(e) => r = json!({"reason": e["message"].as_str().unwrap_or("not every workspace could be searched")}),
        }
        let mut a = json!({"title": format!("Delete `{name}`, which nothing uses"), "kind": "refactor.delete"});
        if r["edit"].is_object() {
            a["edit"] = r["edit"].clone();
        } else {
            let uses: Vec<String> = r["remainingUses"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| {
                    let f = l["uri"].as_str().and_then(text::path_of)?;
                    Some(format!("{}:{}", f.strip_prefix(self.root()).unwrap_or(&f).display(), l["range"]["start"]["line"].as_u64()? + 1))
                })
                .collect();
            a["disabled"] = json!({"reason": refusal(r["reason"].as_str()?, name, &uses)});
        }
        Some(a)
    }

    /// The edits that give a function, all its other declarations and all its calls the parameters in `newName`.
    fn change_signature(self: &Arc<Self>, mut action: Value) -> Answer {
        let data = action["data"]["signature"].clone();
        let file = data["textDocument"]["uri"].as_str().and_then(text::path_of).ok_or_else(|| failure("the action names no file"))?;
        let content = self.content(&file)?;
        let gone = || failure("the code has changed since this was offered");
        let list = action["data"]["newName"].as_str().unwrap_or("");
        let plan = {
            let source = signature::Source::read(&content).map_err(failure)?;
            let d = source.declaration(text::offset(&content, &data["position"])).ok_or_else(gone)?;
            signature::Change::read(list).and_then(|c| d.plan(&content, &c)).map_err(failure)?
        };
        // A rename has to find the same places: the trait, every `impl`, every call.
        let ask = json!({"textDocument": data["textDocument"], "position": data["position"], "newName": "semadex_changes_this"});
        let renamed = self.asked("textDocument/rename", ask).map_err(|e| {
            failure(format!(
                "nothing was changed: {}",
                e["message"].as_str().unwrap_or("its calls can't be found").replace("Cannot rename", "cannot change")
            ))
        })?;
        let mut changes = serde_json::Map::new();
        for doc in nested::document_changes(&renamed) {
            let uri = doc["textDocument"]["uri"].as_str().unwrap_or("");
            let Some(f) = text::path_of(uri) else { continue };
            let content = self.content(&f)?;
            let places: Vec<usize> =
                doc["edits"].as_array().into_iter().flatten().map(|e| text::offset(&content, &e["range"]["start"])).collect();
            let short = f.strip_prefix(self.root()).unwrap_or(&f).display();
            let shown = |at: usize| format!("{short}:{}", content[..at].matches('\n').count() + 1);
            let edits = signature::edits(&content, &places, &plan, shown).map_err(|e| failure(format!("nothing was changed: {e}")))?;
            let edits: Vec<Value> = edits
                .into_iter()
                .map(|e| json!({"range": {"start": text::position(&content, e.at.start), "end": text::position(&content, e.at.end)}, "newText": e.text}))
                .collect();
            if !edits.is_empty() {
                changes.insert(uri.to_owned(), json!(edits));
            }
        }
        action["edit"] = json!({"changes": changes});
        Ok(action)
    }

    /// "Pull up" where a method is declared, for the traits of its type that are part of the project.
    fn pull_up(self: &Arc<Self>, file: &Path, p: &Value) -> Option<Value> {
        let content = self.content(file).ok()?;
        let start = name_start(&content, &p["range"]["start"]);
        let o = moving::up::offer(&content, start)?;
        let view = View { engine: self, targets: Default::default() };
        let is_ours = |at: usize| {
            moving::Project::definition(&view, file, at).is_some_and(|(f, _)| f.starts_with(self.root()) && self.workspace(&f).is_some())
        };
        let (title, name) = match o.of {
            Some((of, at)) => {
                is_ours(at).then_some(())?;
                (format!("Pull the body of `{}` up into `{of}`, for every implementor", o.name), None)
            }
            None => {
                let all: Vec<String> = o.traits.into_iter().filter(|t| is_ours(t.1)).map(|t| t.0).collect();
                let list = all.iter().map(|t| format!("`{t}`")).collect::<Vec<_>>().join(" or ");
                (format!("Pull `{}` up into the trait {list}", o.name), Some(all.first()?.clone()))
            }
        };
        let mut data = json!({"move": {"textDocument": p["textDocument"], "position": text::position(&content, start), "up": true}});
        if let Some(n) = name {
            data["newName"] = json!(n);
        }
        Some(json!({"title": title, "kind": PULL_UP, "data": data}))
    }

    /// The `Cargo.toml` that a file belongs to.
    fn manifest_near(&self, file: &Path) -> String {
        file.ancestors().skip(1).find_map(|d| std::fs::read_to_string(d.join("Cargo.toml")).ok()).unwrap_or_default()
    }

    /// "Write a test" where a function is declared.
    fn new_test(&self, file: &Path, p: &Value) -> Option<Value> {
        let content = self.content(file).ok()?;
        let start = name_start(&content, &p["range"]["start"]);
        let o = testing::offer(&content, start, &self.manifest_near(file))?;
        let title = format!("Write a test for `{}`, with a gap for what it should give", o.name);
        if let Some(reason) = o.reason {
            return Some(json!({"title": title, "kind": NEW_TEST, "disabled": {"reason": reason}}));
        }
        let data = json!({"test": {"textDocument": p["textDocument"], "position": text::position(&content, start), "name": o.test}, "newName": o.test});
        Some(json!({"title": title, "kind": NEW_TEST, "data": data}))
    }

    fn written_test(&self, mut action: Value, compares: bool) -> Answer {
        let data = action["data"]["test"].clone();
        let file = data["textDocument"]["uri"].as_str().and_then(text::path_of).ok_or_else(|| failure("the action names no file"))?;
        let content = self.content(&file)?;
        // Its own name gives way to another test of that name, one that was asked for doesn't.
        let asked = action["data"]["newName"].as_str().filter(|n| data["name"] != **n).unwrap_or("");
        let at = text::offset(&content, &data["position"]);
        let read = |f: &Path| self.content(f).ok();
        let a = testing::plan(&content, at, &file, &self.manifest_near(&file), asked, compares, read).map_err(failure)?;
        let of = a.file.unwrap_or(file);
        let there = text::position(&self.content(&of)?, a.at);
        let edits = json!([{"range": {"start": there, "end": there}, "newText": a.text}]);
        action["edit"] = json!({"documentChanges": [{"textDocument": {"uri": text::uri(&of), "version": null}, "edits": edits}]});
        Ok(action)
    }

    /// The edits that move an item to the module in `newName`.
    fn move_item(self: &Arc<Self>, mut action: Value) -> Answer {
        let data = action["data"]["move"].clone();
        let file = data["textDocument"]["uri"].as_str().and_then(text::path_of).ok_or_else(|| failure("the action names no file"))?;
        let at = text::offset(&self.content(&file)?, &data["position"]);
        let to = action["data"]["newName"].as_str().unwrap_or("");
        let view = View { engine: self, targets: Default::default() };
        let moved =
            if data["up"] == true { moving::up::plan(&view, &file, at, to) } else { moving::plan(&view, &file, at, self.root(), to) };
        let moved = moved.map_err(|e| failure(format!("nothing was moved: {e}")))?;
        let mut changes = Vec::new();
        let mut write =
            |f: &Path, edits: Vec<Value>| changes.push(json!({"textDocument": {"uri": text::uri(f), "version": null}, "edits": edits}));
        for (f, edits) in &moved.edits {
            let content = self.content(f)?;
            let range = |e: &moving::Edit| json!({"start": text::position(&content, e.at.0), "end": text::position(&content, e.at.1)});
            write(f, edits.iter().map(|e| json!({"range": range(e), "newText": e.text})).collect());
        }
        changes.extend(moved.created.iter().flat_map(created));
        action["edit"] = json!({"documentChanges": changes});
        Ok(action)
    }

    /// What changes in the code when files or folders get another name or place.
    fn files_move(self: &Arc<Self>, p: &Value) -> Answer {
        let mut changes = Vec::new();
        let mut along = Vec::new();
        for f in p["files"].as_array().into_iter().flatten() {
            let of = |k: &str| f[k].as_str().and_then(text::path_of).ok_or_else(|| failure("a file has no path"));
            let (old, new) = (of("oldUri")?, of("newUri")?);
            let near = if old.is_dir() { old.join("Cargo.toml") } else { old.clone() };
            let Some(w) = self.workspace(&near) else { continue };
            let ask = json!({"textDocument": {"uri": text::uri(&w.root.join("Cargo.toml"))}});
            self.prepare(self.ridx()?, "textDocument/rename", &ask)?;
            let files: Vec<PathBuf> = text::files_below(self.root()).collect();
            let view = View { engine: self, targets: Default::default() };
            let moved =
                moving::module::plan(&view, &old, &new, self.root(), &files).map_err(|e| failure(format!("nothing was moved: {e}")))?;
            for (f, edits) in &moved.edits {
                let content = self.content(f)?;
                let range = |e: &moving::Edit| json!({"start": text::position(&content, e.at.0), "end": text::position(&content, e.at.1)});
                let edits: Vec<Value> = edits.iter().map(|e| json!({"range": range(e), "newText": e.text})).collect();
                changes.push(json!({"textDocument": {"uri": text::uri(f), "version": null}, "edits": edits}));
            }
            changes.extend(moved.created.iter().flat_map(created));
            along.extend(moved.along.iter().map(|(a, b)| json!({"kind": "rename", "oldUri": text::uri(a), "newUri": text::uri(b)})));
        }
        changes.extend(along);
        Ok(json!({"documentChanges": changes}))
    }

    /// The change behind an action. It is compiled first, and refused if that finds new errors.
    fn resolve(self: &Arc<Self>, action: Value) -> Answer {
        let ours = action["data"]["signature"]["textDocument"]["uri"].as_str().or(action["data"]["move"]["textDocument"]["uri"].as_str());
        let near =
            ours.or(action["data"]["file"].as_str()).or(action["data"]["test"]["textDocument"]["uri"].as_str()).and_then(text::path_of);
        // What can't be compared is only looked at.
        let plainer = action["data"]["test"].is_object().then(|| self.written_test(action.clone(), false)).transpose()?;
        let extracted = action["data"]["id"] == json!("extract_function");
        let mut a = self.resolve_only(action)?;
        let Some(w) = near.and_then(|f| self.workspace(&f)) else { return Ok(a) };
        let content = |f: &Path| self.content(f).ok();
        let Some(mut texts) = trial::texts(&a["edit"], content) else { return Ok(a) };
        // Files of other workspaces are not compiled with this one.
        let of_w = |f: &PathBuf| self.workspace(f).is_none_or(|o| o.root == w.root);
        if texts.is_empty() || !texts.keys().all(of_w) {
            return Ok(a);
        }
        let before = self.report(&w)?;
        if let Some(b) = plainer
            && let trial::Outcome::Bad(_) = trial::compile(&w, &before, self.root(), texts.clone(), &|_, _, _| None)
        {
            a = b;
            texts = trial::texts(&a["edit"], content).unwrap_or_default();
        }
        let olds: HashMap<PathBuf, String> = texts.keys().filter_map(|f| Some((f.clone(), content(f)?))).collect();
        let mend = |f: &Path, now: &str, problems: &[&cargo::Problem]| {
            let old = olds.get(f).filter(|_| extracted)?;
            let kind = |at: usize| self.kind_at(f, old, at);
            mend::Extracted { old, kind: &kind }.mended(now, problems)
        };
        match trial::compile(&w, &before, self.root(), texts.clone(), &mend) {
            trial::Outcome::Good(more, report) => {
                if more != texts {
                    a["edit"] = trial::leading_to(&a["edit"], &more, content);
                }
                *self.tried.lock().unwrap() = Some((more, *report));
            }
            trial::Outcome::Bad(new) => {
                let shown = new.iter().take(5).cloned().collect::<Vec<_>>().join("\n");
                let more = if new.len() > 5 { format!("\n… and {} more", new.len() - 5) } else { String::new() };
                return Err(failure(format!("nothing was changed, because the result does not compile:\n{shown}{more}")));
            }
            trial::Outcome::Unknown(why) => self.left_out(&format!("this change was not compiled before it was shown: {why}")),
        }
        Ok(a)
    }

    /// The type of a variable.
    fn kind_at(self: &Arc<Self>, file: &Path, content: &str, at: usize) -> Option<String> {
        let p = json!({"textDocument": {"uri": text::uri(file)}, "position": text::position(content, at)});
        let h = self.asked("textDocument/hover", p).ok()?;
        mend::kind_in(h["contents"]["value"].as_str()?, text::word_at(content, at))
    }

    /// A call in `println!(..)` is not inlined with the others, and keeps the function where it is.
    fn tell_calls_left(self: &Arc<Self>, asked: &Value, a: &Value) -> Result<(), Value> {
        let ask =
            json!({"textDocument": asked["textDocument"], "position": asked["range"]["start"], "context": {"includeDeclaration": false}});
        let uses = self.asked("textDocument/references", ask)?;
        let mut changed: Vec<(PathBuf, u64, u64)> = Vec::new();
        for (uri, edit) in trial::edits(&a["edit"]) {
            let line = |k: &str| edit["range"][k]["line"].as_u64().unwrap_or(0);
            changed.extend(text::path_of(&uri).map(|f| (f, line("start"), line("end"))));
        }
        let left = uses.as_array().into_iter().flatten().filter_map(|l| {
            let (f, line) = (text::path_of(nested::uri_of(l).as_str()?)?, nested::start_of(l)["line"].as_u64()?);
            let is_changed = changed.iter().any(|(of, from, to)| *of == f && (*from..=*to).contains(&line));
            (!is_changed).then(|| format!("{}:{}", f.strip_prefix(self.root()).unwrap_or(&f).display(), line + 1))
        });
        let left: Vec<String> = left.collect();
        let places = left.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
        let how = "a call inside of a macro such as `println!` is not inlined with the others; \"Inline\" at the call itself does it";
        match (left.is_empty(), changed.is_empty()) {
            (true, _) => Ok(()),
            (_, true) => Err(failure(format!("nothing was changed: {how}: {places}"))),
            (_, false) => {
                self.left_out(&format!("some calls stay, and so does the function: {how}: {places}"));
                Ok(())
            }
        }
    }

    fn resolve_only(self: &Arc<Self>, action: Value) -> Answer {
        if action["data"]["signature"].is_object() {
            return self.change_signature(action);
        }
        if action["data"]["move"].is_object() {
            return self.move_item(action);
        }
        if action["data"]["test"].is_object() {
            return self.written_test(action, true);
        }
        if !action["data"]["analyzer"].is_object() {
            return self.ridx()?.request("codeAction/resolve", action, LIMIT);
        }
        let file = action["data"]["file"].as_str().and_then(text::path_of).ok_or_else(|| failure("the action names no file"))?;
        let w = self.workspace(&file).ok_or_else(|| failure("this file is in no Cargo project"))?;
        let content = self.content(&file)?;
        let mut action = action;
        if action["data"]["id"] == json!(analyzer::OVERRIDE) {
            let asked = &action["data"]["analyzer"]["data"]["codeActionParams"];
            let at = text::offset(&content, &asked["range"]["start"]);
            // The action is offered anywhere in the `impl`.
            let name = analyzer::trait_around(&content, at).unwrap_or(at);
            let ask = json!({"textDocument": asked["textDocument"], "position": text::position(&content, name)});
            action["data"]["library"] = json!(!self.is_ours_at(self.ridx()?, ask));
        }
        let a = self.analyzer.lock().unwrap_or_else(|e| e.into_inner()).resolve(&w.root, || w.settings(), &file, &content, &action)?;
        if action["data"]["id"] == json!("inline_into_callers") {
            self.tell_calls_left(&action["data"]["analyzer"]["data"]["codeActionParams"], &a)?;
        }
        Ok(a)
    }

    fn expand(&self, p: &Value) -> Answer {
        let ridx = self.ridx()?;
        self.prepare(ridx, "ridx/expandMacro", p)?;
        if let Ok(v) = ridx.request("ridx/expandMacro", p.clone(), LIMIT)
            && v.is_object()
        {
            return Ok(v);
        }
        let file = Self::file_of(p)?;
        let w = self.workspace(&file).ok_or_else(|| failure("this file is in no Cargo project"))?;
        let content = self.content(&file)?;
        let mut a = self.analyzer.lock().unwrap_or_else(|e| e.into_inner());
        a.ask(&w.root, || w.settings(), &file, &content, "rust-analyzer/expandMacro", p.clone())
    }
}

/// The project as moving code asks about it.
struct View<'a> {
    engine: &'a Arc<Engine>,
    targets: Mutex<HashMap<PathBuf, Vec<cargo::Target>>>,
}

impl View<'_> {
    fn ask(&self, method: &str, file: &Path, at: usize, more: Value) -> Answer {
        let content = self.engine.content(file)?;
        let mut p = json!({"textDocument": {"uri": text::uri(file)}, "position": text::position(&content, at)});
        if let (Some(p), Some(more)) = (p.as_object_mut(), more.as_object()) {
            p.extend(more.clone());
        }
        self.engine.asked(method, p)
    }

    fn place(&self, l: &Value) -> Option<(PathBuf, usize)> {
        let f = l["uri"].as_str().or(l["targetUri"].as_str()).and_then(text::path_of)?;
        let start = if l["range"].is_object() { &l["range"]["start"] } else { &l["targetSelectionRange"]["start"] };
        let at = text::offset(&self.engine.content(&f).ok()?, start);
        Some((f, at))
    }
}

impl moving::Project for View<'_> {
    fn text(&self, file: &Path) -> Result<String, String> {
        self.engine.content(file).map_err(|e| e["message"].as_str().unwrap_or("").to_owned())
    }

    fn definition(&self, file: &Path, at: usize) -> Option<(PathBuf, usize)> {
        let d = self.ask("textDocument/definition", file, at, json!({})).ok()?;
        self.place(if d.is_array() { &d[0] } else { &d })
    }

    fn references(&self, file: &Path, at: usize) -> Result<Vec<(PathBuf, usize)>, String> {
        let r = self.ask("textDocument/references", file, at, json!({"context": {"includeDeclaration": false}}));
        let r = r.map_err(|e| e["message"].as_str().unwrap_or("its usages can't be found").to_owned())?;
        Ok(r.as_array().into_iter().flatten().filter_map(|l| self.place(l)).collect())
    }

    fn targets(&self, file: &Path) -> Vec<(PathBuf, String)> {
        let Some(w) = self.engine.workspace(file) else { return Vec::new() };
        let mut known = self.targets.lock().unwrap();
        let all = known.entry(w.root.clone()).or_insert_with(|| cargo::targets(&w.root));
        let package = all.iter().map(|t| &t.package).filter(|p| file.starts_with(p)).max_by_key(|p| p.as_os_str().len()).cloned();
        all.iter().filter(|t| Some(&t.package) == package.as_ref()).map(|t| (t.root.clone(), t.name.clone())).collect()
    }

    fn shown(&self, file: &Path) -> String {
        file.strip_prefix(self.engine.root()).unwrap_or(file).display().to_string()
    }
}

const MOVE: &str = "refactor.move";
const NEW_TEST: &str = "refactor.rewrite.test";
const PULL_UP: &str = "refactor.move.up";

/// "Move to another module" where an item is declared.
fn move_item(content: &str, file: &Path, root: &Path, p: &Value) -> Option<Value> {
    let start = name_start(content, &p["range"]["start"]);
    let name = moving::movable(content, start)?;
    let to = file.with_file_name(format!("{}.rs", moving::snake(&name)));
    let to = to.strip_prefix(root).unwrap_or(&to).display().to_string();
    let data = json!({"move": {"textDocument": p["textDocument"], "position": text::position(content, start)}, "newName": to});
    Some(json!({"title": format!("Move `{name}` to another module, a file or a path like `crate::a::b`"), "kind": MOVE, "data": data}))
}

fn is_expression(code: &str) -> bool {
    !matches!(syn::parse_str::<syn::Expr>(code.trim().trim_end_matches(';')), Err(_) | Ok(syn::Expr::Let(_)))
}

/// What makes a file with this text.
fn created((f, content): &(PathBuf, String)) -> [Value; 2] {
    let start = json!({"line": 0, "character": 0});
    let edits = json!([{"range": {"start": start, "end": start}, "newText": content}]);
    [json!({"kind": "create", "uri": text::uri(f)}), json!({"textDocument": {"uri": text::uri(f), "version": null}, "edits": edits})]
}

/// Where the name at a place begins.
fn name_start(content: &str, at: &Value) -> usize {
    let at = text::offset(content, at);
    content[..at].rfind(|c: char| !text::is_name_char(c)).map_or(0, |i| i + content[i..].chars().next().map_or(1, char::len_utf8))
}

/// ridx takes the path of the standard library's files for modules, and nobody writes `core` or `alloc` where `std` has
/// the same.
fn mend_path(s: &mut Value) {
    let Some(path) = s["containerPath"].as_str().map(str::to_owned) else { return };
    let mut parts: Vec<&str> = path.split("::").collect();
    if parts.get(1..5).is_some_and(|p| p[0] == "rust" && p[1] == "library" && p[3] == "src") {
        parts.drain(1..5);
    }
    let own = |s: &Value| s["location"]["uri"].as_str().is_some_and(|u| u.contains("/library/"));
    if own(s) && matches!(parts[0], "core" | "alloc") {
        s["data"] = json!({"alsoIn": [std::iter::once("std").chain(parts[1..].iter().copied()).collect::<Vec<_>>().join("::")]});
    }
    s["containerPath"] = json!(parts.join("::"));
}

const SIGNATURE: &str = "refactor.rewrite.signature";

/// "Change signature" where a function is declared.
fn change_signature(content: &str, p: &Value) -> Option<Value> {
    let at = text::offset(content, &p["range"]["start"]);
    let start =
        content[..at].rfind(|c: char| !text::is_name_char(c)).map_or(0, |i| i + content[i..].chars().next().map_or(1, char::len_utf8));
    if content[..start].split_whitespace().next_back() != Some("fn") {
        return None;
    }
    let d = signature::Source::read(content).ok()?.declaration(start)?;
    let title = format!("Change the signature of `{}`, here and in all calls", text::word_at(content, start));
    if let Some(reason) = d.fixed {
        return Some(json!({"title": title, "kind": SIGNATURE, "disabled": {"reason": reason}}));
    }
    let data =
        json!({"signature": {"textDocument": p["textDocument"], "position": text::position(content, start)}, "newName": d.list(content)});
    Some(json!({"title": title, "kind": SIGNATURE, "data": data}))
}

/// Says of each `impl` block whose members it holds.
fn mark_impls(symbols: &mut Value) {
    for s in symbols.as_array_mut().into_iter().flatten() {
        if let Some(t) = s["name"].as_str().and_then(implementer) {
            s["extends"] = json!(t);
        }
        mark_impls(&mut s["children"]);
    }
}

/// `Cart` for `impl<T: Fn() -> u8> Item<T> for &mut shop::Cart<T>`.
fn implementer(title: &str) -> Option<String> {
    let rest = title.strip_prefix("impl").filter(|r| r.starts_with([' ', '<']))?;
    // Outside of angle brackets there is only `Trait for Type`.
    let mut depth = 0;
    let mut bare = String::new();
    let mut before = ' ';
    for c in rest.chars() {
        match c {
            '<' => depth += 1,
            '>' if before == '-' => {}
            '>' => depth -= 1,
            c if depth == 0 => bare.push(c),
            _ => {}
        }
        before = c;
    }
    let of = bare.split(" where ").next()?;
    let of = of.rsplit(" for ").next()?.trim().trim_start_matches('&').trim_start_matches("mut ").trim();
    let name = of.rsplit("::").next()?.trim();
    (!name.is_empty() && name.chars().all(text::is_name_char)).then(|| name.to_owned())
}

/// Whether a symbol stands in a `use` line. `lines` keeps the texts that were read for it.
fn is_use(s: &Value, texts: &mut HashMap<PathBuf, String>) -> bool {
    let Some(f) = s["location"]["uri"].as_str().and_then(text::path_of) else {
        return false;
    };
    let line = s["location"]["range"]["start"]["line"].as_u64().unwrap_or(0) as usize;
    let text = texts.entry(f).or_insert_with_key(|f| std::fs::read_to_string(f).unwrap_or_default());
    let l = text.lines().nth(line).unwrap_or("").trim_start();
    let l = l.strip_prefix("pub").map_or(l, |r| r.trim_start().strip_prefix('(').and_then(|r| r.split_once(')')).map_or(r, |(_, r)| r));
    l.trim_start().starts_with("use ")
}

/// Removes the imports that no target using the file needs. The order is rustfmt's business.
fn unused_imports(r: &Report, file: &Path) -> Vec<Value> {
    let everywhere = |p: &&Problem| p.lsp["code"] == json!("unused_imports") && p.times >= r.times_compiled(file);
    let edits: Vec<Value> = r
        .problems
        .get(file)
        .into_iter()
        .flatten()
        .filter(everywhere)
        .filter_map(|p| p.fixes.first())
        .flat_map(|f| f.edits.iter().filter(|e| e.0 == file).map(|(_, range, new)| json!({"range": range, "newText": new})))
        .collect();
    if edits.is_empty() {
        return Vec::new();
    }
    vec![json!({"title": "Remove unused imports", "kind": "source.organizeImports", "edit": {"changes": {text::uri(file): edits}}})]
}

fn refusal(reason: &str, name: &str, uses: &[String]) -> String {
    let shown = uses.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
    let more = if uses.len() > 5 { format!(" and {} more places", uses.len() - 5) } else { String::new() };
    match reason {
        "used" => format!("it is used in {shown}{more}"),
        "traitItem" => "it belongs to a trait or its implementation".into(),
        "moduleFile" => "the module's file would stay behind".into(),
        "entryPoint" => "the program starts here".into(),
        "externallyUsed" => "code outside Rust can use it".into(),
        "containsImpl" => "it holds an `impl` that other code may need".into(),
        "readOnly" => "it belongs to a library".into(),
        "staleIndex" => format!("a file that is not compiled here, such as code for another platform, mentions `{name}` or could"),
        "notIndexed" => format!("`{name}` stands in code that does not compile at the moment"),
        r => r.to_owned(),
    }
}

fn uncovered(message: &str, severity: u8) -> Value {
    json!({"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}, "severity": severity,
        "source": "semadex", "code": "not-checked", "message": message})
}

/// Problems of a file, or the reason why it was not checked.
fn items(root: &Path, r: &Report, file: &Path, floor: u8) -> Vec<Value> {
    if let Some((at, why)) = &r.stopped
        && r.coverage(file) != Coverage::Checked
    {
        let at = at.strip_prefix(root).unwrap_or(at).display();
        // Nothing of the project was checked, which must not look like a clean file.
        return vec![uncovered(&format!("not checked: Cargo stops before it compiles it. {at}:{why}"), if floor == 2 { 1 } else { floor })];
    }
    match r.coverage(file) {
        Coverage::Checked => r.problems.get(file).into_iter().flatten().map(|p| p.lsp.clone()).collect(),
        Coverage::Blocked => vec![uncovered("not checked: a crate that this one needs has errors; mend those first", floor)],
        Coverage::Nightly => vec![uncovered("not checked: this needs a nightly compiler", 3)],
        Coverage::Unlinked => vec![uncovered(
            "not checked: cargo does not compile this file. No `mod` includes it, or its module or target is switched off by `cfg`, features or the platform",
            floor,
        )],
    }
}

/// Changes the compiler suggests for problems that touch a range.
fn compiler_fixes(problems: &[Problem], range: &Value) -> Vec<Value> {
    let at = |v: &Value| (v["line"].as_u64().unwrap_or(0), v["character"].as_u64().unwrap_or(0));
    let (from, to) = (at(&range["start"]), at(&range["end"]));
    let mut out = Vec::new();
    for p in problems {
        let r = &p.lsp["range"];
        if at(&r["start"]) > to || at(&r["end"]) < from {
            continue;
        }
        for f in &p.fixes {
            let mut files: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for (path, range, new) in &f.edits {
                files.entry(text::uri(path)).or_default().push(json!({"range": range, "newText": new}));
            }
            let title = if f.sure { f.title.clone() } else { format!("{} (check the result)", f.title) };
            out.push(
                json!({"title": title, "kind": "quickfix", "isPreferred": f.sure, "diagnostics": [p.lsp], "edit": {"changes": files}}),
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impl_blocks_tell_their_type() {
        for (title, t) in [
            ("impl Cart", Some("Cart")),
            ("impl<K, V: Fn() -> u8, S> HashMap<K, V, S>", Some("HashMap")),
            ("impl<T> Item<T> for &mut shop::Cart<T> where T: Copy", Some("Cart")),
            ("impl Item for [u8]", None),
            ("implicit", None),
        ] {
            assert_eq!(implementer(title).as_deref(), t, "{title}");
        }
    }
}

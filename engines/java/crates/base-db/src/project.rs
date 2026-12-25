//! 与构建系统无关的工程模型。由 `project-model` 从 Maven / Gradle / 手动配置导入后填充。

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModuleId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LibraryId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceRootKind {
    Main,
    Test,
    /// 注解处理器等生成的代码
    Generated,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SourceRoot {
    pub path: PathBuf,
    pub kind: SourceRootKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    Compile,
    Provided,
    Runtime,
    Test,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DependencyTarget {
    Module(ModuleId),
    /// 模块的测试代码（Maven 的 `test-jar` 依赖）
    ModuleTests(ModuleId),
    Library(LibraryId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Dependency {
    pub target: DependencyTarget,
    pub scope: Scope,
}

/// 模块的 main 或 test 编译。只列构建脚本直接写成路径的目录。
///
/// 文件只归一个模块，但别的模块也可以编译它（Gradle 的 `compileJava { source "../old/src" }`、
/// `srcDir "../old/src"`，Maven 的 build-helper-maven-plugin）。这里只用来避免把这样的类报成不存在。
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Compilation {
    pub sources: Vec<CompiledDir>,
    /// 类路径上不进 [`ProjectGraph::libraries`] 的目录
    pub class_dirs: Vec<PathBuf>,
}

/// 交给 javac 的一个源码目录。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CompiledDir {
    pub path: PathBuf,
    /// 文件通过每一个过滤器才参与编译。同一个编译的目录共用过滤器
    pub filters: Vec<Arc<PathFilter>>,
}

/// Gradle 和 maven-compiler-plugin 的 `include` / `exclude`，相对于目录、区分大小写。没有 `include`
/// 时全部包含。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PathFilter {
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
}

impl CompiledDir {
    /// 目录 `dir`（[`crate::file_dir`] 的形式）里的文件 `name` 是否由这个目录带进编译。
    pub fn compiles(&self, dir: &str, name: &str) -> bool {
        let root = self.path.to_string_lossy().replace('\\', "/");
        let root = root.trim_end_matches('/');
        if !crate::dir_is_within(dir, root) {
            return false;
        }
        let mut path: Vec<&str> = dir[root.len()..]
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        path.push(name);
        self.filters.iter().all(|filter| {
            (filter.includes.is_empty() || filter.includes.iter().any(|p| pattern_matches(p, &path)))
                // 排除一个目录就排除了里面的全部文件
                && !(1..=path.len())
                    .any(|len| filter.excludes.iter().any(|p| pattern_matches(p, &path[..len])))
        })
    }
}

fn pattern_matches(pattern: &str, path: &[&str]) -> bool {
    /// `star` 匹配任意多个元素。只需要回到最近的一个 `star`，不会指数级回溯
    fn matches<P, T>(
        pattern: &[P],
        text: &[T],
        star: impl Fn(&P) -> bool,
        one: impl Fn(&P, &T) -> bool,
    ) -> bool {
        let (mut p, mut t, mut retry) = (0, 0, None);
        while t < text.len() {
            if pattern.get(p).is_some_and(&star) {
                retry = Some((p + 1, t));
                p += 1;
            } else if pattern.get(p).is_some_and(|c| one(c, &text[t])) {
                (p, t) = (p + 1, t + 1);
            } else if let Some((after, from)) = retry {
                retry = Some((after, from + 1));
                (p, t) = (after, from + 1);
            } else {
                return false;
            }
        }
        pattern[p..].iter().all(star)
    }
    let mut parts: Vec<&str> = pattern
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    // `dir/` 就是 `dir/**`
    if pattern.ends_with(['/', '\\']) {
        parts.push("**");
    }
    matches(
        &parts,
        path,
        |part| *part == "**",
        |part, name| {
            let (part, name): (Vec<char>, Vec<char>) =
                (part.chars().collect(), name.chars().collect());
            matches(&part, &name, |c| *c == '*', |c, n| *c == '?' || c == n)
        },
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModuleData {
    pub name: String,
    pub root: PathBuf,
    pub source_roots: Vec<SourceRoot>,
    /// main 和 test 的编译；不知道时为空
    pub compilations: [Compilation; 2],
    /// Java 语言级别（8、11、17、21 …）；未知时为 `None`
    pub language_level: Option<u32>,
    /// 测试代码单独设置的语言级别（Maven 的 `testRelease` / `testSource`）；`None` 时与
    /// `language_level` 相同
    pub test_language_level: Option<u32>,
    /// `javac --release N`：只能用 JDK 第 N 版的 API。只设了 `-source` 时为 `None`，
    /// 这时编译用的是 JDK 自身的全部 API
    pub api_release: Option<u32>,
    /// 编译时开启了预览特性（`--enable-preview`）
    pub preview: bool,
    pub dependencies: Vec<Dependency>,
    /// 构建时用的 jar，在 `dependencies` 里换成了工作区里同坐标、不同版本的模块。
    /// 类型按那个模块的源码解析；这里只用来避免把它没有、jar 里有的类报成不存在
    pub replaced_jars: Vec<Dependency>,
    /// 编译输出目录（`kind` 为 `Main` 或 `Test`），例如 Maven 的 `target/classes`、
    /// Gradle 的 `build/classes/java/main`。调试器拼运行时类路径时用；目录不一定已经存在
    pub output_dirs: Vec<SourceRoot>,
    /// 源文件编码（Maven 的 `project.build.sourceEncoding`、Gradle 的
    /// `compileJava.options.encoding`），按构建文件里写的原样给出；没有设置时为 `None`
    pub encoding: Option<String>,
    /// `dependencies` 已经是按构建工具规则解析出的完整传递闭包（Maven 导入：版本仲裁、
    /// exclusion、optional 都处理过，经由依赖模块到达的库和模块也在里面）。这时拼运行时
    /// 类路径不能再展开依赖模块自己的依赖，否则会带进被排除的和 optional 的依赖。
    /// 其他情况为 `false`，依赖模块的依赖要展开：手动配置的模块；Gradle 导入的是编译类路径，
    /// 依赖模块的 `implementation` 依赖不在里面，运行时却需要
    pub transitive_dependencies: bool,
}

impl ModuleData {
    pub(crate) fn source_root_candidates(
        &self,
    ) -> impl Iterator<Item = (&Path, bool, &SourceRoot)> {
        self.source_roots.iter().map(|root| {
            let internal = root.path.starts_with(&self.root);
            (root.path.as_path(), internal, root)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LibraryData {
    /// 展示用的名字，通常是 `group:artifact:version`
    pub name: String,
    pub jar: PathBuf,
    pub sources: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JdkInfo {
    pub home: PathBuf,
    /// 特性版本号（8、11、17、21 …）
    pub version: u32,
    /// 完整版本号，和这个 JDK 的 `java.version` 一样（`1.8.0_392`、`17.0.9`、`25-ea`）
    pub java_version: String,
    pub src_zip: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ProjectGraph {
    pub modules: Vec<ModuleData>,
    pub libraries: Vec<LibraryData>,
    pub jdk: Option<JdkInfo>,
}

impl ProjectGraph {
    pub fn module(&self, id: ModuleId) -> &ModuleData {
        &self.modules[id.0 as usize]
    }

    pub fn library(&self, id: LibraryId) -> &LibraryData {
        &self.libraries[id.0 as usize]
    }

    /// 路径落在哪个模块的哪个源码根下。模块的内部根优先于其他模块的外部根。
    /// 同级时取最深的根，深度相同则取第一个。
    pub fn source_root_of(&self, path: &Path) -> Option<(ModuleId, &SourceRoot)> {
        vfs::select_source_root(
            path,
            self.modules.iter().enumerate().flat_map(|(index, module)| {
                module
                    .source_root_candidates()
                    .map(move |(path, internal, root)| {
                        (path, internal, (ModuleId(index as u32), root))
                    })
            }),
        )
    }

    pub fn all_source_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = self
            .modules
            .iter()
            .flat_map(|m| m.source_roots.iter().map(|r| r.path.clone()))
            .collect();
        roots.sort();
        roots.dedup();
        roots
    }

    /// 每个源码根、它是否位于声明模块内，以及该模块声明的源文件编码。
    pub fn source_root_encodings(
        &self,
    ) -> impl Iterator<Item = (PathBuf, bool, Option<&str>)> + '_ {
        self.modules.iter().flat_map(|module| {
            module.source_root_candidates().map(|(path, internal, _)| {
                (path.to_path_buf(), internal, module.encoding.as_deref())
            })
        })
    }

    /// `modules` 选中的模块里用到的最高语言级别，用作不属于任何模块的文件的默认。
    pub fn max_language_level(&self, modules: impl Fn(ModuleId) -> bool) -> Option<u32> {
        self.modules
            .iter()
            .enumerate()
            .filter(|(idx, _)| modules(ModuleId(*idx as u32)))
            .flat_map(|(_, m)| [m.language_level, m.test_language_level])
            .flatten()
            .max()
    }

    /// 限制 JDK API 的版本：所有模块都用 `--release` 编译时取其中最高的；
    /// 有模块没限制时不限制。
    pub fn api_release(&self) -> Option<u32> {
        let mut max = None;
        for module in &self.modules {
            let release = module.api_release?;
            max = max.max(Some(release));
        }
        max
    }

    /// 按库名找它的源码包。
    pub fn library_by_jar(&self, jar: &Path) -> Option<&LibraryData> {
        self.libraries.iter().find(|lib| lib.jar == jar)
    }

    /// 容器（jar、JDK 镜像）的源码包：库自己配的；JDK 里的类用 JDK 的 `src.zip`。
    pub fn sources_of(&self, container: &Path) -> Option<PathBuf> {
        if let Some(library) = self.library_by_jar(container) {
            return library.sources.clone();
        }
        let jdk = self.jdk.as_ref()?;
        container
            .starts_with(&jdk.home)
            .then(|| jdk.src_zip.clone())
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_dir_applies_gradle_patterns() {
        let compiles = |includes: &[&str], excludes: &[&str], dir: &str, name: &str| {
            let strings = |list: &[&str]| list.iter().map(|s| s.to_string()).collect();
            CompiledDir {
                path: "/old/src".into(),
                filters: vec![Arc::new(PathFilter {
                    includes: strings(includes),
                    excludes: strings(excludes),
                })],
            }
            .compiles(dir, name)
        };
        assert!(compiles(&[], &[], "/old/src/demo", "A.java"));
        assert!(!compiles(&[], &[], "/old/src2/demo", "A.java"));
        assert!(compiles(&["**/*.java"], &[], "/old/src", "A.java"));
        assert!(compiles(&["demo/"], &[], "/old/src/demo/a", "A.java"));
        assert!(!compiles(
            &["demo/*.java"],
            &[],
            "/old/src/demo/a",
            "A.java"
        ));
        assert!(!compiles(&["demo"], &[], "/old/src/demo", "A.java"));
        assert!(!compiles(&[], &["demo"], "/old/src/demo/a", "A.java"));
        assert!(!compiles(&[], &["**/A?.java"], "/old/src/demo", "Ab.java"));
        assert!(compiles(&[], &["**/a.java"], "/old/src/demo", "A.java"));
        assert!(compiles(
            &["**/demo/**/b/*"],
            &[],
            "/old/src/demo/a/b/b",
            "A.java"
        ));
        let stars = format!("**/{}B.java", "*".repeat(40));
        assert!(!compiles(
            &[&stars],
            &[],
            "/old/src/demo",
            &format!("{}.java", "a".repeat(200))
        ));
    }
}

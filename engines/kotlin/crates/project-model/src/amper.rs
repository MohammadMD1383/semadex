//! semadex: JetBrains Amper project model for Kotlin (`project.yaml`, `module.yaml`,
//! `*.module-template.yaml`, `gradle/libs.versions.toml`), including Kotlin Multiplatform
//! source sets (`src/`, `src@jvm/`, `test/`, `test@jvm/`, etc.).

use std::path::{Path, PathBuf};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::bazel::{inherit_source_set_libraries, push_library};
use crate::gradle::lexically_normal;
use crate::local_repository::{
    Coordinates, LocalRepository, glob_matches, local_sources_jar, parse_java_release,
};
use crate::{
    Classpath, CompilerOptions, Library, ModelOrigin, Module, ModuleId, Platform, ProjectModel,
    SourceSet, SourceSetId, SourceSetKind,
};

/// Whether `directory` is the root of a standalone JetBrains Amper build.
pub fn is_build(directory: &Path) -> bool {
    let has_marker = directory.join("project.yaml").is_file() || directory.join("module.yaml").is_file();
    has_marker
        && !crate::gradle::is_build(directory)
        && !crate::maven::is_build(directory)
        && !crate::bazel::is_build(directory)
}

/// Whether changing `path` can change an Amper build's model.
pub fn is_build_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        name,
        "project.yaml" | "module.yaml" | "libs.versions.toml"
    ) || name.ends_with(".module-template.yaml")
}

/// The module directories owned by the Amper workspace at `root` (including `root`).
pub fn module_directories(root: &Path) -> Vec<PathBuf> {
    let root = lexically_normal(root);
    let mut dirs = vec![root.clone()];
    let project_yaml = root.join("project.yaml");
    if let Ok(text) = std::fs::read_to_string(&project_yaml) {
        let doc = parse_yaml(&text);
        for pat in doc.string_list("modules") {
            expand_module_pattern(&root, &pat, &mut dirs);
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

/// Reads the Amper build at `root` using the user's local caches.
pub(crate) fn read(root: &Path) -> ProjectModel {
    read_with_repository(root, &LocalRepository::of_user())
}

pub(crate) fn read_with_repository(root: &Path, repo: &LocalRepository) -> ProjectModel {
    let root = lexically_normal(root);

    let catalog = std::fs::read_to_string(root.join("gradle/libs.versions.toml"))
        .ok()
        .map(|t| VersionCatalog::parse(&t))
        .unwrap_or_default();

    let mut module_dirs = Vec::new();
    let project_yaml = root.join("project.yaml");
    if let Ok(text) = std::fs::read_to_string(&project_yaml) {
        let doc = parse_yaml(&text);
        for pat in doc.string_list("modules") {
            expand_module_pattern(&root, &pat, &mut module_dirs);
        }
    }
    if root.join("module.yaml").is_file() && !module_dirs.contains(&root) {
        module_dirs.insert(0, root.clone());
    }
    module_dirs.sort();
    module_dirs.dedup();

    let mut parsed_modules: Vec<ParsedModule> = Vec::new();
    for dir in module_dirs {
        let mod_yaml = dir.join("module.yaml");
        if mod_yaml.is_file() {
            parsed_modules.push(parse_module(&root, &dir, &mod_yaml));
        }
    }

    if parsed_modules.is_empty() {
        return crate::convention::discover(&root);
    }

    let mut modules = Vec::new();
    let mut source_sets = Vec::new();

    // Track per-module main/jvmMain/commonMain source set ids for inter-module linking
    let mut dir_to_module: FxHashMap<PathBuf, ModuleId> = FxHashMap::default();
    let mut name_to_module: FxHashMap<String, ModuleId> = FxHashMap::default();
    let mut module_primary_sets: FxHashMap<ModuleId, Vec<SourceSetId>> = FxHashMap::default();
    let mut module_common_main: FxHashMap<ModuleId, SourceSetId> = FxHashMap::default();
    struct SetDepSpec {
        module_id: ModuleId,
        module_dir: PathBuf,
        deps: Vec<AmperDep>,
        boms: Vec<AmperDep>,
        kotlin_version: Option<String>,
    }
    let mut set_dep_specs: Vec<SetDepSpec> = Vec::new();

    for m in &parsed_modules {
        let module_id = ModuleId(modules.len() as u32);
        dir_to_module.insert(m.dir.clone(), module_id);
        name_to_module.insert(m.name.clone(), module_id);

        let discovered = discover_source_sets(m);
        let mut mod_set_ids = Vec::new();
        let mut common_main_id = None;
        let mut common_test_id = None;
        let mut platform_mains: FxHashMap<String, SourceSetId> = FxHashMap::default();
        let mut primary_mains = Vec::new();

        for spec in discovered {
            let id = SourceSetId(source_sets.len() as u32);
            mod_set_ids.push(id);
            if spec.kind == SourceSetKind::Main {
                if spec.platform_tag.is_none() {
                    common_main_id = Some(id);
                    primary_mains.push(id);
                } else if let Some(ref tag) = spec.platform_tag {
                    platform_mains.insert(tag.clone(), id);
                    if matches!(tag.as_str(), "jvm" | "android") {
                        primary_mains.push(id);
                    }
                }
            } else if spec.platform_tag.is_none() {
                common_test_id = Some(id);
            }

            let mut own_deps = Vec::new();
            if spec.kind == SourceSetKind::Main {
                if spec.platform_tag.is_some()
                    && let Some(cm) = common_main_id
                {
                    own_deps.push(cm);
                }
            } else {
                if let Some(cm) = common_main_id {
                    own_deps.push(cm);
                }
                if let Some(ref tag) = spec.platform_tag {
                    if let Some(&pm) = platform_mains.get(tag) {
                        own_deps.push(pm);
                    }
                    if let Some(ct) = common_test_id {
                        own_deps.push(ct);
                    }
                }
            }

            source_sets.push(SourceSet {
                id,
                module: module_id,
                name: spec.name,
                kind: spec.kind,
                platform: spec.platform,
                directories: spec.directories,
                dependencies: own_deps,
                libraries: Vec::new(),
                classpath: Classpath::Complete,
                unresolved: Vec::new(),
                compiler: m.compiler.clone(),
            });
            set_dep_specs.push(SetDepSpec {
                module_id,
                module_dir: m.dir.clone(),
                deps: spec.deps,
                boms: m.boms.clone(),
                kotlin_version: m.kotlin_version.clone(),
            });
        }

        if let Some(cm) = common_main_id {
            module_common_main.insert(module_id, cm);
        }
        module_primary_sets.insert(module_id, primary_mains);
        modules.push(Module {
            name: m.name.clone(),
            directory: m.dir.clone(),
            build_directory: Module::default_build_directory(&m.dir),
            source_sets: mod_set_ids,
        });
    }

    // Resolve dependencies and libraries for each source set
    for (
        idx,
        SetDepSpec {
            module_id: own_mod,
            module_dir: mod_dir,
            deps: raw_deps,
            boms: raw_boms,
            kotlin_version,
        },
    ) in set_dep_specs.into_iter().enumerate()
    {
        let own_ss_id = SourceSetId(idx as u32);
        let is_common_only = source_sets[idx].name.starts_with("common");
        let is_jvm = source_sets[idx].platform == Platform::Jvm;

        let boms: Vec<Coordinates> = raw_boms
            .iter()
            .filter_map(|b| resolve_coord_spec(&b.spec, &catalog, None))
            .collect();
        let bom_versions = repo.bom_versions(&boms);

        let mut set_deps = source_sets[idx].dependencies.clone();
        let mut libraries = Vec::new();
        let mut unresolved = Vec::new();
        let mut wanted_coords = Vec::new();

        for dep in raw_deps {
            if dep.is_bom {
                continue;
            }
            if let Some(target_mod) =
                resolve_module_dep(&root, &mod_dir, &dep.spec, &dir_to_module, &name_to_module)
            {
                if target_mod != own_mod {
                    let targets: Vec<SourceSetId> = if is_common_only {
                        module_common_main
                            .get(&target_mod)
                            .copied()
                            .into_iter()
                            .collect()
                    } else {
                        module_primary_sets
                            .get(&target_mod)
                            .cloned()
                            .unwrap_or_default()
                    };
                    for t in targets {
                        if t != own_ss_id && !set_deps.contains(&t) {
                            set_deps.push(t);
                        }
                    }
                }
                continue;
            }
            if dep.spec.ends_with(".jar") {
                let p = if Path::new(&dep.spec).is_absolute() {
                    PathBuf::from(&dep.spec)
                } else {
                    lexically_normal(&mod_dir.join(&dep.spec))
                };
                if p.is_file() {
                    push_library(
                        &mut libraries,
                        Library {
                            coordinates: None,
                            sources_jar: local_sources_jar(&p),
                            jar: p,
                        },
                    );
                }
                continue;
            }
            if is_jvm {
                if let Some(coord) = resolve_coord_spec(&dep.spec, &catalog, Some(&bom_versions)) {
                    wanted_coords.push(coord);
                } else if let Some(ga) = unresolved_ga(&dep.spec, &catalog) {
                    unresolved.push(ga);
                }
            }
        }

        // Amper implicitly provides `kotlin-stdlib` for Kotlin modules when `settings.kotlin.version` is set
        if is_jvm
            && let Some(kv) = kotlin_version
            && !wanted_coords
                .iter()
                .any(|c| c.group == "org.jetbrains.kotlin" && c.artifact == "kotlin-stdlib")
        {
            let stdlib = Coordinates::new("org.jetbrains.kotlin", "kotlin-stdlib", kv);
            let probe = repo.resolve_artifacts(vec![stdlib]);
            for lib in probe.libraries {
                push_library(&mut libraries, lib);
            }
        }

        if !wanted_coords.is_empty() {
            let resolved = repo.resolve_artifacts(wanted_coords);
            for lib in resolved.libraries {
                push_library(&mut libraries, lib);
            }
            unresolved.extend(resolved.missing);
        }
        unresolved.sort();
        unresolved.dedup();
        let classpath = if unresolved.is_empty() {
            Classpath::Complete
        } else {
            Classpath::Partial
        };

        source_sets[idx].dependencies = set_deps;
        source_sets[idx].libraries = libraries;
        source_sets[idx].unresolved = unresolved;
        source_sets[idx].classpath = classpath;
    }

    inherit_source_set_libraries(&mut source_sets);
    ProjectModel::new(root, ModelOrigin::Amper, modules, source_sets, None)
}

struct ParsedModule {
    name: String,
    dir: PathBuf,
    gradle_layout: bool,
    platforms: Vec<String>,
    compiler: CompilerOptions,
    kotlin_version: Option<String>,
    deps_by_section: FxHashMap<String, Vec<AmperDep>>,
    boms: Vec<AmperDep>,
}

#[derive(Debug, Clone)]
struct AmperDep {
    spec: String,
    is_bom: bool,
}

struct SourceSetSpec {
    name: String,
    kind: SourceSetKind,
    platform: Platform,
    platform_tag: Option<String>,
    directories: Vec<PathBuf>,
    deps: Vec<AmperDep>,
}

fn parse_module(root: &Path, dir: &Path, mod_yaml: &Path) -> ParsedModule {
    let rel = dir.strip_prefix(root).unwrap_or(dir);
    let segments: Vec<String> = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(str::to_owned))
        .collect();
    let name = if segments.is_empty() {
        ":".to_owned()
    } else {
        format!(":{}", segments.join(":"))
    };
    let mut parsed = ParsedModule {
        name,
        dir: dir.to_path_buf(),
        gradle_layout: false,
        platforms: Vec::new(),
        compiler: CompilerOptions::default(),
        kotlin_version: None,
        deps_by_section: FxHashMap::default(),
        boms: Vec::new(),
    };
    let mut visited = FxHashSet::default();
    ingest_module_yaml(dir, mod_yaml, &mut parsed, &mut visited, 0);
    parsed
}

fn ingest_module_yaml(
    mod_dir: &Path,
    yaml_path: &Path,
    out: &mut ParsedModule,
    visited: &mut FxHashSet<PathBuf>,
    depth: usize,
) {
    if depth > 8 || !visited.insert(yaml_path.to_path_buf()) {
        return;
    }
    let Ok(text) = std::fs::read_to_string(yaml_path) else {
        return;
    };
    let doc = parse_yaml(&text);
    let base_dir = yaml_path.parent().unwrap_or(mod_dir);

    for tmpl in doc.string_list("apply") {
        let p = lexically_normal(&base_dir.join(tmpl));
        if p.is_file() {
            ingest_module_yaml(mod_dir, &p, out, visited, depth + 1);
        }
    }

    if let Some(layout) = doc.scalar("layout")
        && layout.eq_ignore_ascii_case("gradle-jvm")
    {
        out.gradle_layout = true;
    }

    if let Some(product) = doc.get("product") {
        match product {
            YamlVal::Str(s) => {
                if let Some((plat, _)) = s.split_once('/') {
                    let p = plat.trim().to_owned();
                    if !p.is_empty() && !out.platforms.contains(&p) {
                        out.platforms.push(p);
                    }
                }
            }
            YamlVal::Map(_) => {
                for p in product.string_list("platforms") {
                    if !p.is_empty() && !out.platforms.contains(&p) {
                        out.platforms.push(p);
                    }
                }
            }
            YamlVal::Seq(_) => {}
        }
    }

    for key in ["settings", "settings@jvm", "settings@android"] {
        if let Some(settings) = doc.get(key) {
            for sub in ["jvm", "java"] {
                if let Some(rel) = settings
                    .get(sub)
                    .and_then(|n| n.scalar("release"))
                    .and_then(parse_java_release)
                {
                    out.compiler.jdk_release = Some(rel);
                    out.compiler.declared = true;
                }
            }
            if let Some(kt) = settings.get("kotlin") {
                out.compiler.declared = true;
                if let Some(v) = kt.scalar("languageVersion") {
                    out.compiler.language_version = Some(v.to_owned());
                }
                if let Some(v) = kt.scalar("apiVersion") {
                    out.compiler.api_version = Some(v.to_owned());
                }
                if let Some(v) = kt.scalar("version") {
                    out.kotlin_version = Some(v.to_owned());
                }
                if kt.scalar("allWarningsAsErrors") == Some("true") {
                    out.compiler.warnings_as_errors = true;
                }
                if kt.scalar("suppressWarnings") == Some("true") {
                    out.compiler.suppress_warnings = true;
                }
                for opt in kt.string_list("optIns") {
                    if !out.compiler.opt_in.contains(&opt) {
                        out.compiler.opt_in.push(opt);
                    }
                }
            }
        }
    }

    if let YamlVal::Map(entries) = &doc {
        for (k, v) in entries {
            if k == "dependencies"
                || k == "test-dependencies"
                || k.starts_with("dependencies@")
                || k.starts_with("test-dependencies@")
            {
                let deps = parse_dep_list(v);
                for d in &deps {
                    if d.is_bom {
                        out.boms.push(d.clone());
                    }
                }
                out.deps_by_section.entry(k.clone()).or_default().extend(deps);
            }
        }
    }
}

fn discover_source_sets(m: &ParsedModule) -> Vec<SourceSetSpec> {
    let dir = &m.dir;
    let has_gradle_dirs = m.gradle_layout
        || dir.join("src/main/kotlin").is_dir()
        || dir.join("src/main/java").is_dir()
        || dir.join("src/test/kotlin").is_dir()
        || dir.join("src/test/java").is_dir();

    if has_gradle_dirs {
        let mut out = Vec::new();
        let main_dirs: Vec<PathBuf> = ["src/main/kotlin", "src/main/java"]
            .into_iter()
            .map(|r| dir.join(r))
            .filter(|p| p.is_dir())
            .collect();
        let test_dirs: Vec<PathBuf> = ["src/test/kotlin", "src/test/java"]
            .into_iter()
            .map(|r| dir.join(r))
            .filter(|p| p.is_dir())
            .collect();
        let mut main_deps = m.deps_by_section.get("dependencies").cloned().unwrap_or_default();
        main_deps.extend(m.deps_by_section.get("dependencies@jvm").cloned().unwrap_or_default());
        main_deps.extend(m.deps_by_section.get("dependencies@android").cloned().unwrap_or_default());
        let mut test_deps = m.deps_by_section.get("test-dependencies").cloned().unwrap_or_default();
        test_deps.extend(m.deps_by_section.get("test-dependencies@jvm").cloned().unwrap_or_default());
        test_deps.extend(m.deps_by_section.get("test-dependencies@android").cloned().unwrap_or_default());
        if !main_dirs.is_empty() {
            out.push(SourceSetSpec {
                name: "main".to_owned(),
                kind: SourceSetKind::Main,
                platform: Platform::Jvm,
                platform_tag: None,
                directories: main_dirs,
                deps: main_deps,
            });
        }
        if !test_dirs.is_empty() {
            out.push(SourceSetSpec {
                name: "test".to_owned(),
                kind: SourceSetKind::Test,
                platform: Platform::Jvm,
                platform_tag: None,
                directories: test_dirs,
                deps: test_deps,
            });
        }
        return out;
    }

    // Discover `src@<tag>` and `test@<tag>` directories
    let mut platform_src_dirs: Vec<(String, PathBuf)> = Vec::new();
    let mut platform_test_dirs: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let name = entry.file_name();
            let ns = name.to_string_lossy();
            if let Some(tag) = ns.strip_prefix("src@")
                && !tag.is_empty()
            {
                platform_src_dirs.push((tag.to_owned(), entry.path()));
            } else if let Some(tag) = ns.strip_prefix("test@")
                && !tag.is_empty()
            {
                platform_test_dirs.push((tag.to_owned(), entry.path()));
            }
        }
    }
    platform_src_dirs.sort();
    platform_test_dirs.sort();

    let is_multiplatform = m.platforms.len() > 1
        || m.platforms
            .iter()
            .any(|p| Platform::of_name(p) == Platform::NotJvm)
        || platform_src_dirs
            .iter()
            .any(|(t, _)| !matches!(t.as_str(), "jvm" | "android" | "common"))
        || platform_test_dirs
            .iter()
            .any(|(t, _)| !matches!(t.as_str(), "jvm" | "android" | "common"));

    let mut out = Vec::new();
    if !is_multiplatform {
        // Single-platform JVM/Android Amper module: `src/` + `src@jvm/` -> `main`, `test/` + `test@jvm/` -> `test`
        let mut main_dirs = Vec::new();
        for rel in ["src", "src@jvm", "src@android", "src@common"] {
            let p = dir.join(rel);
            if p.is_dir() {
                main_dirs.push(p);
            }
        }
        let mut test_dirs = Vec::new();
        for rel in ["test", "test@jvm", "test@android", "test@common"] {
            let p = dir.join(rel);
            if p.is_dir() {
                test_dirs.push(p);
            }
        }
        let mut main_deps = m.deps_by_section.get("dependencies").cloned().unwrap_or_default();
        main_deps.extend(m.deps_by_section.get("dependencies@jvm").cloned().unwrap_or_default());
        main_deps.extend(m.deps_by_section.get("dependencies@android").cloned().unwrap_or_default());
        let mut test_deps = m.deps_by_section.get("test-dependencies").cloned().unwrap_or_default();
        test_deps.extend(m.deps_by_section.get("test-dependencies@jvm").cloned().unwrap_or_default());
        test_deps.extend(m.deps_by_section.get("test-dependencies@android").cloned().unwrap_or_default());

        if !main_dirs.is_empty() || test_dirs.is_empty() {
            if main_dirs.is_empty() {
                main_dirs.push(dir.join("src"));
            }
            out.push(SourceSetSpec {
                name: "main".to_owned(),
                kind: SourceSetKind::Main,
                platform: Platform::Jvm,
                platform_tag: None,
                directories: main_dirs,
                deps: main_deps,
            });
        }
        if !test_dirs.is_empty() {
            out.push(SourceSetSpec {
                name: "test".to_owned(),
                kind: SourceSetKind::Test,
                platform: Platform::Jvm,
                platform_tag: None,
                directories: test_dirs,
                deps: test_deps,
            });
        }
        return out;
    }

    // Multiplatform Amper module: `commonMain`, `<platform>Main`, `commonTest`, `<platform>Test`
    let common_src = dir.join("src");
    if common_src.is_dir() {
        out.push(SourceSetSpec {
            name: "commonMain".to_owned(),
            kind: SourceSetKind::Main,
            platform: Platform::Jvm,
            platform_tag: None,
            directories: vec![common_src],
            deps: m
                .deps_by_section
                .get("dependencies")
                .cloned()
                .unwrap_or_default(),
        });
    }
    for (tag, p) in platform_src_dirs {
        let name = format!("{tag}Main");
        let platform = Platform::of_name(&name);
        let deps = m
            .deps_by_section
            .get(&format!("dependencies@{tag}"))
            .cloned()
            .unwrap_or_default();
        out.push(SourceSetSpec {
            name,
            kind: SourceSetKind::Main,
            platform,
            platform_tag: Some(tag),
            directories: vec![p],
            deps,
        });
    }
    let common_test = dir.join("test");
    if common_test.is_dir() {
        out.push(SourceSetSpec {
            name: "commonTest".to_owned(),
            kind: SourceSetKind::Test,
            platform: Platform::Jvm,
            platform_tag: None,
            directories: vec![common_test],
            deps: m
                .deps_by_section
                .get("test-dependencies")
                .cloned()
                .unwrap_or_default(),
        });
    }
    for (tag, p) in platform_test_dirs {
        let name = format!("{tag}Test");
        let platform = Platform::of_name(&name);
        let deps = m
            .deps_by_section
            .get(&format!("test-dependencies@{tag}"))
            .cloned()
            .unwrap_or_default();
        out.push(SourceSetSpec {
            name,
            kind: SourceSetKind::Test,
            platform,
            platform_tag: Some(tag),
            directories: vec![p],
            deps,
        });
    }
    out
}

fn parse_dep_list(node: &YamlVal) -> Vec<AmperDep> {
    let YamlVal::Seq(items) = node else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            YamlVal::Str(s) => {
                let s = s.trim();
                if let Some(rest) = s.strip_prefix("bom:") {
                    out.push(AmperDep {
                        spec: rest.trim().to_owned(),
                        is_bom: true,
                    });
                } else if !s.is_empty() {
                    out.push(AmperDep {
                        spec: s.to_owned(),
                        is_bom: false,
                    });
                }
            }
            YamlVal::Map(entries) => {
                for (k, v) in entries {
                    if k == "bom" {
                        if let Some(s) = v.as_str() {
                            out.push(AmperDep {
                                spec: s.to_owned(),
                                is_bom: true,
                            });
                        }
                        continue;
                    }
                    out.push(AmperDep {
                        spec: k.clone(),
                        is_bom: k == "$bom",
                    });
                }
            }
            YamlVal::Seq(_) => {}
        }
    }
    out
}

fn expand_module_pattern(root: &Path, pattern: &str, out: &mut Vec<PathBuf>) {
    let pattern = pattern.trim().trim_start_matches("./");
    if pattern.is_empty() || pattern == "." {
        if root.join("module.yaml").is_file() {
            out.push(root.to_path_buf());
        }
        return;
    }
    if !pattern.contains('*') {
        let dir = lexically_normal(&root.join(pattern));
        if dir.join("module.yaml").is_file() {
            out.push(dir);
        }
        return;
    }
    let mut found = Vec::new();
    collect_module_yamls(root, root, &mut found);
    for dir in found {
        if let Ok(rel) = dir.strip_prefix(root) {
            let rel_s = rel
                .components()
                .filter_map(|c| c.as_os_str().to_str())
                .collect::<Vec<_>>()
                .join("/");
            if glob_matches(pattern, &rel_s) {
                out.push(dir);
            }
        }
    }
}

fn collect_module_yamls(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    if dir != root && dir.join("module.yaml").is_file() {
        out.push(dir.to_path_buf());
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let ns = name.to_string_lossy();
        if ns.starts_with('.') || crate::convention::is_excluded_directory(&ns) {
            continue;
        }
        collect_module_yamls(root, &entry.path(), out);
    }
}

fn resolve_module_dep(
    root: &Path,
    mod_dir: &Path,
    spec: &str,
    dir_to_module: &FxHashMap<PathBuf, ModuleId>,
    name_to_module: &FxHashMap<String, ModuleId>,
) -> Option<ModuleId> {
    if spec.starts_with("./") || spec.starts_with("../") || spec == "." {
        let joined = lexically_normal(&mod_dir.join(spec));
        return dir_to_module.get(&joined).copied();
    }
    if let Some(rel) = spec.strip_prefix(':') {
        let path = lexically_normal(&root.join(rel.replace(':', "/")));
        return dir_to_module
            .get(&path)
            .copied()
            .or_else(|| name_to_module.get(spec).copied());
    }
    None
}

fn resolve_coord_spec(
    spec: &str,
    catalog: &VersionCatalog,
    boms: Option<&FxHashMap<(String, String), String>>,
) -> Option<Coordinates> {
    if let Some(alias) = spec.strip_prefix("$libs.") {
        return catalog.lookup(alias, boms);
    }
    if spec.starts_with('$') {
        return None;
    }
    if let Some(coord) = Coordinates::parse(spec) {
        return Some(coord);
    }
    if let Some((g, a)) = spec.split_once(':')
        && !a.contains(':')
        && let Some(boms) = boms
        && let Some(v) = boms.get(&(g.to_owned(), a.to_owned()))
    {
        return Some(Coordinates::new(g, a, v));
    }
    None
}

fn unresolved_ga(spec: &str, catalog: &VersionCatalog) -> Option<String> {
    if let Some(alias) = spec.strip_prefix("$libs.") {
        return catalog.lookup_ga(alias);
    }
    if spec.starts_with('$') || spec.starts_with('.') || spec.starts_with(':') {
        return None;
    }
    let parts: Vec<&str> = spec.split(':').collect();
    (parts.len() >= 2 && !parts[0].is_empty() && !parts[1].is_empty())
        .then(|| format!("{}:{}", parts[0], parts[1]))
}

// ---------------------------------------------------------------------------
// Minimal `gradle/libs.versions.toml` parser (zero extra crate dependencies)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct VersionCatalog {
    entries: FxHashMap<String, (String, String, Option<String>)>,
}

impl VersionCatalog {
    fn parse(text: &str) -> VersionCatalog {
        let mut section = "";
        let mut versions: FxHashMap<String, String> = FxHashMap::default();
        let mut raw_libs: Vec<(String, String)> = Vec::new();
        for raw in text.lines() {
            let line = strip_yaml_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                section = sec.trim();
                continue;
            }
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            let key = unquote(key.trim());
            let val = val.trim();
            if section == "versions" {
                if let Some(v) = parse_toml_version(val) {
                    versions.insert(key, v);
                }
            } else if section == "libraries" {
                raw_libs.push((key, val.to_owned()));
            }
        }
        let mut entries = FxHashMap::default();
        for (alias, val) in raw_libs {
            let norm = normalize_catalog_alias(&alias);
            if val.starts_with('{') && val.ends_with('}') {
                let inner = &val[1..val.len() - 1];
                let mut module = None;
                let mut group = None;
                let mut name = None;
                let mut ver = None;
                let mut ver_ref = None;
                for part in split_flow(inner) {
                    if let Some((k, v)) = part.split_once('=') {
                        let k = k.trim();
                        let v = unquote(v.trim());
                        match k {
                            "module" => module = Some(v),
                            "group" => group = Some(v),
                            "name" => name = Some(v),
                            "version" => ver = Some(v),
                            "version.ref" => ver_ref = Some(v),
                            _ => {}
                        }
                    }
                }
                let ga = module
                    .and_then(|m| m.split_once(':').map(|(g, a)| (g.to_owned(), a.to_owned())))
                    .or_else(|| Some((group?, name?)));
                let Some((g, a)) = ga else { continue };
                let resolved_ver = ver.or_else(|| ver_ref.and_then(|r| versions.get(&r).cloned()));
                entries.insert(norm, (g, a, resolved_ver));
            } else {
                let s = unquote(&val);
                if let Some(c) = Coordinates::parse(&s) {
                    entries.insert(norm, (c.group, c.artifact, Some(c.version)));
                } else if let Some((g, a)) = s.split_once(':') {
                    entries.insert(norm, (g.to_owned(), a.to_owned(), None));
                }
            }
        }
        VersionCatalog { entries }
    }

    fn lookup(
        &self,
        alias: &str,
        boms: Option<&FxHashMap<(String, String), String>>,
    ) -> Option<Coordinates> {
        let (g, a, ver) = self.entries.get(&normalize_catalog_alias(alias))?;
        let ver = ver
            .clone()
            .or_else(|| boms.and_then(|b| b.get(&(g.clone(), a.clone())).cloned()))?;
        Some(Coordinates::new(g, a, ver))
    }

    fn lookup_ga(&self, alias: &str) -> Option<String> {
        let (g, a, _) = self.entries.get(&normalize_catalog_alias(alias))?;
        Some(format!("{g}:{a}"))
    }
}

fn parse_toml_version(val: &str) -> Option<String> {
    if val.starts_with('{') && val.ends_with('}') {
        for part in split_flow(&val[1..val.len() - 1]) {
            if let Some((k, v)) = part.split_once('=')
                && matches!(k.trim(), "strictly" | "require" | "prefer")
            {
                return Some(unquote(v.trim()));
            }
        }
        return None;
    }
    let s = unquote(val);
    (!s.is_empty()).then_some(s)
}

fn normalize_catalog_alias(alias: &str) -> String {
    alias.replace(['-', '_'], ".")
}

// ---------------------------------------------------------------------------
// Minimal indentation-aware YAML parser for Amper manifests
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum YamlVal {
    Str(String),
    Seq(Vec<YamlVal>),
    Map(Vec<(String, YamlVal)>),
}

impl YamlVal {
    fn get(&self, key: &str) -> Option<&YamlVal> {
        let YamlVal::Map(entries) = self else {
            return None;
        };
        entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            YamlVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn scalar(&self, key: &str) -> Option<&str> {
        self.get(key)?.as_str()
    }

    fn string_list(&self, key: &str) -> Vec<String> {
        match self.get(key) {
            Some(YamlVal::Seq(items)) => items
                .iter()
                .filter_map(|i| i.as_str().map(str::to_owned))
                .collect(),
            Some(YamlVal::Str(s)) => vec![s.clone()],
            _ => Vec::new(),
        }
    }
}

struct YamlLine {
    indent: usize,
    text: String,
}

fn parse_yaml(src: &str) -> YamlVal {
    let mut lines = Vec::new();
    for raw in src.lines() {
        let cleaned = strip_yaml_comment(raw);
        let trimmed = cleaned.trim_end();
        if trimmed.trim().is_empty() || trimmed.trim() == "---" {
            continue;
        }
        let indent = trimmed.bytes().take_while(|b| *b == b' ').count();
        lines.push(YamlLine {
            indent,
            text: trimmed[indent..].to_owned(),
        });
    }
    let mut idx = 0;
    parse_block(&lines, &mut idx, 0)
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\'' && !in_double {
            in_single = !in_single;
        } else if b == b'"' && !in_single {
            in_double = !in_double;
        } else if b == b'#' && !in_single && !in_double && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return &line[..i];
        }
    }
    line
}

fn parse_block(lines: &[YamlLine], idx: &mut usize, min_indent: usize) -> YamlVal {
    let Some(first) = lines.get(*idx) else {
        return YamlVal::Map(Vec::new());
    };
    if first.indent < min_indent {
        return YamlVal::Map(Vec::new());
    }
    let block_indent = first.indent;
    if is_seq_line(&first.text) {
        let mut items = Vec::new();
        while let Some(line) = lines.get(*idx) {
            if line.indent < block_indent || (line.indent == block_indent && !is_seq_line(&line.text))
            {
                break;
            }
            if line.indent > block_indent {
                *idx += 1;
                continue;
            }
            let rest = line.text[1..].trim_start();
            *idx += 1;
            if rest.is_empty() {
                if lines.get(*idx).is_some_and(|n| n.indent > block_indent) {
                    items.push(parse_block(lines, idx, block_indent + 1));
                }
            } else if let Some((k, v)) = split_yaml_kv(rest) {
                let mut entries = Vec::new();
                let val = if v.is_empty() {
                    if lines.get(*idx).is_some_and(|n| n.indent > block_indent) {
                        parse_block(lines, idx, block_indent + 1)
                    } else {
                        YamlVal::Str(String::new())
                    }
                } else {
                    parse_inline_value(v)
                };
                entries.push((unquote(k), val));
                while let Some(next) = lines.get(*idx) {
                    if next.indent <= block_indent || is_seq_line(&next.text) {
                        break;
                    }
                    let nested_indent = next.indent;
                    if let Some((nk, nv)) = split_yaml_kv(&next.text) {
                        *idx += 1;
                        let nval = if nv.is_empty() {
                            if lines.get(*idx).is_some_and(|nn| nn.indent > nested_indent) {
                                parse_block(lines, idx, nested_indent + 1)
                            } else {
                                YamlVal::Str(String::new())
                            }
                        } else {
                            parse_inline_value(nv)
                        };
                        entries.push((unquote(nk), nval));
                    } else {
                        break;
                    }
                }
                items.push(YamlVal::Map(entries));
            } else {
                items.push(parse_inline_value(rest));
            }
        }
        YamlVal::Seq(items)
    } else {
        let mut entries = Vec::new();
        while let Some(line) = lines.get(*idx) {
            if line.indent < block_indent {
                break;
            }
            if line.indent > block_indent {
                *idx += 1;
                continue;
            }
            if is_seq_line(&line.text) {
                break;
            }
            if let Some((k, v)) = split_yaml_kv(&line.text) {
                *idx += 1;
                let val = if v.is_empty() {
                    if lines.get(*idx).is_some_and(|n| n.indent > block_indent) {
                        parse_block(lines, idx, block_indent + 1)
                    } else {
                        YamlVal::Str(String::new())
                    }
                } else {
                    parse_inline_value(v)
                };
                entries.push((unquote(k), val));
            } else {
                *idx += 1;
            }
        }
        YamlVal::Map(entries)
    }
}

fn is_seq_line(text: &str) -> bool {
    text == "-" || text.starts_with("- ") || text.starts_with("-\t")
}

fn split_yaml_kv(text: &str) -> Option<(&str, &str)> {
    let bytes = text.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\'' && !in_double {
            in_single = !in_single;
        } else if b == b'"' && !in_single {
            in_double = !in_double;
        } else if b == b':' && !in_single && !in_double {
            let at_end = i + 1 == bytes.len();
            let followed_by_ws = !at_end && bytes[i + 1].is_ascii_whitespace();
            if at_end || followed_by_ws {
                return Some((text[..i].trim(), text[i + 1..].trim()));
            }
        }
    }
    None
}

fn parse_inline_value(v: &str) -> YamlVal {
    let v = v.trim();
    if let Some(inner) = v.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let items = split_flow(inner)
            .into_iter()
            .filter(|s| !s.is_empty())
            .map(parse_inline_value)
            .collect();
        return YamlVal::Seq(items);
    }
    if let Some(inner) = v.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        let mut map = Vec::new();
        for part in split_flow(inner) {
            if let Some((k, val)) = split_yaml_kv(part) {
                map.push((unquote(k), parse_inline_value(val)));
            }
        }
        return YamlVal::Map(map);
    }
    YamlVal::Str(unquote(v))
}

fn split_flow(inner: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    for (i, b) in inner.bytes().enumerate() {
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'[' | b'{' if !in_single && !in_double => depth += 1,
            b']' | b'}' if !in_single && !in_double => depth = depth.saturating_sub(1),
            b',' if depth == 0 && !in_single && !in_double => {
                out.push(inner[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(inner[start..].trim());
    out
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\''))) {
        s[1..s.len() - 1].to_owned()
    } else {
        s.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jdk::test_jdks::scratch;

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn reads_amper_multiplatform_and_jvm_modules_templates_and_catalog() {
        let dir = scratch("amper-kt");
        let cache = dir.join(".amper/.m2.cache");
        write(
            &cache,
            "org/jetbrains/kotlin/kotlin-stdlib/2.1.20/kotlin-stdlib-2.1.20.jar",
            "",
        );
        write(
            &cache,
            "org/jetbrains/kotlinx/kotlinx-coroutines-core/1.9.0/kotlinx-coroutines-core-1.9.0.jar",
            "",
        );

        write(
            &dir,
            "gradle/libs.versions.toml",
            r#"
[versions]
coroutines = "1.9.0"

[libraries]
kotlinx-coroutines = { module = "org.jetbrains.kotlinx:kotlinx-coroutines-core", version.ref = "coroutines" }
"#,
        );
        write(
            &dir,
            "common.module-template.yaml",
            "settings:\n  jvm:\n    release: 21\n  kotlin:\n    version: 2.1.20\n    languageVersion: '2.1'\n    allWarningsAsErrors: true\n",
        );
        write(&dir, "project.yaml", "modules:\n  - shared\n  - app\n");
        write(
            &dir,
            "shared/module.yaml",
            r#"
product:
  type: lib
  platforms: [jvm, js]
apply:
  - ../common.module-template.yaml
dependencies:
  - $libs.kotlinx.coroutines: exported
"#,
        );
        write(&dir, "shared/src/Common.kt", "package shared\nexpect fun name(): String\n");
        write(&dir, "shared/src@jvm/Jvm.kt", "package shared\nactual fun name() = \"jvm\"\n");
        write(&dir, "shared/src@js/Js.kt", "package shared\nactual fun name() = \"js\"\n");
        write(
            &dir,
            "app/module.yaml",
            r#"
product: jvm/app
apply:
  - ../common.module-template.yaml
dependencies:
  - ../shared
  - org.missing:absent:1.0.0
"#,
        );
        write(&dir, "app/src/Main.kt", "package app\nfun main() {}\n");
        write(&dir, "app/test/MainTest.kt", "package app\nclass MainTest\n");

        let repo = LocalRepository {
            extra_maven: vec![cache],
            ..LocalRepository::default()
        };
        let model = read_with_repository(&dir, &repo);
        assert_eq!(model.origin, ModelOrigin::Amper);
        assert_eq!(model.modules.len(), 2);

        let common_id = model.source_set_of(&dir.join("shared/src/Common.kt")).unwrap();
        let jvm_id = model.source_set_of(&dir.join("shared/src@jvm/Jvm.kt")).unwrap();
        let js_id = model.source_set_of(&dir.join("shared/src@js/Js.kt")).unwrap();
        assert_eq!(model.source_set(common_id).name, "commonMain");
        assert_eq!(model.source_set(jvm_id).name, "jvmMain");
        assert_eq!(model.source_set(jvm_id).platform, Platform::Jvm);
        assert!(model.source_set(jvm_id).dependencies.contains(&common_id));
        assert_eq!(model.source_set(js_id).platform, Platform::NotJvm);
        assert_eq!(model.source_set(common_id).compiler.jdk_release, Some(21));
        assert!(model.source_set(common_id).compiler.warnings_as_errors);
        assert!(
            model
                .source_set(common_id)
                .libraries
                .iter()
                .any(|l| l.jar.ends_with("kotlinx-coroutines-core-1.9.0.jar"))
        );
        assert!(
            model
                .source_set(common_id)
                .libraries
                .iter()
                .any(|l| l.jar.ends_with("kotlin-stdlib-2.1.20.jar"))
        );

        let app_main = model.source_set_of(&dir.join("app/src/Main.kt")).unwrap();
        let app_test = model.source_set_of(&dir.join("app/test/MainTest.kt")).unwrap();
        assert!(model.source_set(app_main).dependencies.contains(&common_id));
        assert!(model.source_set(app_main).dependencies.contains(&jvm_id));
        assert!(model.source_set(app_test).dependencies.contains(&app_main));
        assert_eq!(model.source_set(app_main).classpath, Classpath::Partial);
        assert!(
            model
                .source_set(app_main)
                .unresolved
                .iter()
                .any(|u| u.contains("org.missing:absent"))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

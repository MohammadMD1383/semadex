//! semadex: Bazel project importer for Java (`MODULE.bazel`, `WORKSPACE`, `BUILD(.bazel)`,
//! `maven_install.json`). Reads targets, source roots, module dependencies, language levels,
//! local `java_import` jars, `bazel-bin` outputs, and Maven coordinates from local caches.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use base_db::{
    Dependency, DependencyTarget, ModuleData, ProjectGraph, Scope, SourceRoot, SourceRootKind,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::local_repo::{self, Coord, LocalRepo};
use crate::UnresolvedDep;

pub(crate) struct BazelImport {
    pub(crate) graph: ProjectGraph,
    pub(crate) build_files: Vec<PathBuf>,
    pub(crate) unresolved: Vec<UnresolvedDep>,
    pub(crate) messages: Vec<String>,
}

/// Whether `dir` is the root of a Bazel workspace.
pub(crate) fn is_bazel_root(dir: &Path) -> bool {
    dir.join("MODULE.bazel").is_file()
        || dir.join("WORKSPACE.bazel").is_file()
        || dir.join("WORKSPACE").is_file()
}

pub(crate) fn import(root: &Path) -> BazelImport {
    import_with_repo(root, &LocalRepo::user())
}

pub(crate) fn import_with_repo(root: &Path, base_repo: &LocalRepo) -> BazelImport {
    let mut repo = base_repo.clone();
    let mut build_files = Vec::new();
    let messages = Vec::new();

    // Workspace root files & `.bazelrc`
    let mut workspace_files = Vec::new();
    for name in ["MODULE.bazel", "WORKSPACE.bazel", "WORKSPACE", ".bazelrc"] {
        let p = root.join(name);
        if p.is_file() {
            build_files.push(p.clone());
            workspace_files.push(p);
        }
    }

    let bazelrc_release = read_bazelrc_java_version(root);
    let ignores = read_bazelignore(root);

    // Discover Bazel external repo directories (from `bazel-<name>/external` or `bazel-bin`)
    let bazel_external_dirs = discover_bazel_external_dirs(root);
    repo.extra_jar_dirs.extend(bazel_external_dirs.iter().cloned());

    // Collect Maven coordinate mappings from MODULE.bazel, WORKSPACE, and maven_install.json
    let mut maven_index = MavenIndex::default();
    let mut lock_files = Vec::new();
    for wf in &workspace_files {
        if wf.file_name().is_some_and(|n| n == ".bazelrc") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(wf) {
            maven_index.ingest_starlark(&text, root, &mut lock_files);
        }
    }
    let default_lock = root.join("maven_install.json");
    if default_lock.is_file() && !lock_files.contains(&default_lock) {
        lock_files.push(default_lock);
    }
    for lf in lock_files {
        if lf.is_file() {
            build_files.push(lf.clone());
            if let Ok(text) = std::fs::read_to_string(&lf) {
                maven_index.ingest_lockfile(&text);
            }
        }
    }

    // Walk workspace for BUILD / BUILD.bazel files
    let mut packages: Vec<BazelPackage> = Vec::new();
    let mut import_targets: FxHashMap<String, ImportTarget> = FxHashMap::default();
    let mut all_build_paths = Vec::new();
    collect_build_files(root, root, &ignores, &mut all_build_paths);
    all_build_paths.sort();

    for build_path in all_build_paths {
        build_files.push(build_path.clone());
        let Some(pkg_dir) = build_path.parent() else {
            continue;
        };
        let pkg_rel = pkg_dir
            .strip_prefix(root)
            .ok()
            .map(slash_path)
            .unwrap_or_default();
        let Ok(text) = std::fs::read_to_string(&build_path) else {
            continue;
        };
        let calls = parse_starlark_calls(&text);
        let mut pkg = BazelPackage {
            rel: pkg_rel.clone(),
            dir: pkg_dir.to_path_buf(),
            targets: Vec::new(),
        };
        for call in calls {
            let rule = call.func.rsplit('.').next().unwrap_or(&call.func);
            let Some(name) = call.string_arg("name") else {
                continue;
            };
            let label = format!("//{pkg_rel}:{name}");
            if is_import_rule(rule) {
                let mut jars = Vec::new();
                for j in call.eval_string_list("jars", pkg_dir) {
                    let p = resolve_file_in_pkg(root, pkg_dir, &j);
                    if p.is_file() {
                        jars.push(p);
                    }
                }
                let srcjar = call
                    .string_arg("srcjar")
                    .map(|s| resolve_file_in_pkg(root, pkg_dir, &s))
                    .filter(|p| p.is_file());
                let deps = normalize_labels(&pkg_rel, call.eval_string_list("deps", pkg_dir));
                let exports = normalize_labels(&pkg_rel, call.eval_string_list("exports", pkg_dir));
                import_targets.insert(
                    label,
                    ImportTarget {
                        jars,
                        srcjar,
                        deps,
                        exports,
                    },
                );
                continue;
            }
            let Some(is_test) = classify_jvm_rule(rule) else {
                continue;
            };
            let srcs = call.eval_string_list("srcs", pkg_dir);
            let mut deps = normalize_labels(&pkg_rel, call.eval_string_list("deps", pkg_dir));
            deps.extend(normalize_labels(
                &pkg_rel,
                call.eval_string_list("exports", pkg_dir),
            ));
            deps.extend(normalize_labels(
                &pkg_rel,
                call.eval_string_list("associates", pkg_dir),
            ));
            let runtime_deps =
                normalize_labels(&pkg_rel, call.eval_string_list("runtime_deps", pkg_dir));
            let javacopts = call.eval_string_list("javacopts", pkg_dir);
            let release = parse_javacopts_release(&javacopts);
            pkg.targets.push(JvmTarget {
                name,
                label,
                is_test,
                srcs,
                deps,
                runtime_deps,
                release,
            });
        }
        if !pkg.targets.is_empty() {
            packages.push(pkg);
        }
    }

    let mut graph = ProjectGraph::default();
    let mut unresolved = Vec::new();

    // Map every target label (and shorthand `//pkg` -> `//pkg:<pkg_name>`) to its ModuleId
    let mut label_to_module: FxHashMap<String, base_db::ModuleId> = FxHashMap::default();
    let mut pkg_raw_deps: Vec<(Vec<String>, Vec<String>, Vec<String>)> = Vec::new();

    for pkg in &packages {
        let mod_id = base_db::ModuleId(graph.modules.len() as u32);
        let mut main_roots: BTreeSet<PathBuf> = BTreeSet::new();
        let mut test_roots: BTreeSet<PathBuf> = BTreeSet::new();
        let mut compile_deps = Vec::new();
        let mut test_deps = Vec::new();
        let mut runtime_deps = Vec::new();
        let mut main_level: Option<u32> = bazelrc_release;
        let mut test_level: Option<u32> = bazelrc_release;

        let pkg_short = pkg.rel.rsplit('/').next().unwrap_or("");
        for target in &pkg.targets {
            label_to_module.insert(target.label.clone(), mod_id);
            if target.name == pkg_short && !pkg.rel.is_empty() {
                label_to_module.insert(format!("//{}", pkg.rel), mod_id);
            }
            let roots = infer_source_roots(root, &pkg.dir, &target.srcs);
            if target.is_test {
                test_roots.extend(roots);
                test_deps.extend(target.deps.iter().cloned());
                test_level = test_level.max(target.release);
            } else {
                main_roots.extend(roots);
                compile_deps.extend(target.deps.iter().cloned());
                runtime_deps.extend(target.runtime_deps.iter().cloned());
                main_level = main_level.max(target.release);
            }
        }

        // If test targets share the exact same root directory as main targets (flat Bazel package),
        // promote test deps to compile scope so test files in that root see test libraries too.
        let shared_root = test_roots.iter().any(|r| main_roots.contains(r));
        if shared_root {
            compile_deps.append(&mut test_deps);
            for r in test_roots.clone() {
                if main_roots.contains(&r) {
                    test_roots.remove(&r);
                }
            }
        }

        let mut source_roots: Vec<SourceRoot> = main_roots
            .into_iter()
            .map(|path| SourceRoot {
                path,
                kind: SourceRootKind::Main,
            })
            .chain(test_roots.into_iter().map(|path| SourceRoot {
                path,
                kind: SourceRootKind::Test,
            }))
            .collect();
        if source_roots.is_empty() {
            source_roots.push(SourceRoot {
                path: pkg.dir.clone(),
                kind: SourceRootKind::Main,
            });
        }

        let mod_name = if pkg.rel.is_empty() {
            root.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "root".to_owned())
        } else {
            format!("//{}", pkg.rel)
        };

        let mut output_dirs = Vec::new();
        let bazel_bin_pkg = if pkg.rel.is_empty() {
            root.join("bazel-bin")
        } else {
            root.join("bazel-bin").join(&pkg.rel)
        };
        if bazel_bin_pkg.is_dir() {
            output_dirs.push(SourceRoot {
                path: bazel_bin_pkg,
                kind: SourceRootKind::Main,
            });
        }

        graph.modules.push(ModuleData {
            name: mod_name,
            root: pkg.dir.clone(),
            source_roots,
            compilations: Default::default(),
            language_level: main_level,
            api_release: main_level,
            test_language_level: test_level.filter(|t| Some(*t) != main_level),
            preview: false,
            dependencies: Vec::new(),
            output_dirs,
            encoding: None,
            replaced_jars: Vec::new(),
            transitive_dependencies: false,
        });
        pkg_raw_deps.push((compile_deps, test_deps, runtime_deps));
    }

    // Resolve dependencies for each module
    for (idx, (compile_deps, test_deps, runtime_deps)) in pkg_raw_deps.into_iter().enumerate() {
        let mod_id = base_db::ModuleId(idx as u32);
        let mut module_deps: Vec<Dependency> = Vec::new();
        let mut seen_labels: FxHashSet<(String, Scope)> = FxHashSet::default();

        for (raw_list, scope) in [
            (compile_deps, Scope::Compile),
            (test_deps, Scope::Test),
            (runtime_deps, Scope::Runtime),
        ] {
            let mut wanted_coords: Vec<Coord> = Vec::new();
            let mut work: Vec<String> = raw_list;
            let mut visited_imports: FxHashSet<String> = FxHashSet::default();
            while let Some(label) = work.pop() {
                if !seen_labels.insert((label.clone(), scope)) {
                    continue;
                }
                if let Some(&target_mod) = label_to_module.get(&label) {
                    if target_mod != mod_id {
                        push_dep(
                            &mut module_deps,
                            DependencyTarget::Module(target_mod),
                            scope,
                        );
                    }
                    continue;
                }
                if let Some(imp) = import_targets.get(&label) {
                    if visited_imports.insert(label.clone()) {
                        for jar in &imp.jars {
                            let id = local_repo::intern_library(
                                &mut graph,
                                base_db::LibraryData {
                                    name: jar
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_default(),
                                    jar: jar.clone(),
                                    sources: imp
                                        .srcjar
                                        .clone()
                                        .or_else(|| crate::sources::local_sources(jar)),
                                },
                            );
                            push_dep(&mut module_deps, DependencyTarget::Library(id), scope);
                        }
                        work.extend(imp.exports.iter().cloned());
                        work.extend(imp.deps.iter().cloned());
                    }
                    continue;
                }
                if label.starts_with('@') {
                    // External repository dependency (`@maven//:com_google_guava_guava`, etc.)
                    if let Some(coords) = maven_index.coords_for_label(&label) {
                        for c in coords {
                            wanted_coords.push(c.clone());
                        }
                    } else if let Some(jars) = find_external_jars(root, &bazel_external_dirs, &label)
                    {
                        for jar in jars {
                            let id = local_repo::intern_jar(&mut graph, jar);
                            push_dep(&mut module_deps, DependencyTarget::Library(id), scope);
                        }
                    } else {
                        let (group, artifact) = split_external_label(&label);
                        unresolved.push(UnresolvedDep {
                            module: mod_id,
                            group,
                            artifact,
                            scope,
                        });
                    }
                    continue;
                }
                if let Some(rest) = label.strip_prefix("//") {
                    // Local non-source target (e.g. proto or genrule) — look in `bazel-bin`
                    if let Some(jar) = find_bazel_bin_jar(root, rest) {
                        let id = local_repo::intern_jar(&mut graph, jar);
                        push_dep(&mut module_deps, DependencyTarget::Library(id), scope);
                    } else {
                        unresolved.push(UnresolvedDep {
                            module: mod_id,
                            group: "bazel".to_owned(),
                            artifact: label,
                            scope,
                        });
                    }
                }
            }
            if !wanted_coords.is_empty() {
                let resolved = repo.resolve(wanted_coords);
                for lib in resolved.libraries {
                    let id = local_repo::intern_library(&mut graph, lib);
                    push_dep(&mut module_deps, DependencyTarget::Library(id), scope);
                }
                for (group, artifact) in resolved.missing {
                    unresolved.push(UnresolvedDep {
                        module: mod_id,
                        group,
                        artifact,
                        scope,
                    });
                }
            }
        }
        graph.modules[idx].dependencies = module_deps;
    }

    let all_ids: Vec<base_db::ModuleId> = (0..graph.modules.len())
        .map(|i| base_db::ModuleId(i as u32))
        .collect();
    crate::inherit_module_dependencies(&mut graph.modules, &all_ids);

    build_files.sort();
    build_files.dedup();
    BazelImport {
        graph,
        build_files,
        unresolved,
        messages,
    }
}

fn push_dep(deps: &mut Vec<Dependency>, target: DependencyTarget, scope: Scope) {
    if let Some(existing) = deps.iter_mut().find(|d| d.target == target) {
        if crate::maven::scope_rank(scope) > crate::maven::scope_rank(existing.scope) {
            existing.scope = scope;
        }
    } else {
        deps.push(Dependency { target, scope });
    }
}

struct BazelPackage {
    rel: String,
    dir: PathBuf,
    targets: Vec<JvmTarget>,
}

struct JvmTarget {
    name: String,
    label: String,
    is_test: bool,
    srcs: Vec<String>,
    deps: Vec<String>,
    runtime_deps: Vec<String>,
    release: Option<u32>,
}

struct ImportTarget {
    jars: Vec<PathBuf>,
    srcjar: Option<PathBuf>,
    deps: Vec<String>,
    exports: Vec<String>,
}

fn classify_jvm_rule(rule: &str) -> Option<bool> {
    match rule {
        "java_library"
        | "java_binary"
        | "java_plugin"
        | "android_library"
        | "android_binary"
        | "kt_jvm_library"
        | "kt_jvm_binary"
        | "kt_android_library"
        | "kotlin_library" => Some(false),
        "java_test"
        | "java_test_suite"
        | "android_local_test"
        | "android_instrumentation_test"
        | "kt_jvm_test"
        | "kt_android_local_test" => Some(true),
        _ => None,
    }
}

fn is_import_rule(rule: &str) -> bool {
    matches!(rule, "java_import" | "kt_jvm_import" | "jvm_import")
}

fn slash_path(p: &Path) -> String {
    p.components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("/")
}

fn normalize_labels(pkg_rel: &str, labels: Vec<String>) -> Vec<String> {
    labels
        .into_iter()
        .filter_map(|raw| normalize_label(pkg_rel, &raw))
        .collect()
}

fn normalize_label(pkg_rel: &str, raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(target) = raw.strip_prefix(':') {
        return Some(format!("//{pkg_rel}:{target}"));
    }
    if let Some(rest) = raw.strip_prefix("@//") {
        return normalize_label(pkg_rel, &format!("//{rest}"));
    }
    if raw.starts_with('@') {
        return Some(raw.to_owned());
    }
    if let Some(rest) = raw.strip_prefix("//") {
        if rest.contains(':') {
            return Some(raw.to_owned());
        }
        let target = rest.rsplit('/').next().unwrap_or(rest);
        return Some(format!("//{rest}:{target}"));
    }
    Some(format!("//{pkg_rel}:{raw}"))
}

fn resolve_file_in_pkg(root: &Path, pkg_dir: &Path, entry: &str) -> PathBuf {
    let entry = entry.trim().trim_start_matches(':');
    if let Some(rest) = entry.strip_prefix("//") {
        let rel = rest.replace(':', "/");
        return root.join(rel.trim_start_matches('/'));
    }
    pkg_dir.join(entry)
}

fn infer_source_roots(root: &Path, pkg_dir: &Path, srcs: &[String]) -> BTreeSet<PathBuf> {
    let mut roots = BTreeSet::new();
    for src in srcs {
        let p = resolve_file_in_pkg(root, pkg_dir, src);
        let ext = p.extension().and_then(|e| e.to_str());
        if !matches!(ext, Some("java" | "kt")) {
            continue;
        }
        if p.is_file() {
            roots.insert(local_repo::source_root_for_file(&p, pkg_dir));
        } else {
            // Guess conventional prefix if file isn't created yet
            for prefix in [
                "src/main/java",
                "src/main/kotlin",
                "src/test/java",
                "src/test/kotlin",
                "java",
                "javatests",
                "kotlin",
                "src",
            ] {
                if src.starts_with(&format!("{prefix}/")) {
                    let cand = pkg_dir.join(prefix);
                    if cand.is_dir() {
                        roots.insert(cand);
                    }
                    break;
                }
            }
        }
    }
    roots
}

fn read_bazelignore(root: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(root.join(".bazelignore")) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.trim_matches('/').to_owned())
        .collect()
}

fn read_bazelrc_java_version(root: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(root.join(".bazelrc")).ok()?;
    let mut version = None;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        for tok in line.split_whitespace() {
            if let Some(v) = tok
                .strip_prefix("--java_language_version=")
                .or_else(|| tok.strip_prefix("--javacopt=--release="))
                .or_else(|| tok.strip_prefix("--javacopt=-source="))
            {
                if let Some(parsed) = local_repo::parse_java_release(v) {
                    version = version.max(Some(parsed));
                }
            }
        }
    }
    version
}

fn parse_javacopts_release(opts: &[String]) -> Option<u32> {
    let mut i = 0;
    let mut best = None;
    while i < opts.len() {
        let tok = opts[i].trim();
        if let Some(v) = tok
            .strip_prefix("--release=")
            .or_else(|| tok.strip_prefix("-source="))
            .or_else(|| tok.strip_prefix("-target="))
        {
            best = best.max(local_repo::parse_java_release(v));
        } else if matches!(tok, "--release" | "-source" | "-target") {
            if let Some(next) = opts.get(i + 1) {
                best = best.max(local_repo::parse_java_release(next));
                i += 1;
            }
        }
        i += 1;
    }
    best
}

fn collect_build_files(root: &Path, dir: &Path, ignores: &[String], out: &mut Vec<PathBuf>) {
    for name in ["BUILD.bazel", "BUILD"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            out.push(candidate);
            break;
        }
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
        let name_str = name.to_string_lossy();
        let path = entry.path();
        if name_str.starts_with('.')
            || matches!(
                name_str.as_ref(),
                "bazel-bin" | "bazel-out" | "bazel-testlogs" | "target" | "build" | "node_modules" | "out"
            )
            || (dir == root && name_str.starts_with("bazel-") && path.join("external").is_dir())
        {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(root) {
            let rel_s = slash_path(rel);
            if ignores
                .iter()
                .any(|ig| rel_s == *ig || rel_s.starts_with(&format!("{ig}/")))
            {
                continue;
            }
        }
        collect_build_files(root, &path, ignores, out);
    }
}

fn discover_bazel_external_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return dirs;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("bazel-")
            || matches!(name_str.as_ref(), "bazel-bin" | "bazel-out" | "bazel-testlogs")
        {
            continue;
        }
        let ext = entry.path().join("external");
        if ext.is_dir() {
            dirs.push(ext);
        }
    }
    dirs
}

fn find_bazel_bin_jar(root: &Path, label_rest: &str) -> Option<PathBuf> {
    let (pkg, target) = label_rest.split_once(':')?;
    let dir = if pkg.is_empty() {
        root.join("bazel-bin")
    } else {
        root.join("bazel-bin").join(pkg)
    };
    for name in [
        format!("lib{target}.jar"),
        format!("{target}.jar"),
        format!("lib{target}-hjar.jar"),
    ] {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn find_external_jars(root: &Path, ext_dirs: &[PathBuf], label: &str) -> Option<Vec<PathBuf>> {
    let rest = label.trim_start_matches('@');
    let (repo_name, target_part) = rest.split_once("//")?;
    let target_name = target_part.rsplit(':').next().unwrap_or(target_part);
    let mut found = Vec::new();
    let search_roots: Vec<PathBuf> = ext_dirs
        .iter()
        .cloned()
        .chain(std::iter::once(root.join("bazel-bin/external")))
        .collect();
    for ext in search_roots {
        let Ok(entries) = std::fs::read_dir(&ext) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let ns = name.to_string_lossy();
            let repo_matches = ns == repo_name
                || ns.ends_with(&format!("+{repo_name}"))
                || ns.ends_with(&format!("~{repo_name}"));
            if !repo_matches {
                continue;
            }
            let repo_dir = entry.path();
            for cand in [
                repo_dir.join(format!("{target_name}.jar")),
                repo_dir.join("jar").join(format!("{target_name}.jar")),
            ] {
                if cand.is_file() {
                    found.push(cand);
                }
            }
            if found.is_empty() && repo_dir.join("jar").is_dir() {
                if let Ok(jars) = std::fs::read_dir(repo_dir.join("jar")) {
                    for j in jars.flatten() {
                        let p = j.path();
                        if p.extension().is_some_and(|e| e == "jar")
                            && !p
                                .file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.ends_with("-sources.jar"))
                        {
                            found.push(p);
                        }
                    }
                }
            }
        }
    }
    (!found.is_empty()).then_some(found)
}

fn split_external_label(label: &str) -> (String, String) {
    let trimmed = label.trim_start_matches('@');
    if let Some((repo, rest)) = trimmed.split_once("//") {
        let target = rest.trim_start_matches(':');
        return (format!("@{repo}"), target.to_owned());
    }
    ("bazel".to_owned(), label.to_owned())
}

// ---------------------------------------------------------------------------
// Maven index (`MODULE.bazel` / `WORKSPACE` / `maven_install.json`)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MavenIndex {
    /// `(repo_name, bazel_sanitized_target)` -> direct Coord + known transitive Coords
    by_label: FxHashMap<(String, String), Vec<Coord>>,
    /// Sanitized key -> Coord (fallback across repo names)
    by_target: FxHashMap<String, Vec<Coord>>,
}

impl MavenIndex {
    fn ingest_starlark(&mut self, text: &str, root: &Path, lock_files: &mut Vec<PathBuf>) {
        let calls = parse_starlark_calls(text);
        for call in calls {
            let func = call.func.as_str();
            if func == "maven.install" || func == "maven_install" {
                let repo = call.string_arg("name").unwrap_or_else(|| "maven".to_owned());
                for art in call.eval_string_list("artifacts", root) {
                    if let Some(coord) = Coord::parse(&art) {
                        self.register(&repo, coord, Vec::new());
                    }
                }
                for key in ["lock_file", "maven_install_json"] {
                    if let Some(lf) = call.string_arg(key) {
                        let p = resolve_file_in_pkg(root, root, &lf);
                        if p.is_file() && !lock_files.contains(&p) {
                            lock_files.push(p);
                        }
                    }
                }
            } else if func == "maven.artifact" {
                let repo = call.string_arg("name").unwrap_or_else(|| "maven".to_owned());
                if let (Some(g), Some(a), Some(v)) = (
                    call.string_arg("group"),
                    call.string_arg("artifact"),
                    call.string_arg("version"),
                ) {
                    self.register(&repo, Coord::new(g, a, v), Vec::new());
                }
            } else if func == "jvm_maven_import_external" {
                if let (Some(name), Some(art)) =
                    (call.string_arg("name"), call.string_arg("artifact"))
                {
                    if let Some(coord) = Coord::parse(&art) {
                        self.by_label
                            .insert((name.clone(), name.clone()), vec![coord.clone()]);
                        self.by_label
                            .insert((name, "jar".to_owned()), vec![coord]);
                    }
                }
            }
        }
    }

    fn ingest_lockfile(&mut self, text: &str) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
            return;
        };
        // v2 format: `{ "artifacts": { "g:a": { "version": "1.0" } }, "dependencies": { "g:a": ["g2:a2"] } }`
        if let Some(artifacts) = v.get("artifacts").and_then(|a| a.as_object()) {
            let mut coords_by_ga: FxHashMap<String, Coord> = FxHashMap::default();
            for (ga, info) in artifacts {
                let Some((g, a)) = ga.split_once(':') else {
                    continue;
                };
                let Some(ver) = info.get("version").and_then(|x| x.as_str()) else {
                    continue;
                };
                coords_by_ga.insert(ga.clone(), Coord::new(g, a, ver));
            }
            let dep_map = v.get("dependencies").and_then(|d| d.as_object());
            for (ga, coord) in &coords_by_ga {
                let mut trans = Vec::new();
                if let Some(dm) = dep_map {
                    if let Some(arr) = dm.get(ga).and_then(|x| x.as_array()) {
                        for item in arr.iter().filter_map(|x| x.as_str()) {
                            if let Some(tc) = coords_by_ga.get(item) {
                                trans.push(tc.clone());
                            }
                        }
                    }
                }
                self.register("maven", coord.clone(), trans);
            }
            return;
        }
        // v1 format: `{ "dependency_tree": { "dependencies": [ { "coord": "g:a:v", "dependencies": ["g2:a2:v2"] } ] } }`
        if let Some(deps) = v
            .get("dependency_tree")
            .and_then(|t| t.get("dependencies"))
            .and_then(|d| d.as_array())
        {
            for dep in deps {
                let Some(coord_str) = dep.get("coord").and_then(|c| c.as_str()) else {
                    continue;
                };
                let Some(coord) = Coord::parse(coord_str) else {
                    continue;
                };
                let trans: Vec<Coord> = dep
                    .get("dependencies")
                    .and_then(|d| d.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|x| x.as_str().and_then(Coord::parse))
                    .collect();
                self.register("maven", coord, trans);
            }
        }
    }

    fn register(&mut self, repo: &str, coord: Coord, mut trans: Vec<Coord>) {
        let target = bazel_maven_target(&coord.group, &coord.artifact);
        let mut all = vec![coord];
        all.append(&mut trans);
        self.by_label
            .insert((repo.to_owned(), target.clone()), all.clone());
        self.by_target.entry(target).or_insert(all);
    }

    fn coords_for_label(&self, label: &str) -> Option<&[Coord]> {
        let rest = label.trim_start_matches('@');
        let (repo, target_part) = rest.split_once("//")?;
        let target = target_part.rsplit(':').next().unwrap_or(target_part);
        let target = if target.is_empty() { repo } else { target };
        self.by_label
            .get(&(repo.to_owned(), target.to_owned()))
            .or_else(|| self.by_target.get(target))
            .map(Vec::as_slice)
    }
}

pub(crate) fn bazel_maven_target(group: &str, artifact: &str) -> String {
    format!("{group}_{artifact}")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

// ---------------------------------------------------------------------------
// Minimal Starlark call & expression parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Expr {
    Str(String),
    List(Vec<Expr>),
    Call {
        func: String,
        pos: Vec<Expr>,
        kw: Vec<(String, Expr)>,
    },
    Ident(String),
    Other,
}

struct StarlarkCall {
    func: String,
    kw: Vec<(String, Expr)>,
    vars: FxHashMap<String, Expr>,
}

impl StarlarkCall {
    fn arg(&self, name: &str) -> Option<&Expr> {
        self.kw.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }

    fn string_arg(&self, name: &str) -> Option<String> {
        match self.eval(self.arg(name)?) {
            Expr::Str(s) => Some(s),
            _ => None,
        }
    }

    fn eval_string_list(&self, name: &str, pkg_dir: &Path) -> Vec<String> {
        let Some(expr) = self.arg(name) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        self.collect_strings(expr, pkg_dir, &mut out, 0);
        out
    }

    fn eval(&self, expr: &Expr) -> Expr {
        match expr {
            Expr::Ident(name) => self
                .vars
                .get(name)
                .cloned()
                .unwrap_or_else(|| Expr::Ident(name.clone())),
            other => other.clone(),
        }
    }

    fn collect_strings(&self, expr: &Expr, pkg_dir: &Path, out: &mut Vec<String>, depth: usize) {
        if depth > 8 {
            return;
        }
        match expr {
            Expr::Str(s) => out.push(s.clone()),
            Expr::Ident(name) => {
                if let Some(val) = self.vars.get(name) {
                    self.collect_strings(val, pkg_dir, out, depth + 1);
                }
            }
            Expr::List(items) => {
                for item in items {
                    self.collect_strings(item, pkg_dir, out, depth + 1);
                }
            }
            Expr::Call { func, pos, kw } => {
                if func == "glob" {
                    let mut includes = Vec::new();
                    if let Some(inc) = pos.first() {
                        self.collect_strings(inc, pkg_dir, &mut includes, depth + 1);
                    } else if let Some((_, inc)) = kw.iter().find(|(k, _)| k == "include") {
                        self.collect_strings(inc, pkg_dir, &mut includes, depth + 1);
                    }
                    let mut excludes = Vec::new();
                    if let Some((_, exc)) = kw.iter().find(|(k, _)| k == "exclude") {
                        self.collect_strings(exc, pkg_dir, &mut excludes, depth + 1);
                    }
                    out.extend(eval_glob(pkg_dir, &includes, &excludes));
                }
            }
            Expr::Other => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Str(String),
    Punct(char),
}

fn lex_starlark(src: &str) -> Vec<Tok> {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Raw/byte string prefix (`r"..."`, `b"..."`)
        if matches!(b, b'r' | b'R' | b'b' | b'B')
            && i + 1 < bytes.len()
            && matches!(bytes[i + 1], b'"' | b'\'')
        {
            let raw = matches!(b, b'r' | b'R');
            i += 1;
            let s = read_starlark_str(src, &mut i, raw);
            out.push(Tok::Str(s));
            continue;
        }
        if matches!(b, b'"' | b'\'') {
            let s = read_starlark_str(src, &mut i, false);
            out.push(Tok::Str(s));
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(Tok::Ident(src[start..i].to_owned()));
            continue;
        }
        if b.is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.') {
                i += 1;
            }
            out.push(Tok::Ident(src[start..i].to_owned()));
            continue;
        }
        out.push(Tok::Punct(b as char));
        i += 1;
    }
    out
}

fn read_starlark_str(src: &str, i: &mut usize, raw: bool) -> String {
    let bytes = src.as_bytes();
    let q = bytes[*i];
    let triple = *i + 2 < bytes.len() && bytes[*i + 1] == q && bytes[*i + 2] == q;
    *i += if triple { 3 } else { 1 };
    let mut s = String::new();
    while *i < bytes.len() {
        if triple {
            if *i + 2 < bytes.len() && bytes[*i] == q && bytes[*i + 1] == q && bytes[*i + 2] == q {
                *i += 3;
                break;
            }
        } else if bytes[*i] == q {
            *i += 1;
            break;
        }
        if !raw && bytes[*i] == b'\\' && *i + 1 < bytes.len() {
            *i += 1;
            match bytes[*i] {
                b'n' => s.push('\n'),
                b't' => s.push('\t'),
                b'r' => s.push('\r'),
                other => s.push(other as char),
            }
            *i += 1;
        } else {
            let ch = src[*i..].chars().next().unwrap_or('\0');
            s.push(ch);
            *i += ch.len_utf8();
        }
    }
    s
}

fn parse_starlark_calls(src: &str) -> Vec<StarlarkCall> {
    let toks = lex_starlark(src);
    let mut p = StarlarkParser {
        toks: &toks,
        i: 0,
        vars: FxHashMap::default(),
    };
    let mut calls = Vec::new();
    while p.i < p.toks.len() {
        // Variable assignment at top level: `IDENT = expr`
        if p.toks.get(p.i + 1) == Some(&Tok::Punct('='))
            && p.toks.get(p.i + 2) != Some(&Tok::Punct('='))
        {
            if let Some(Tok::Ident(name)) = p.toks.get(p.i) {
                let name = name.clone();
                p.i += 2;
                let val = p.parse_expr();
                p.vars.insert(name, val);
                continue;
            }
        }
        // Top-level call: `ident(.ident)* ( ... )`
        let saved = p.i;
        if let Some(Expr::Call { func, kw, .. }) = p.try_parse_call() {
            calls.push(StarlarkCall {
                func,
                kw,
                vars: p.vars.clone(),
            });
            continue;
        }
        p.i = saved + 1;
    }
    calls
}

struct StarlarkParser<'a> {
    toks: &'a [Tok],
    i: usize,
    vars: FxHashMap<String, Expr>,
}

impl StarlarkParser<'_> {
    fn parse_expr(&mut self) -> Expr {
        let mut lhs = self.parse_primary();
        while self.toks.get(self.i) == Some(&Tok::Punct('+')) {
            self.i += 1;
            let rhs = self.parse_primary();
            lhs = match (lhs, rhs) {
                (Expr::List(mut a), Expr::List(b)) => {
                    a.extend(b);
                    Expr::List(a)
                }
                (Expr::Str(mut a), Expr::Str(b)) => {
                    a.push_str(&b);
                    Expr::Str(a)
                }
                (Expr::List(mut a), other) => {
                    a.push(other);
                    Expr::List(a)
                }
                (other, Expr::List(mut b)) => {
                    b.insert(0, other);
                    Expr::List(b)
                }
                (a, _) => a,
            };
        }
        lhs
    }

    fn parse_primary(&mut self) -> Expr {
        match self.toks.get(self.i).cloned() {
            Some(Tok::Str(s)) => {
                self.i += 1;
                Expr::Str(s)
            }
            Some(Tok::Punct('[')) => {
                self.i += 1;
                let mut items = Vec::new();
                while self.i < self.toks.len() && self.toks[self.i] != Tok::Punct(']') {
                    if self.toks[self.i] == Tok::Punct(',') {
                        self.i += 1;
                        continue;
                    }
                    let before = self.i;
                    items.push(self.parse_expr());
                    if self.i == before {
                        self.i += 1;
                    }
                }
                if self.toks.get(self.i) == Some(&Tok::Punct(']')) {
                    self.i += 1;
                }
                Expr::List(items)
            }
            Some(Tok::Punct('(')) => {
                self.i += 1;
                let mut items = Vec::new();
                while self.i < self.toks.len() && self.toks[self.i] != Tok::Punct(')') {
                    if self.toks[self.i] == Tok::Punct(',') {
                        self.i += 1;
                        continue;
                    }
                    let before = self.i;
                    items.push(self.parse_expr());
                    if self.i == before {
                        self.i += 1;
                    }
                }
                if self.toks.get(self.i) == Some(&Tok::Punct(')')) {
                    self.i += 1;
                }
                if items.len() == 1 {
                    items.remove(0)
                } else {
                    Expr::List(items)
                }
            }
            Some(Tok::Punct('{')) => {
                self.skip_balanced('{', '}');
                Expr::Other
            }
            Some(Tok::Ident(_)) => {
                let saved = self.i;
                if let Some(call) = self.try_parse_call() {
                    return call;
                }
                self.i = saved;
                if let Some(Tok::Ident(name)) = self.toks.get(self.i).cloned() {
                    self.i += 1;
                    Expr::Ident(name)
                } else {
                    Expr::Other
                }
            }
            Some(_) => {
                self.i += 1;
                Expr::Other
            }
            None => Expr::Other,
        }
    }

    fn try_parse_call(&mut self) -> Option<Expr> {
        let mut func = match self.toks.get(self.i) {
            Some(Tok::Ident(s)) => s.clone(),
            _ => return None,
        };
        let mut j = self.i + 1;
        while self.toks.get(j) == Some(&Tok::Punct('.')) {
            if let Some(Tok::Ident(seg)) = self.toks.get(j + 1) {
                func.push('.');
                func.push_str(seg);
                j += 2;
            } else {
                return None;
            }
        }
        if self.toks.get(j) != Some(&Tok::Punct('(')) {
            return None;
        }
        self.i = j + 1;
        let mut pos = Vec::new();
        let mut kw = Vec::new();
        while self.i < self.toks.len() && self.toks[self.i] != Tok::Punct(')') {
            if self.toks[self.i] == Tok::Punct(',') {
                self.i += 1;
                continue;
            }
            let is_kw = self.toks.get(self.i + 1) == Some(&Tok::Punct('='))
                && self.toks.get(self.i + 2) != Some(&Tok::Punct('='));
            if is_kw {
                if let Some(Tok::Ident(k)) = self.toks.get(self.i).cloned() {
                    self.i += 2;
                    let v = self.parse_expr();
                    kw.push((k, v));
                    continue;
                }
            }
            let before = self.i;
            pos.push(self.parse_expr());
            if self.i == before {
                self.i += 1;
            }
        }
        if self.toks.get(self.i) == Some(&Tok::Punct(')')) {
            self.i += 1;
        }
        Some(Expr::Call { func, pos, kw })
    }

    fn skip_balanced(&mut self, open: char, close: char) {
        let mut depth = 0usize;
        while self.i < self.toks.len() {
            if self.toks[self.i] == Tok::Punct(open) {
                depth += 1;
            } else if self.toks[self.i] == Tok::Punct(close) {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    self.i += 1;
                    return;
                }
            }
            self.i += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Glob evaluation for Bazel `glob(["src/main/java/**/*.java"], exclude=[...])`
// ---------------------------------------------------------------------------

fn eval_glob(pkg_dir: &Path, includes: &[String], excludes: &[String]) -> Vec<String> {
    if includes.is_empty() {
        return Vec::new();
    }
    let mut files = Vec::new();
    walk_pkg_files(pkg_dir, pkg_dir, &mut files);
    let mut matched = Vec::new();
    for rel in files {
        let inc = includes.iter().any(|pat| glob_matches(pat, &rel));
        let exc = excludes.iter().any(|pat| glob_matches(pat, &rel));
        if inc && !exc {
            matched.push(rel);
        }
    }
    matched.sort();
    matched
}

fn walk_pkg_files(pkg_dir: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        let path = entry.path();
        let name = entry.file_name();
        let ns = name.to_string_lossy();
        if ns.starts_with('.')
            || matches!(ns.as_ref(), "bazel-bin" | "bazel-out" | "bazel-testlogs")
            || (ft.is_dir() && ns.starts_with("bazel-") && path.join("external").is_dir())
        {
            continue;
        }
        if ft.is_dir() {
            // Bazel glob stops at sub-packages (dirs with BUILD / BUILD.bazel)
            if path.join("BUILD").is_file() || path.join("BUILD.bazel").is_file() {
                continue;
            }
            walk_pkg_files(pkg_dir, &path, out);
        } else if ft.is_file() {
            if let Ok(rel) = path.strip_prefix(pkg_dir) {
                out.push(slash_path(rel));
            }
        }
    }
}

pub(crate) fn glob_matches(pattern: &str, path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let path_segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    glob_segs(&pat_segs, &path_segs)
}

fn glob_segs(pat: &[&str], path: &[&str]) -> bool {
    match (pat.first(), path.first()) {
        (None, None) => true,
        (Some(&"**"), _) => {
            glob_segs(&pat[1..], path) || (!path.is_empty() && glob_segs(pat, &path[1..]))
        }
        (Some(p), Some(s)) => seg_matches(p, s) && glob_segs(&pat[1..], &path[1..]),
        _ => false,
    }
}

fn seg_matches(pat: &str, text: &str) -> bool {
    let (p, t) = (pat.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut match_ti) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            match_ti = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ja-bazel-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::canonicalize(&dir).unwrap()
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn imports_bazel_modules_source_roots_local_imports_and_maven_install() {
        let dir = scratch("full");
        let m2 = dir.join(".m2");
        write(
            &m2,
            "com/acme/helper/1.2.0/helper-1.2.0.jar",
            "fake-jar",
        );
        write(
            &m2,
            "com/acme/helper/1.2.0/helper-1.2.0-sources.jar",
            "fake-src",
        );
        write(
            &m2,
            "junit/junit/4.13.2/junit-4.13.2.jar",
            "fake-junit",
        );

        write(
            &dir,
            "MODULE.bazel",
            r#"
maven = use_extension("@rules_jvm_external//:extensions.bzl", "maven")
maven.install(
    artifacts = [
        "com.acme:helper:1.2.0",
        "junit:junit:4.13.2",
        "org.missing:absent:9.9.9",
    ],
)
"#,
        );
        write(&dir, ".bazelrc", "build --java_language_version=21\n");
        write(&dir, "third_party/local.jar", "fake-local");
        write(
            &dir,
            "third_party/BUILD.bazel",
            r#"
java_import(
    name = "local_lib",
    jars = ["local.jar"],
)
"#,
        );
        write(
            &dir,
            "core/BUILD.bazel",
            r#"
java_library(
    name = "core",
    srcs = glob(["src/main/java/**/*.java"]),
    deps = [
        "@maven//:com_acme_helper",
        "//third_party:local_lib",
    ],
)
"#,
        );
        write(
            &dir,
            "core/src/main/java/com/example/Core.java",
            "package com.example;\npublic class Core {}\n",
        );
        write(
            &dir,
            "app/BUILD",
            r#"
java_library(
    name = "app",
    srcs = glob(["src/main/java/**/*.java"]),
    deps = ["//core", "@maven//:org_missing_absent"],
)

java_test(
    name = "app_test",
    srcs = glob(["src/test/java/**/*.java"]),
    deps = [":app", "@maven//:junit_junit"],
)
"#,
        );
        write(
            &dir,
            "app/src/main/java/com/example/App.java",
            "package com.example;\npublic class App {}\n",
        );
        write(
            &dir,
            "app/src/test/java/com/example/AppTest.java",
            "package com.example;\npublic class AppTest {}\n",
        );

        let repo = LocalRepo {
            maven_roots: vec![m2.clone()],
            ..LocalRepo::default()
        };
        let imported = import_with_repo(&dir, &repo);
        assert_eq!(imported.graph.modules.len(), 2);
        let app = imported
            .graph
            .modules
            .iter()
            .find(|m| m.name == "//app")
            .unwrap();
        let core_idx = imported
            .graph
            .modules
            .iter()
            .position(|m| m.name == "//core")
            .unwrap();
        assert_eq!(app.language_level, Some(21));
        assert!(app.source_roots.contains(&SourceRoot {
            path: dir.join("app/src/main/java"),
            kind: SourceRootKind::Main
        }));
        assert!(app.source_roots.contains(&SourceRoot {
            path: dir.join("app/src/test/java"),
            kind: SourceRootKind::Test
        }));
        assert!(app.dependencies.iter().any(|d| {
            d.target == DependencyTarget::Module(base_db::ModuleId(core_idx as u32))
                && d.scope == Scope::Compile
        }));
        let jar_names: Vec<&str> = imported
            .graph
            .libraries
            .iter()
            .filter_map(|l| l.jar.file_name()?.to_str())
            .collect();
        assert!(jar_names.contains(&"helper-1.2.0.jar"), "{jar_names:?}");
        assert!(jar_names.contains(&"local.jar"), "{jar_names:?}");
        assert!(jar_names.contains(&"junit-4.13.2.jar"), "{jar_names:?}");
        assert!(
            imported
                .unresolved
                .iter()
                .any(|u| u.group == "org.missing" && u.artifact == "absent"),
            "{:?}",
            imported.unresolved
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

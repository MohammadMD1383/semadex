//! semadex: Bazel project model for Kotlin (`MODULE.bazel`, `WORKSPACE`, `BUILD(.bazel)`,
//! `maven_install.json`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::gradle::lexically_normal;
use crate::local_repository::{
    Coordinates, LocalRepository, glob_matches, local_sources_jar, parse_java_release,
    source_root_for_file,
};
use crate::{
    Classpath, CompilerOptions, Library, ModelOrigin, Module, ModuleId, Platform, ProjectModel,
    SourceSet, SourceSetId, SourceSetKind,
};

/// Whether `directory` is the root of a Bazel workspace (and not a Gradle/Maven build).
pub fn is_build(directory: &Path) -> bool {
    let has_marker = directory.join("MODULE.bazel").is_file()
        || directory.join("WORKSPACE.bazel").is_file()
        || directory.join("WORKSPACE").is_file();
    has_marker && !crate::gradle::is_build(directory) && !crate::maven::is_build(directory)
}

/// Whether changing `path` can change a Bazel workspace's model.
pub fn is_build_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        name,
        "MODULE.bazel"
            | "WORKSPACE"
            | "WORKSPACE.bazel"
            | "BUILD"
            | "BUILD.bazel"
            | "maven_install.json"
            | ".bazelrc"
    ) || name.ends_with(".bzl")
}

/// Reads the Bazel workspace at `root` using the user's local caches.
pub(crate) fn read(root: &Path) -> ProjectModel {
    read_with_repository(root, &LocalRepository::of_user())
}

pub(crate) fn read_with_repository(root: &Path, base_repo: &LocalRepository) -> ProjectModel {
    let root = lexically_normal(root);
    let mut repo = base_repo.clone();

    let bazelrc_release = read_bazelrc_java_version(&root);
    let ignores = read_bazelignore(&root);
    let bazel_external_dirs = discover_bazel_external_dirs(&root);
    repo.extra_jar_dirs
        .extend(bazel_external_dirs.iter().cloned());

    // Collect Maven mappings from MODULE.bazel / WORKSPACE / maven_install.json
    let mut maven_index = MavenIndex::default();
    let mut lock_files = Vec::new();
    for name in ["MODULE.bazel", "WORKSPACE.bazel", "WORKSPACE"] {
        let p = root.join(name);
        if let Ok(text) = std::fs::read_to_string(&p) {
            maven_index.ingest_starlark(&text, &root, &mut lock_files);
        }
    }
    let default_lock = root.join("maven_install.json");
    if default_lock.is_file() && !lock_files.contains(&default_lock) {
        lock_files.push(default_lock);
    }
    for lf in lock_files {
        if let Ok(text) = std::fs::read_to_string(&lf) {
            maven_index.ingest_lockfile(&text);
        }
    }

    // Collect BUILD / BUILD.bazel files
    let mut all_build_paths = Vec::new();
    collect_build_files(&root, &root, &ignores, &mut all_build_paths);
    all_build_paths.sort();

    let mut packages: Vec<BazelPackage> = Vec::new();
    let mut import_targets: FxHashMap<String, ImportTarget> = FxHashMap::default();
    let mut kotlinc_opts_map: FxHashMap<String, CompilerOptions> = FxHashMap::default();

    for build_path in all_build_paths {
        let Some(pkg_dir) = build_path.parent() else {
            continue;
        };
        let pkg_rel = pkg_dir
            .strip_prefix(&root)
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
            if rule == "kt_kotlinc_options" {
                let mut opts = CompilerOptions {
                    declared: true,
                    ..CompilerOptions::default()
                };
                if let Some(v) = call.string_arg("x_jvm_target").and_then(|s| parse_java_release(&s)) {
                    opts.jdk_release = Some(v);
                }
                if let Some(v) = call.string_arg("api_version") {
                    opts.api_version = Some(v);
                }
                if let Some(v) = call.string_arg("language_version") {
                    opts.language_version = Some(v);
                }
                opts.opt_in = call.eval_string_list("x_optin", pkg_dir);
                kotlinc_opts_map.insert(label, opts);
                continue;
            }
            if is_import_rule(rule) {
                let mut jars = Vec::new();
                for j in call.eval_string_list("jars", pkg_dir) {
                    let p = resolve_file_in_pkg(&root, pkg_dir, &j);
                    if p.is_file() {
                        jars.push(p);
                    }
                }
                let srcjar = call
                    .string_arg("srcjar")
                    .map(|s| resolve_file_in_pkg(&root, pkg_dir, &s))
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
            deps.extend(normalize_labels(
                &pkg_rel,
                call.eval_string_list("runtime_deps", pkg_dir),
            ));
            let javacopts = call.eval_string_list("javacopts", pkg_dir);
            let release = parse_javacopts_release(&javacopts);
            let kotlinc_opts = call
                .string_arg("kotlinc_opts")
                .and_then(|s| normalize_label(&pkg_rel, &s));
            pkg.targets.push(JvmTarget {
                name,
                label,
                is_test,
                srcs,
                deps,
                release,
                kotlinc_opts,
            });
        }
        if !pkg.targets.is_empty() {
            packages.push(pkg);
        }
    }

    if packages.is_empty() {
        return crate::convention::discover(&root);
    }

    let mut modules = Vec::new();
    let mut source_sets = Vec::new();
    let mut label_to_source_set: FxHashMap<String, SourceSetId> = FxHashMap::default();
    let mut raw_set_deps: Vec<Vec<String>> = Vec::new();

    for pkg in &packages {
        let module_id = ModuleId(modules.len() as u32);
        let mut main_roots: BTreeSet<PathBuf> = BTreeSet::new();
        let mut test_roots: BTreeSet<PathBuf> = BTreeSet::new();
        let mut main_deps = Vec::new();
        let mut test_deps = Vec::new();
        let mut main_labels = Vec::new();
        let mut test_labels = Vec::new();
        let mut main_compiler = CompilerOptions {
            jdk_release: bazelrc_release,
            ..CompilerOptions::default()
        };
        let mut test_compiler = main_compiler.clone();

        let pkg_short = pkg.rel.rsplit('/').next().unwrap_or("");
        for target in &pkg.targets {
            let roots = infer_source_roots(&root, &pkg.dir, &target.srcs);
            let target_opts = target
                .kotlinc_opts
                .as_ref()
                .and_then(|l| kotlinc_opts_map.get(l));
            if target.is_test {
                test_roots.extend(roots);
                test_deps.extend(target.deps.iter().cloned());
                test_labels.push(target.label.clone());
                if target.name == pkg_short && !pkg.rel.is_empty() {
                    test_labels.push(format!("//{}", pkg.rel));
                }
                merge_compiler(&mut test_compiler, target.release, target_opts);
            } else {
                main_roots.extend(roots);
                main_deps.extend(target.deps.iter().cloned());
                main_labels.push(target.label.clone());
                if target.name == pkg_short && !pkg.rel.is_empty() {
                    main_labels.push(format!("//{}", pkg.rel));
                }
                merge_compiler(&mut main_compiler, target.release, target_opts);
            }
        }

        // If test targets share the exact same root directory as main targets (flat package),
        // merge them into `main` so directory_index maps files cleanly and tests see test libs.
        let shared = test_roots.iter().any(|r| main_roots.contains(r));
        if shared {
            main_deps.append(&mut test_deps);
            main_labels.append(&mut test_labels);
            test_roots.retain(|r| !main_roots.contains(r));
        }

        let mut mod_set_ids = Vec::new();
        let mut main_set_id = None;
        if !main_roots.is_empty() || test_roots.is_empty() {
            let id = SourceSetId(source_sets.len() as u32);
            main_set_id = Some(id);
            mod_set_ids.push(id);
            for l in main_labels {
                label_to_source_set.insert(l, id);
            }
            let directories = if main_roots.is_empty() {
                vec![pkg.dir.clone()]
            } else {
                main_roots.into_iter().collect()
            };
            source_sets.push(SourceSet {
                id,
                module: module_id,
                name: "main".to_owned(),
                kind: SourceSetKind::Main,
                platform: Platform::Jvm,
                directories,
                dependencies: Vec::new(),
                libraries: Vec::new(),
                classpath: Classpath::Complete,
                unresolved: Vec::new(),
                compiler: main_compiler,
            });
            raw_set_deps.push(main_deps);
        }

        if !test_roots.is_empty() {
            let id = SourceSetId(source_sets.len() as u32);
            mod_set_ids.push(id);
            for l in test_labels {
                label_to_source_set.insert(l, id);
            }
            let mut deps = Vec::new();
            if let Some(mid) = main_set_id {
                deps.push(mid);
            }
            source_sets.push(SourceSet {
                id,
                module: module_id,
                name: "test".to_owned(),
                kind: SourceSetKind::Test,
                platform: Platform::Jvm,
                directories: test_roots.into_iter().collect(),
                dependencies: deps,
                libraries: Vec::new(),
                classpath: Classpath::Complete,
                unresolved: Vec::new(),
                compiler: test_compiler,
            });
            raw_set_deps.push(test_deps);
        }

        let mod_name = if pkg.rel.is_empty() {
            ":".to_owned()
        } else {
            format!("//{}", pkg.rel)
        };
        let build_directory = if pkg.rel.is_empty() {
            root.join("bazel-bin")
        } else {
            root.join("bazel-bin").join(&pkg.rel)
        };
        modules.push(Module {
            name: mod_name,
            directory: pkg.dir.clone(),
            build_directory,
            source_sets: mod_set_ids,
        });
    }

    // Resolve dependencies & libraries per source set
    for (idx, raw_labels) in raw_set_deps.into_iter().enumerate() {
        let own_id = SourceSetId(idx as u32);
        let mut set_deps = source_sets[idx].dependencies.clone();
        let mut libraries: Vec<Library> = Vec::new();
        let mut unresolved: Vec<String> = Vec::new();
        let mut wanted_coords: Vec<Coordinates> = Vec::new();
        let mut seen_labels: FxHashSet<String> = FxHashSet::default();
        let mut visited_imports: FxHashSet<String> = FxHashSet::default();
        let mut work = raw_labels;

        while let Some(label) = work.pop() {
            if !seen_labels.insert(label.clone()) {
                continue;
            }
            if let Some(&target_ss) = label_to_source_set.get(&label) {
                if target_ss != own_id && !set_deps.contains(&target_ss) {
                    set_deps.push(target_ss);
                }
                continue;
            }
            if let Some(imp) = import_targets.get(&label) {
                if visited_imports.insert(label.clone()) {
                    for jar in &imp.jars {
                        push_library(
                            &mut libraries,
                            Library {
                                coordinates: None,
                                jar: jar.clone(),
                                sources_jar: imp.srcjar.clone().or_else(|| local_sources_jar(jar)),
                            },
                        );
                    }
                    work.extend(imp.exports.iter().cloned());
                    work.extend(imp.deps.iter().cloned());
                }
                continue;
            }
            if label.starts_with('@') {
                if let Some(coords) = maven_index.coords_for_label(&label) {
                    for c in coords {
                        wanted_coords.push(c.clone());
                    }
                } else if let Some(jars) = find_external_jars(&root, &bazel_external_dirs, &label) {
                    for jar in jars {
                        push_library(
                            &mut libraries,
                            Library {
                                coordinates: None,
                                sources_jar: local_sources_jar(&jar),
                                jar,
                            },
                        );
                    }
                } else {
                    unresolved.push(label);
                }
                continue;
            }
            if let Some(rest) = label.strip_prefix("//") {
                if let Some(jar) = find_bazel_bin_jar(&root, rest) {
                    push_library(
                        &mut libraries,
                        Library {
                            coordinates: None,
                            sources_jar: local_sources_jar(&jar),
                            jar,
                        },
                    );
                } else {
                    unresolved.push(label);
                }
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

    // Inherit transitive libraries and partial-classpath status from dependent source sets
    inherit_source_set_libraries(&mut source_sets);

    ProjectModel::new(root, ModelOrigin::Bazel, modules, source_sets, None)
}

fn merge_compiler(dst: &mut CompilerOptions, release: Option<u32>, opts: Option<&CompilerOptions>) {
    if let Some(r) = release {
        dst.jdk_release = dst.jdk_release.max(Some(r));
    }
    if let Some(o) = opts {
        dst.declared |= o.declared;
        if let Some(r) = o.jdk_release {
            dst.jdk_release = dst.jdk_release.max(Some(r));
        }
        if o.api_version.is_some() {
            dst.api_version = o.api_version.clone();
        }
        if o.language_version.is_some() {
            dst.language_version = o.language_version.clone();
        }
        for opt in &o.opt_in {
            if !dst.opt_in.contains(opt) {
                dst.opt_in.push(opt.clone());
            }
        }
    }
}

pub(crate) fn push_library(libraries: &mut Vec<Library>, lib: Library) {
    if let Some(existing) = libraries.iter_mut().find(|l| l.jar == lib.jar) {
        if existing.sources_jar.is_none() && lib.sources_jar.is_some() {
            existing.sources_jar = lib.sources_jar;
        }
        if existing.coordinates.is_none() && lib.coordinates.is_some() {
            existing.coordinates = lib.coordinates;
        }
    } else {
        libraries.push(lib);
    }
}

pub(crate) fn inherit_source_set_libraries(source_sets: &mut [SourceSet]) {
    for _ in 0..=source_sets.len() {
        let mut changed = false;
        for idx in 0..source_sets.len() {
            let deps = source_sets[idx].dependencies.clone();
            let mut extra_libs = Vec::new();
            let mut extra_unresolved = Vec::new();
            let mut partial = false;
            for dep in deps {
                let Some(target) = source_sets.get(dep.0 as usize) else {
                    continue;
                };
                extra_libs.extend(target.libraries.iter().cloned());
                extra_unresolved.extend(target.unresolved.iter().cloned());
                if target.classpath == Classpath::Partial {
                    partial = true;
                }
            }
            let set = &mut source_sets[idx];
            let before_libs = set.libraries.len();
            for lib in extra_libs {
                push_library(&mut set.libraries, lib);
            }
            if set.libraries.len() != before_libs {
                changed = true;
            }
            let before_unres = set.unresolved.len();
            for u in extra_unresolved {
                if !set.unresolved.contains(&u) {
                    set.unresolved.push(u);
                }
            }
            if set.unresolved.len() != before_unres {
                changed = true;
            }
            if partial && set.classpath == Classpath::Complete {
                set.classpath = Classpath::Partial;
                changed = true;
            }
        }
        if !changed {
            break;
        }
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
    release: Option<u32>,
    kotlinc_opts: Option<String>,
}

struct ImportTarget {
    jars: Vec<PathBuf>,
    srcjar: Option<PathBuf>,
    deps: Vec<String>,
    exports: Vec<String>,
}

fn classify_jvm_rule(rule: &str) -> Option<bool> {
    match rule {
        "kt_jvm_library"
        | "kt_jvm_binary"
        | "kt_android_library"
        | "kotlin_library"
        | "java_library"
        | "java_binary"
        | "java_plugin"
        | "android_library"
        | "android_binary" => Some(false),
        "kt_jvm_test"
        | "kt_android_local_test"
        | "java_test"
        | "java_test_suite"
        | "android_local_test"
        | "android_instrumentation_test" => Some(true),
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
        if !matches!(ext, Some("kt" | "java")) {
            continue;
        }
        if p.is_file() {
            roots.insert(source_root_for_file(&p, pkg_dir));
        } else {
            for prefix in [
                "src/main/kotlin",
                "src/main/java",
                "src/test/kotlin",
                "src/test/java",
                "kotlin",
                "java",
                "javatests",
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
                && let Some(parsed) = parse_java_release(v)
            {
                version = version.max(Some(parsed));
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
            best = best.max(parse_java_release(v));
        } else if matches!(tok, "--release" | "-source" | "-target")
            && let Some(next) = opts.get(i + 1)
        {
            best = best.max(parse_java_release(next));
            i += 1;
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
        let ns = name.to_string_lossy();
        let path = entry.path();
        if ns.starts_with('.')
            || matches!(
                ns.as_ref(),
                "bazel-bin" | "bazel-out" | "bazel-testlogs" | "target" | "build" | "node_modules" | "out"
            )
            || (dir == root && ns.starts_with("bazel-") && path.join("external").is_dir())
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
        let ns = name.to_string_lossy();
        if !ns.starts_with("bazel-")
            || matches!(ns.as_ref(), "bazel-bin" | "bazel-out" | "bazel-testlogs")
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
            if found.is_empty()
                && repo_dir.join("jar").is_dir()
                && let Ok(jars) = std::fs::read_dir(repo_dir.join("jar"))
            {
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
    (!found.is_empty()).then_some(found)
}

#[derive(Default)]
struct MavenIndex {
    by_label: FxHashMap<(String, String), Vec<Coordinates>>,
    by_target: FxHashMap<String, Vec<Coordinates>>,
}

impl MavenIndex {
    fn ingest_starlark(&mut self, text: &str, root: &Path, lock_files: &mut Vec<PathBuf>) {
        for call in parse_starlark_calls(text) {
            let func = call.func.as_str();
            if func == "maven.install" || func == "maven_install" {
                let repo = call.string_arg("name").unwrap_or_else(|| "maven".to_owned());
                for art in call.eval_string_list("artifacts", root) {
                    if let Some(coord) = Coordinates::parse(&art) {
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
                    self.register(&repo, Coordinates::new(g, a, v), Vec::new());
                }
            } else if func == "jvm_maven_import_external"
                && let (Some(name), Some(art)) =
                    (call.string_arg("name"), call.string_arg("artifact"))
                && let Some(coord) = Coordinates::parse(&art)
            {
                self.by_label
                    .insert((name.clone(), name.clone()), vec![coord.clone()]);
                self.by_label.insert((name, "jar".to_owned()), vec![coord]);
            }
        }
    }

    fn ingest_lockfile(&mut self, text: &str) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
            return;
        };
        if let Some(artifacts) = v.get("artifacts").and_then(|a| a.as_object()) {
            let mut coords_by_ga: FxHashMap<String, Coordinates> = FxHashMap::default();
            for (ga, info) in artifacts {
                let Some((g, a)) = ga.split_once(':') else {
                    continue;
                };
                let Some(ver) = info.get("version").and_then(|x| x.as_str()) else {
                    continue;
                };
                coords_by_ga.insert(ga.clone(), Coordinates::new(g, a, ver));
            }
            let dep_map = v.get("dependencies").and_then(|d| d.as_object());
            for (ga, coord) in &coords_by_ga {
                let mut trans = Vec::new();
                if let Some(dm) = dep_map
                    && let Some(arr) = dm.get(ga).and_then(|x| x.as_array())
                {
                    for item in arr.iter().filter_map(|x| x.as_str()) {
                        if let Some(tc) = coords_by_ga.get(item) {
                            trans.push(tc.clone());
                        }
                    }
                }
                self.register("maven", coord.clone(), trans);
            }
            return;
        }
        if let Some(deps) = v
            .get("dependency_tree")
            .and_then(|t| t.get("dependencies"))
            .and_then(|d| d.as_array())
        {
            for dep in deps {
                let Some(coord_str) = dep.get("coord").and_then(|c| c.as_str()) else {
                    continue;
                };
                let Some(coord) = Coordinates::parse(coord_str) else {
                    continue;
                };
                let trans: Vec<Coordinates> = dep
                    .get("dependencies")
                    .and_then(|d| d.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|x| x.as_str().and_then(Coordinates::parse))
                    .collect();
                self.register("maven", coord, trans);
            }
        }
    }

    fn register(&mut self, repo: &str, coord: Coordinates, mut trans: Vec<Coordinates>) {
        let target = bazel_maven_target(&coord.group, &coord.artifact);
        let mut all = vec![coord];
        all.append(&mut trans);
        self.by_label
            .insert((repo.to_owned(), target.clone()), all.clone());
        self.by_target.entry(target).or_insert(all);
    }

    fn coords_for_label(&self, label: &str) -> Option<&[Coordinates]> {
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

fn bazel_maven_target(group: &str, artifact: &str) -> String {
    format!("{group}_{artifact}")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

// ---------------------------------------------------------------------------
// Minimal Starlark parser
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
        if matches!(b, b'r' | b'R' | b'b' | b'B')
            && i + 1 < bytes.len()
            && matches!(bytes[i + 1], b'"' | b'\'')
        {
            let raw = matches!(b, b'r' | b'R');
            i += 1;
            out.push(Tok::Str(read_starlark_str(src, &mut i, raw)));
            continue;
        }
        if matches!(b, b'"' | b'\'') {
            out.push(Tok::Str(read_starlark_str(src, &mut i, false)));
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
        if let Some(Tok::Ident(name)) = p.toks.get(p.i)
            && p.toks.get(p.i + 1) == Some(&Tok::Punct('='))
            && p.toks.get(p.i + 2) != Some(&Tok::Punct('='))
        {
            let name = name.clone();
            p.i += 2;
            let val = p.parse_expr();
            p.vars.insert(name, val);
            continue;
        }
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
            if let Some(Tok::Ident(k)) = self.toks.get(self.i).cloned()
                && self.toks.get(self.i + 1) == Some(&Tok::Punct('='))
                && self.toks.get(self.i + 2) != Some(&Tok::Punct('='))
            {
                self.i += 2;
                let v = self.parse_expr();
                kw.push((k, v));
            } else {
                let before = self.i;
                pos.push(self.parse_expr());
                if self.i == before {
                    self.i += 1;
                }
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
            if path.join("BUILD").is_file() || path.join("BUILD.bazel").is_file() {
                continue;
            }
            walk_pkg_files(pkg_dir, &path, out);
        } else if ft.is_file()
            && let Ok(rel) = path.strip_prefix(pkg_dir)
        {
            out.push(slash_path(rel));
        }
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
    fn reads_kotlin_bazel_targets_kotlinc_opts_and_maven_install() {
        let dir = scratch("bazel-kt");
        let m2 = dir.join(".m2");
        write(&m2, "org/jetbrains/kotlin/kotlin-stdlib/2.1.0/kotlin-stdlib-2.1.0.jar", "");
        write(&m2, "com/acme/utils/1.0.0/utils-1.0.0.jar", "");
        write(&m2, "junit/junit/4.13.2/junit-4.13.2.jar", "");

        write(
            &dir,
            "MODULE.bazel",
            r#"
maven.install(
    artifacts = [
        "org.jetbrains.kotlin:kotlin-stdlib:2.1.0",
        "com.acme:utils:1.0.0",
        "junit:junit:4.13.2",
        "org.missing:absent:1.0.0",
    ],
)
"#,
        );
        write(
            &dir,
            "core/BUILD.bazel",
            r#"
kt_kotlinc_options(
    name = "kt_opts",
    api_version = "2.1",
    language_version = "2.1",
    x_jvm_target = "21",
    x_optin = ["kotlin.RequiresOptIn"],
)

kt_jvm_library(
    name = "core",
    srcs = glob(["src/main/kotlin/**/*.kt"]),
    kotlinc_opts = ":kt_opts",
    deps = [
        "@maven//:org_jetbrains_kotlin_kotlin_stdlib",
        "@maven//:com_acme_utils",
    ],
)
"#,
        );
        write(&dir, "core/src/main/kotlin/com/example/Core.kt", "package com.example\nclass Core\n");
        write(
            &dir,
            "app/BUILD.bazel",
            r#"
kt_jvm_library(
    name = "app",
    srcs = glob(["src/main/kotlin/**/*.kt"]),
    deps = ["//core", "@maven//:org_missing_absent"],
)

kt_jvm_test(
    name = "app_test",
    srcs = glob(["src/test/kotlin/**/*.kt"]),
    deps = [":app", "@maven//:junit_junit"],
)
"#,
        );
        write(&dir, "app/src/main/kotlin/com/example/App.kt", "package com.example\nclass App\n");
        write(&dir, "app/src/test/kotlin/com/example/AppTest.kt", "package com.example\nclass AppTest\n");

        let repo = LocalRepository {
            maven: Some(m2),
            ..LocalRepository::default()
        };
        let model = read_with_repository(&dir, &repo);
        assert_eq!(model.origin, ModelOrigin::Bazel);
        assert_eq!(model.modules.len(), 2);

        let core_main = model.source_set_of(&dir.join("core/src/main/kotlin/com/example/Core.kt")).unwrap();
        let core_ss = model.source_set(core_main);
        assert_eq!(core_ss.classpath, Classpath::Complete);
        assert_eq!(core_ss.compiler.jdk_release, Some(21));
        assert_eq!(core_ss.compiler.language_version.as_deref(), Some("2.1"));
        assert_eq!(core_ss.compiler.opt_in, ["kotlin.RequiresOptIn"]);
        assert!(core_ss.libraries.iter().any(|l| l.jar.ends_with("utils-1.0.0.jar")));

        let app_main = model.source_set_of(&dir.join("app/src/main/kotlin/com/example/App.kt")).unwrap();
        let app_ss = model.source_set(app_main);
        assert!(app_ss.dependencies.contains(&core_main));
        assert_eq!(app_ss.classpath, Classpath::Partial);
        assert!(app_ss.unresolved.iter().any(|u| u.contains("org.missing:absent")));

        let app_test = model.source_set_of(&dir.join("app/src/test/kotlin/com/example/AppTest.kt")).unwrap();
        let test_ss = model.source_set(app_test);
        assert_eq!(test_ss.kind, SourceSetKind::Test);
        assert!(test_ss.dependencies.contains(&app_main));
        assert!(test_ss.libraries.iter().any(|l| l.jar.ends_with("junit-4.13.2.jar")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

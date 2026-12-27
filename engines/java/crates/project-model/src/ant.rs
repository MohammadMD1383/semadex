//! semadex: Apache Ant project importer for Java (`build.xml`, `build.properties`, `ivy.xml`).
//! Reads properties, `<import>`/`<include>`, `<path>`/`<fileset>`/`<pathelement>` classpaths,
//! `<javac>`/`<kotlinc>` source/test roots, language levels, `<subant>`/`<ant>` subprojects,
//! and `ivy.xml` dependencies.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use base_db::{
    Dependency, DependencyTarget, ModuleData, ProjectGraph, Scope, SourceRoot, SourceRootKind,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::local_repo::{self, Coord, LocalRepo};
use crate::xml::{self, XmlNode};
use crate::UnresolvedDep;

const MAX_IMPORT_DEPTH: usize = 8;

pub(crate) struct AntImport {
    pub(crate) graph: ProjectGraph,
    pub(crate) build_files: Vec<PathBuf>,
    pub(crate) unresolved: Vec<UnresolvedDep>,
    pub(crate) messages: Vec<String>,
}

/// Whether `dir` is the root of an Apache Ant project.
pub(crate) fn is_ant_root(dir: &Path) -> bool {
    dir.join("build.xml").is_file()
}

pub(crate) fn import(root: &Path) -> AntImport {
    import_with_repo(root, &LocalRepo::user())
}

pub(crate) fn import_with_repo(root: &Path, base_repo: &LocalRepo) -> AntImport {
    let mut graph = ProjectGraph::default();
    let mut build_files = Vec::new();
    let mut unresolved = Vec::new();
    let mut messages = Vec::new();
    let mut visited_projects: FxHashSet<PathBuf> = FxHashSet::default();

    import_one_project(
        root,
        &root.join("build.xml"),
        base_repo,
        &mut graph,
        &mut build_files,
        &mut unresolved,
        &mut messages,
        &mut visited_projects,
        0,
    );

    // Link sub-modules that share output jars or depend on earlier modules
    let ids: Vec<base_db::ModuleId> = (0..graph.modules.len())
        .map(|i| base_db::ModuleId(i as u32))
        .collect();
    crate::inherit_module_dependencies(&mut graph.modules, &ids);

    build_files.sort();
    build_files.dedup();
    AntImport {
        graph,
        build_files,
        unresolved,
        messages,
    }
}

#[allow(clippy::too_many_arguments)]
fn import_one_project(
    project_root: &Path,
    build_xml: &Path,
    base_repo: &LocalRepo,
    graph: &mut ProjectGraph,
    build_files: &mut Vec<PathBuf>,
    unresolved: &mut Vec<UnresolvedDep>,
    messages: &mut Vec<String>,
    visited_projects: &mut FxHashSet<PathBuf>,
    depth: usize,
) {
    if depth > MAX_IMPORT_DEPTH {
        return;
    }
    let canon = crate::canonicalize(build_xml).unwrap_or_else(|_| build_xml.to_path_buf());
    if !visited_projects.insert(canon) {
        return;
    }
    build_files.push(build_xml.to_path_buf());

    let Some(xml_text) = xml::read_lossy(build_xml) else {
        messages.push(format!("Cannot read {}", build_xml.display()));
        return;
    };
    let Some(root_node) = xml::parse(&xml_text) else {
        messages.push(format!("Cannot parse {}", build_xml.display()));
        return;
    };

    let xml_dir = build_xml.parent().unwrap_or(project_root);
    let basedir = match root_node.attr("basedir") {
        Some(b) if !b.is_empty() && b != "." => resolve_path(xml_dir, b),
        _ => xml_dir.to_path_buf(),
    };
    let project_name = root_node
        .attr("name")
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            basedir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "ant".to_owned())
        });

    let mut ctx = AntContext::new(&basedir, &project_name);
    let mut visited_imports = FxHashSet::default();
    visited_imports.insert(build_xml.to_path_buf());

    // First pass: collect properties, imported XML files, and named path/fileset refs
    let mut nodes = vec![root_node];
    let mut idx = 0;
    while idx < nodes.len() {
        let current = nodes[idx].clone();
        collect_properties_and_refs(&current, &basedir, &mut ctx, build_files);
        for imported in collect_imports(&current, &basedir, &ctx.props) {
            if visited_imports.insert(imported.clone()) && imported.is_file() {
                build_files.push(imported.clone());
                if let Some(t) = xml::read_lossy(&imported) {
                    if let Some(n) = xml::parse(&t) {
                        nodes.push(n);
                    }
                }
            }
        }
        idx += 1;
    }

    // Second pass: extract <javac>/<kotlinc> compilations and <ant>/<subant> subprojects
    let mut main_roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut test_roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut main_jars: BTreeSet<PathBuf> = BTreeSet::new();
    let mut test_jars: BTreeSet<PathBuf> = BTreeSet::new();
    let mut output_dirs: Vec<SourceRoot> = Vec::new();
    let mut main_level: Option<u32> = None;
    let mut test_level: Option<u32> = None;
    let mut encoding: Option<String> = None;
    let mut sub_builds: Vec<(PathBuf, PathBuf)> = Vec::new();

    for node in &nodes {
        walk_tasks(
            node,
            false,
            &basedir,
            &ctx,
            &mut main_roots,
            &mut test_roots,
            &mut main_jars,
            &mut test_jars,
            &mut output_dirs,
            &mut main_level,
            &mut test_level,
            &mut encoding,
            &mut sub_builds,
        );
    }

    // Also inspect `ivy.xml` if present
    let mut repo = base_repo.clone();
    for lib_dir in ["lib", "libs", "lib/compile", "lib/default", "lib/test"] {
        let d = basedir.join(lib_dir);
        if d.is_dir() {
            repo.extra_jar_dirs.push(d);
        }
    }
    let ivy_path = basedir.join("ivy.xml");
    let mut ivy_compile_coords = Vec::new();
    let mut ivy_test_coords = Vec::new();
    if ivy_path.is_file() {
        build_files.push(ivy_path.clone());
        if let Some(ivy_text) = xml::read_lossy(&ivy_path) {
            if let Some(ivy_root) = xml::parse(&ivy_text) {
                parse_ivy_deps(
                    &ivy_root,
                    &ctx.props,
                    &mut ivy_compile_coords,
                    &mut ivy_test_coords,
                );
            }
        }
    }

    // If no explicit <javac> source roots were discovered (e.g. macrodef/external script),
    // fall back to conventional Ant source directories when this project has sources of its own.
    if main_roots.is_empty() && test_roots.is_empty() && sub_builds.is_empty() {
        for (rel, is_test) in [
            ("src/main/java", false),
            ("src/test/java", true),
            ("src/java", false),
            ("src", false),
            ("test", true),
            ("tests", true),
        ] {
            let p = basedir.join(rel);
            if p.is_dir() && contains_java_files(&p) {
                if is_test {
                    test_roots.insert(p);
                } else {
                    main_roots.insert(p);
                }
            }
        }
        // Avoid adding both `src` and `src/main/java`
        if main_roots.len() > 1 && main_roots.contains(&basedir.join("src")) {
            main_roots.remove(&basedir.join("src"));
        }
        // Conventional lib/*.jar fallback when no classpath was extracted from <javac>
        if main_jars.is_empty() && ivy_compile_coords.is_empty() {
            for lib_dir in ["lib", "libs"] {
                let d = basedir.join(lib_dir);
                if d.is_dir() {
                    collect_jars_recursive(&d, &mut main_jars);
                }
            }
        }
    }

    // Only create a ModuleData if this Ant build actually owns source roots (an aggregator
    // `build.xml` that only delegates to `<subant>` doesn't need an empty module).
    if !main_roots.is_empty() || !test_roots.is_empty() {
        // If a test root is identical to a main root, merge test jars into compile scope
        if test_roots.iter().any(|r| main_roots.contains(r)) {
            main_jars.extend(test_jars.iter().cloned());
            test_roots.retain(|r| !main_roots.contains(r));
        }

        let mod_id = base_db::ModuleId(graph.modules.len() as u32);
        let source_roots: Vec<SourceRoot> = main_roots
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

        let mut dependencies = Vec::new();
        for jar in main_jars {
            let id = local_repo::intern_jar(graph, jar);
            push_dep(&mut dependencies, DependencyTarget::Library(id), Scope::Compile);
        }
        for jar in test_jars {
            let id = local_repo::intern_jar(graph, jar);
            push_dep(&mut dependencies, DependencyTarget::Library(id), Scope::Test);
        }

        for (coords, scope) in [
            (ivy_compile_coords, Scope::Compile),
            (ivy_test_coords, Scope::Test),
        ] {
            if !coords.is_empty() {
                let resolved = repo.resolve(coords);
                for lib in resolved.libraries {
                    let id = local_repo::intern_library(graph, lib);
                    push_dep(&mut dependencies, DependencyTarget::Library(id), scope);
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

        if output_dirs.is_empty() {
            output_dirs = crate::conventional_output_dirs(&basedir);
        }

        graph.modules.push(ModuleData {
            name: project_name,
            root: basedir.clone(),
            source_roots,
            compilations: Default::default(),
            language_level: main_level,
            api_release: main_level,
            test_language_level: test_level.filter(|t| Some(*t) != main_level),
            preview: false,
            dependencies,
            output_dirs,
            encoding,
            replaced_jars: Vec::new(),
            transitive_dependencies: false,
        });
    }

    // Recurse into `<subant>` / `<ant>` sub-builds
    for (sub_dir, sub_file) in sub_builds {
        if sub_file.is_file() {
            import_one_project(
                &sub_dir,
                &sub_file,
                base_repo,
                graph,
                build_files,
                unresolved,
                messages,
                visited_projects,
                depth + 1,
            );
        }
    }
}

struct AntContext {
    props: FxHashMap<String, String>,
    paths: FxHashMap<String, XmlNode>,
}

impl AntContext {
    fn new(basedir: &Path, project_name: &str) -> AntContext {
        let mut props = FxHashMap::default();
        props.insert("basedir".to_owned(), basedir.to_string_lossy().into_owned());
        props.insert("ant.project.name".to_owned(), project_name.to_owned());
        AntContext {
            props,
            paths: FxHashMap::default(),
        }
    }

    fn expand(&self, text: &str) -> String {
        local_repo::expand_props(text, &self.props)
    }

    fn resolve_path_node(
        &self,
        node: &XmlNode,
        basedir: &Path,
        out: &mut BTreeSet<PathBuf>,
        seen_refs: &mut FxHashSet<String>,
    ) {
        if let Some(refid) = node.attr("refid") {
            let refid = self.expand(refid);
            if seen_refs.insert(refid.clone()) {
                if let Some(target) = self.paths.get(&refid) {
                    self.resolve_path_node(target, basedir, out, seen_refs);
                }
            }
        }
        if let Some(path_attr) = node.attr("path") {
            for part in split_path_list(&self.expand(path_attr)) {
                add_classpath_entry(basedir, &part, out);
            }
        }
        if let Some(loc_attr) = node.attr("location") {
            let loc = self.expand(loc_attr);
            add_classpath_entry(basedir, &loc, out);
        }
        match node.name.as_str() {
            "fileset" | "zipfileset" => {
                if let Some(dir_attr) = node.attr("dir") {
                    let dir = resolve_path(basedir, &self.expand(dir_attr));
                    let mut includes: Vec<String> = node
                        .attr("includes")
                        .map(|s| {
                            self.expand(s)
                                .split([',', ' '])
                                .filter(|x| !x.is_empty())
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut excludes: Vec<String> = node
                        .attr("excludes")
                        .map(|s| {
                            self.expand(s)
                                .split([',', ' '])
                                .filter(|x| !x.is_empty())
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    for child in &node.children {
                        if child.name == "include" {
                            if let Some(name) = child.attr("name") {
                                includes.push(self.expand(name));
                            }
                        } else if child.name == "exclude" {
                            if let Some(name) = child.attr("name") {
                                excludes.push(self.expand(name));
                            }
                        }
                    }
                    if dir.is_dir() {
                        collect_matching_jars(&dir, &dir, &includes, &excludes, out);
                    }
                }
            }
            "filelist" => {
                if let Some(dir_attr) = node.attr("dir") {
                    let dir = resolve_path(basedir, &self.expand(dir_attr));
                    if let Some(files_attr) = node.attr("files") {
                        for f in self.expand(files_attr).split([',', ' ']).filter(|s| !s.is_empty()) {
                            let p = dir.join(f);
                            if p.is_file() {
                                out.insert(p);
                            }
                        }
                    }
                    for child in node.children_named("file") {
                        if let Some(name) = child.attr("name") {
                            let p = dir.join(self.expand(name));
                            if p.is_file() {
                                out.insert(p);
                            }
                        }
                    }
                }
            }
            "dirset" => {
                if let Some(dir_attr) = node.attr("dir") {
                    let dir = resolve_path(basedir, &self.expand(dir_attr));
                    if dir.is_dir() {
                        out.insert(dir);
                    }
                }
            }
            _ => {
                for child in &node.children {
                    self.resolve_path_node(child, basedir, out, seen_refs);
                }
            }
        }
    }
}

fn collect_properties_and_refs(
    node: &XmlNode,
    basedir: &Path,
    ctx: &mut AntContext,
    build_files: &mut Vec<PathBuf>,
) {
    match node.name.as_str() {
        "property" => {
            if let Some(env_prefix) = node.attr("environment") {
                for (k, v) in std::env::vars() {
                    ctx.props.entry(format!("{env_prefix}.{k}")).or_insert(v);
                }
            } else if let Some(file_attr) = node.attr("file") {
                let p = resolve_path(basedir, &ctx.expand(file_attr));
                if p.is_file() {
                    build_files.push(p.clone());
                    if let Ok(text) = std::fs::read_to_string(&p) {
                        for (k, v) in parse_properties(&text) {
                            ctx.props.entry(k).or_insert(v);
                        }
                    }
                }
            } else if let Some(name) = node.attr("name") {
                if let Some(val) = node.attr("value") {
                    let expanded = ctx.expand(val);
                    ctx.props.entry(name.to_owned()).or_insert(expanded);
                } else if let Some(loc) = node.attr("location") {
                    let p = resolve_path(basedir, &ctx.expand(loc));
                    ctx.props
                        .entry(name.to_owned())
                        .or_insert_with(|| p.to_string_lossy().into_owned());
                }
            }
        }
        "path" | "classpath" | "fileset" | "filelist" | "dirset" => {
            if let Some(id) = node.attr("id") {
                ctx.paths.insert(id.to_owned(), node.clone());
            }
        }
        _ => {}
    }
    for child in &node.children {
        collect_properties_and_refs(child, basedir, ctx, build_files);
    }
}

fn collect_imports(
    node: &XmlNode,
    basedir: &Path,
    props: &FxHashMap<String, String>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if matches!(node.name.as_str(), "import" | "include") {
        if let Some(file) = node.attr("file") {
            out.push(resolve_path(basedir, &local_repo::expand_props(file, props)));
        }
    }
    for child in &node.children {
        out.extend(collect_imports(child, basedir, props));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn walk_tasks(
    node: &XmlNode,
    in_test_target: bool,
    basedir: &Path,
    ctx: &AntContext,
    main_roots: &mut BTreeSet<PathBuf>,
    test_roots: &mut BTreeSet<PathBuf>,
    main_jars: &mut BTreeSet<PathBuf>,
    test_jars: &mut BTreeSet<PathBuf>,
    output_dirs: &mut Vec<SourceRoot>,
    main_level: &mut Option<u32>,
    test_level: &mut Option<u32>,
    encoding: &mut Option<String>,
    sub_builds: &mut Vec<(PathBuf, PathBuf)>,
) {
    let is_test = if node.name == "target" {
        node.attr("name")
            .is_some_and(|n| n.to_ascii_lowercase().contains("test"))
    } else {
        in_test_target
    };

    match node.name.as_str() {
        "javac" | "kotlinc" => {
            let mut dirs = Vec::new();
            if let Some(srcdir) = node.attr("srcdir").or_else(|| node.attr("src")) {
                for part in split_path_list(&ctx.expand(srcdir)) {
                    let p = resolve_path(basedir, &part);
                    if p.is_dir() {
                        dirs.push(p);
                    }
                }
            }
            for child in &node.children {
                if child.name == "src" {
                    if let Some(p) = child.attr("path") {
                        for part in split_path_list(&ctx.expand(p)) {
                            let d = resolve_path(basedir, &part);
                            if d.is_dir() {
                                dirs.push(d);
                            }
                        }
                    }
                    if let Some(loc) = child.attr("location") {
                        let d = resolve_path(basedir, &ctx.expand(loc));
                        if d.is_dir() {
                            dirs.push(d);
                        }
                    }
                    for pe in child.children_named("pathelement") {
                        if let Some(loc) = pe.attr("location") {
                            let d = resolve_path(basedir, &ctx.expand(loc));
                            if d.is_dir() {
                                dirs.push(d);
                            }
                        }
                        if let Some(p) = pe.attr("path") {
                            for part in split_path_list(&ctx.expand(p)) {
                                let d = resolve_path(basedir, &part);
                                if d.is_dir() {
                                    dirs.push(d);
                                }
                            }
                        }
                    }
                }
            }

            let task_is_test = is_test
                || (!dirs.is_empty() && dirs.iter().all(|d| path_looks_like_test(d, basedir)));

            for d in dirs {
                if task_is_test {
                    test_roots.insert(d);
                } else {
                    main_roots.insert(d);
                }
            }

            if let Some(dest) = node.attr("destdir").or_else(|| node.attr("output")) {
                let p = resolve_path(basedir, &ctx.expand(dest));
                if !p.extension().is_some_and(|e| e == "jar") {
                    let kind = if task_is_test {
                        SourceRootKind::Test
                    } else {
                        SourceRootKind::Main
                    };
                    if !output_dirs.iter().any(|o| o.path == p) {
                        output_dirs.push(SourceRoot { path: p, kind });
                    }
                }
            }

            let level = node
                .attr("release")
                .or_else(|| node.attr("source"))
                .or_else(|| node.attr("target"))
                .and_then(|v| local_repo::parse_java_release(&ctx.expand(v)));
            if let Some(lv) = level {
                if task_is_test {
                    *test_level = (*test_level).max(Some(lv));
                } else {
                    *main_level = (*main_level).max(Some(lv));
                }
            }
            if encoding.is_none() {
                if let Some(enc) = node.attr("encoding") {
                    let enc = ctx.expand(enc);
                    if !enc.is_empty() && !enc.contains("${") {
                        *encoding = Some(enc);
                    }
                }
            }

            let target_jars: &mut BTreeSet<PathBuf> = if task_is_test {
                &mut *test_jars
            } else {
                &mut *main_jars
            };
            if let Some(cp) = node.attr("classpath") {
                for part in split_path_list(&ctx.expand(cp)) {
                    add_classpath_entry(basedir, &part, target_jars);
                }
            }
            if let Some(cpref) = node.attr("classpathref") {
                let id = ctx.expand(cpref);
                if let Some(path_node) = ctx.paths.get(&id) {
                    let mut seen = FxHashSet::default();
                    seen.insert(id);
                    ctx.resolve_path_node(path_node, basedir, target_jars, &mut seen);
                }
            }
            for cp_node in node.children_named("classpath") {
                let mut seen = FxHashSet::default();
                ctx.resolve_path_node(cp_node, basedir, target_jars, &mut seen);
            }
        }
        "ant" => {
            let sub_dir = node
                .attr("dir")
                .map(|d| resolve_path(basedir, &ctx.expand(d)))
                .unwrap_or_else(|| basedir.to_path_buf());
            let sub_file = node
                .attr("antfile")
                .map(|f| resolve_path(&sub_dir, &ctx.expand(f)))
                .unwrap_or_else(|| sub_dir.join("build.xml"));
            if sub_file.is_file() {
                sub_builds.push((sub_dir, sub_file));
            }
        }
        "subant" => {
            for child in &node.children {
                if child.name == "fileset" {
                    if let Some(dir_attr) = child.attr("dir") {
                        let dir = resolve_path(basedir, &ctx.expand(dir_attr));
                        let mut found = Vec::new();
                        collect_named_files(&dir, "build.xml", 3, &mut found);
                        for f in found {
                            if let Some(p) = f.parent() {
                                sub_builds.push((p.to_path_buf(), f.clone()));
                            }
                        }
                    }
                } else if child.name == "dirset" {
                    if let Some(dir_attr) = child.attr("dir") {
                        let dir = resolve_path(basedir, &ctx.expand(dir_attr));
                        if let Ok(entries) = std::fs::read_dir(&dir) {
                            for e in entries.flatten() {
                                let sub = e.path();
                                let bf = sub.join("build.xml");
                                if sub.is_dir() && bf.is_file() {
                                    sub_builds.push((sub, bf));
                                }
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }

    for child in &node.children {
        walk_tasks(
            child,
            is_test,
            basedir,
            ctx,
            main_roots,
            test_roots,
            main_jars,
            test_jars,
            output_dirs,
            main_level,
            test_level,
            encoding,
            sub_builds,
        );
    }
}

fn parse_ivy_deps(
    ivy_root: &XmlNode,
    props: &FxHashMap<String, String>,
    compile_out: &mut Vec<Coord>,
    test_out: &mut Vec<Coord>,
) {
    let Some(deps) = ivy_root.child("dependencies") else {
        return;
    };
    for dep in deps.children_named("dependency") {
        let Some(org) = dep.attr("org") else { continue };
        let Some(name) = dep.attr("name") else {
            continue;
        };
        let Some(rev) = dep.attr("rev") else { continue };
        let org = local_repo::expand_props(org, props);
        let name = local_repo::expand_props(name, props);
        let rev = local_repo::expand_props(rev, props);
        if org.is_empty() || name.is_empty() || rev.is_empty() || rev.contains("${") {
            continue;
        }
        let conf = dep.attr("conf").unwrap_or("").to_ascii_lowercase();
        let local_confs: Vec<&str> = conf
            .split(';')
            .map(|entry| entry.split("->").next().unwrap_or(entry))
            .flat_map(|lhs| lhs.split(','))
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .collect();
        let is_test = !local_confs.is_empty()
            && local_confs
                .iter()
                .all(|c| c.starts_with("test") || c.ends_with("test"));
        let coord = Coord::new(org, name, rev);
        if is_test {
            test_out.push(coord);
        } else {
            compile_out.push(coord);
        }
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

fn path_looks_like_test(dir: &Path, basedir: &Path) -> bool {
    let rel = dir.strip_prefix(basedir).unwrap_or(dir);
    rel.components().any(|c| {
        let s = c.as_os_str().to_string_lossy().to_ascii_lowercase();
        s == "test" || s == "tests" || s.ends_with("test") || s.ends_with("tests")
    })
}

fn resolve_path(basedir: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw.trim());
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        basedir.join(p)
    }
}

fn split_path_list(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == ';' {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_owned());
            }
            cur.clear();
        } else if c == ':' {
            // Preserve Windows drive letter `C:\...`
            let is_drive = cur.len() == 1
                && cur.chars().next().is_some_and(|ch| ch.is_ascii_alphabetic())
                && chars.get(i + 1).is_some_and(|ch| matches!(ch, '\\' | '/'));
            if is_drive {
                cur.push(c);
            } else {
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_owned());
                }
                cur.clear();
            }
        } else {
            cur.push(c);
        }
        i += 1;
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_owned());
    }
    out
}

fn add_classpath_entry(basedir: &Path, entry: &str, out: &mut BTreeSet<PathBuf>) {
    if entry.contains("${") {
        return;
    }
    let p = resolve_path(basedir, entry);
    if p.is_file() && p.extension().is_some_and(|e| e == "jar") {
        out.insert(p);
    } else if p.is_dir() {
        // Directory of `.class` files or `.jar` files
        let has_jars = std::fs::read_dir(&p)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.path().extension().is_some_and(|ext| ext == "jar"));
        if has_jars {
            collect_jars_recursive(&p, out);
        } else {
            out.insert(p);
        }
    }
}

fn collect_matching_jars(
    base: &Path,
    dir: &Path,
    includes: &[String],
    excludes: &[String],
    out: &mut BTreeSet<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_matching_jars(base, &p, includes, excludes, out);
        } else if p.extension().is_some_and(|e| e == "jar") {
            let rel = p
                .strip_prefix(base)
                .ok()
                .map(|r| {
                    r.components()
                        .filter_map(|c| c.as_os_str().to_str())
                        .collect::<Vec<_>>()
                        .join("/")
                })
                .unwrap_or_default();
            let inc = includes.is_empty()
                || includes
                    .iter()
                    .any(|pat| crate::bazel::glob_matches(pat, &rel));
            let exc = excludes
                .iter()
                .any(|pat| crate::bazel::glob_matches(pat, &rel));
            if inc && !exc {
                out.insert(p);
            }
        }
    }
}

fn collect_jars_recursive(dir: &Path, out: &mut BTreeSet<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_jars_recursive(&p, out);
        } else if p.extension().is_some_and(|e| e == "jar") {
            out.insert(p);
        }
    }
}

fn contains_java_files(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if contains_java_files(&p) {
                return true;
            }
        } else if p.extension().is_some_and(|e| e == "java") {
            return true;
        }
    }
    false
}

fn collect_named_files(dir: &Path, name: &str, depth: usize, out: &mut Vec<PathBuf>) {
    let candidate = dir.join(name);
    if candidate.is_file() {
        out.push(candidate);
    }
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir()
            && !entry.file_name().to_string_lossy().starts_with('.')
        {
            collect_named_files(&p, name, depth - 1, out);
        }
    }
}

/// Parses a Java `.properties` file (handles `#`/`!` comments, `=`/`:`, and `\` line continuations).
fn parse_properties(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut lines = text.lines();
    while let Some(raw) = lines.next() {
        let mut line = raw.trim_start().to_owned();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        while line.ends_with('\\') {
            line.pop();
            if let Some(next) = lines.next() {
                line.push_str(next.trim_start());
            } else {
                break;
            }
        }
        if let Some(idx) = line.find(['=', ':']) {
            let key = line[..idx].trim().to_owned();
            let val = line[idx + 1..].trim().to_owned();
            if !key.is_empty() {
                out.push((key, val));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ja-ant-{name}-{}", std::process::id()));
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
    fn imports_ant_build_xml_properties_classpath_and_ivy() {
        let dir = scratch("full");
        let ivy_cache = dir.join(".ivy2/cache");
        write(
            &ivy_cache,
            "org.slf4j/slf4j-api/jars/slf4j-api-2.0.12.jar",
            "fake-slf4j",
        );

        write(&dir, "build.properties", "src.dir=src/main/java\ntest.dir=src/test/java\njava.ver=17\nslf4j.ver=2.0.12\n");
        write(&dir, "lib/compile/custom.jar", "fake-custom");
        write(&dir, "lib/test/junit.jar", "fake-junit");
        write(&dir, "src/main/java/com/acme/Main.java", "package com.acme; class Main {}");
        write(&dir, "src/test/java/com/acme/MainTest.java", "package com.acme; class MainTest {}");
        write(
            &dir,
            "ivy.xml",
            r#"<ivy-module version="2.0">
  <info organisation="com.acme" module="demo"/>
  <dependencies>
    <dependency org="org.slf4j" name="slf4j-api" rev="${slf4j.ver}"/>
    <dependency org="org.missing" name="absent" rev="1.0.0" conf="test->default"/>
  </dependencies>
</ivy-module>"#,
        );
        write(
            &dir,
            "build.xml",
            r#"<project name="demo" default="compile" basedir=".">
  <property file="build.properties"/>
  <path id="compile.classpath">
    <fileset dir="lib/compile" includes="**/*.jar"/>
  </path>
  <path id="test.classpath">
    <path refid="compile.classpath"/>
    <fileset dir="lib/test" includes="*.jar"/>
  </path>
  <target name="compile">
    <javac srcdir="${src.dir}" destdir="build/classes" release="${java.ver}" classpathref="compile.classpath"/>
  </target>
  <target name="compile-tests">
    <javac srcdir="${test.dir}" destdir="build/test-classes" classpathref="test.classpath"/>
  </target>
</project>"#,
        );

        let repo = LocalRepo {
            ivy_cache: Some(ivy_cache),
            ..LocalRepo::default()
        };
        let imported = import_with_repo(&dir, &repo);
        assert_eq!(imported.graph.modules.len(), 1);
        let m = &imported.graph.modules[0];
        assert_eq!(m.name, "demo");
        assert_eq!(m.language_level, Some(17));
        assert!(m.source_roots.contains(&SourceRoot {
            path: dir.join("src/main/java"),
            kind: SourceRootKind::Main,
        }));
        assert!(m.source_roots.contains(&SourceRoot {
            path: dir.join("src/test/java"),
            kind: SourceRootKind::Test,
        }));
        let jars: Vec<&str> = imported
            .graph
            .libraries
            .iter()
            .filter_map(|l| l.jar.file_name()?.to_str())
            .collect();
        assert!(jars.contains(&"custom.jar"), "{jars:?}");
        assert!(jars.contains(&"junit.jar"), "{jars:?}");
        assert!(jars.contains(&"slf4j-api-2.0.12.jar"), "{jars:?}");
        assert!(imported.unresolved.iter().any(|u| {
            u.group == "org.missing" && u.artifact == "absent" && u.scope == Scope::Test
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

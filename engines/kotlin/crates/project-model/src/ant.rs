//! semadex: Apache Ant project model for Kotlin (`build.xml`, `build.properties`, `ivy.xml`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::bazel::{inherit_source_set_libraries, push_library};
use crate::gradle::lexically_normal;
use crate::local_repository::{
    Coordinates, LocalRepository, expand_props, glob_matches, local_sources_jar, parse_java_release,
};
use crate::{
    Classpath, CompilerOptions, Library, ModelOrigin, Module, ModuleId, Platform, ProjectModel,
    SourceSet, SourceSetId, SourceSetKind,
};

const MAX_IMPORT_DEPTH: usize = 8;

/// Whether `directory` is the root of an Apache Ant build (and not Gradle/Maven/Bazel/Amper).
pub fn is_build(directory: &Path) -> bool {
    directory.join("build.xml").is_file()
        && !crate::gradle::is_build(directory)
        && !crate::maven::is_build(directory)
        && !crate::bazel::is_build(directory)
        && !crate::amper::is_build(directory)
}

/// Whether changing `path` can change an Ant build's model.
pub fn is_build_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(name, "build.xml" | "ivy.xml" | "build.properties")
}

/// Reads the Ant build at `root` using the user's local caches.
pub(crate) fn read(root: &Path) -> ProjectModel {
    read_with_repository(root, &LocalRepository::of_user())
}

pub(crate) fn read_with_repository(root: &Path, base_repo: &LocalRepository) -> ProjectModel {
    let root = lexically_normal(root);
    let mut modules = Vec::new();
    let mut source_sets = Vec::new();
    let mut visited = FxHashSet::default();

    import_one_project(
        &root,
        &root.join("build.xml"),
        base_repo,
        &mut modules,
        &mut source_sets,
        &mut visited,
        0,
    );

    if modules.is_empty() {
        return crate::convention::discover(&root);
    }

    inherit_source_set_libraries(&mut source_sets);
    ProjectModel::new(root, ModelOrigin::Ant, modules, source_sets, None)
}

#[derive(Clone)]
struct XmlEl {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<XmlEl>,
}

impl XmlEl {
    fn from_node(node: roxmltree::Node<'_, '_>) -> XmlEl {
        XmlEl {
            name: node.tag_name().name().to_owned(),
            attrs: node
                .attributes()
                .map(|a| (a.name().to_owned(), a.value().to_owned()))
                .collect(),
            children: node
                .children()
                .filter(|c| c.is_element())
                .map(XmlEl::from_node)
                .collect(),
        }
    }

    fn parse(text: &str) -> Option<XmlEl> {
        let doc = roxmltree::Document::parse(text).ok()?;
        Some(XmlEl::from_node(doc.root_element()))
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn child(&self, name: &str) -> Option<&XmlEl> {
        self.children.iter().find(|c| c.name == name)
    }

    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a XmlEl> {
        self.children.iter().filter(move |c| c.name == name)
    }
}

fn import_one_project(
    project_root: &Path,
    build_xml: &Path,
    base_repo: &LocalRepository,
    modules: &mut Vec<Module>,
    source_sets: &mut Vec<SourceSet>,
    visited_projects: &mut FxHashSet<PathBuf>,
    depth: usize,
) {
    if depth > MAX_IMPORT_DEPTH {
        return;
    }
    let norm = lexically_normal(build_xml);
    if !visited_projects.insert(norm) {
        return;
    }
    let Ok(text) = std::fs::read_to_string(build_xml) else {
        return;
    };
    let Some(root_el) = XmlEl::parse(&text) else {
        return;
    };

    let xml_dir = build_xml.parent().unwrap_or(project_root);
    let basedir = match root_el.attr("basedir") {
        Some(b) if !b.is_empty() && b != "." => resolve_path(xml_dir, b),
        _ => xml_dir.to_path_buf(),
    };
    let project_name = root_el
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

    let mut nodes = vec![root_el];
    let mut idx = 0;
    while idx < nodes.len() {
        let current = nodes[idx].clone();
        collect_properties_and_refs(&current, &basedir, &mut ctx);
        for imported in collect_imports(&current, &basedir, &ctx.props) {
            if visited_imports.insert(imported.clone())
                && let Ok(t) = std::fs::read_to_string(&imported)
                && let Some(n) = XmlEl::parse(&t)
            {
                nodes.push(n);
            }
        }
        idx += 1;
    }

    let mut main_roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut test_roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut main_jars: BTreeSet<PathBuf> = BTreeSet::new();
    let mut test_jars: BTreeSet<PathBuf> = BTreeSet::new();
    let mut main_level: Option<u32> = None;
    let mut test_level: Option<u32> = None;
    let mut build_dir: Option<PathBuf> = None;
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
            &mut main_level,
            &mut test_level,
            &mut build_dir,
            &mut sub_builds,
        );
    }

    // Ivy dependencies (`ivy.xml`)
    let mut repo = base_repo.clone();
    for lib_dir in ["lib", "libs", "lib/compile", "lib/default", "lib/test"] {
        let d = basedir.join(lib_dir);
        if d.is_dir() {
            repo.extra_jar_dirs.push(d);
        }
    }
    let mut ivy_compile_coords = Vec::new();
    let mut ivy_test_coords = Vec::new();
    let ivy_path = basedir.join("ivy.xml");
    if let Ok(ivy_text) = std::fs::read_to_string(&ivy_path)
        && let Some(ivy_root) = XmlEl::parse(&ivy_text)
    {
        parse_ivy_deps(
            &ivy_root,
            &ctx.props,
            &mut ivy_compile_coords,
            &mut ivy_test_coords,
        );
    }

    // Conventional fallback when no <javac>/<kotlinc> srcdir was found
    if main_roots.is_empty() && test_roots.is_empty() && sub_builds.is_empty() {
        for (rel, is_test) in [
            ("src/main/kotlin", false),
            ("src/main/java", false),
            ("src/test/kotlin", true),
            ("src/test/java", true),
            ("src/kotlin", false),
            ("src/java", false),
            ("src", false),
            ("test", true),
            ("tests", true),
        ] {
            let p = basedir.join(rel);
            if p.is_dir() && contains_sources(&p) {
                if is_test {
                    test_roots.insert(p);
                } else {
                    main_roots.insert(p);
                }
            }
        }
        if main_roots.len() > 1 && main_roots.contains(&basedir.join("src")) {
            main_roots.remove(&basedir.join("src"));
        }
        if main_jars.is_empty() && ivy_compile_coords.is_empty() {
            for lib_dir in ["lib", "libs"] {
                let d = basedir.join(lib_dir);
                if d.is_dir() {
                    collect_jars_recursive(&d, &mut main_jars);
                }
            }
        }
    }

    if !main_roots.is_empty() || !test_roots.is_empty() {
        if test_roots.iter().any(|r| main_roots.contains(r)) {
            main_jars.extend(test_jars.iter().cloned());
            test_roots.retain(|r| !main_roots.contains(r));
        }

        let module_id = ModuleId(modules.len() as u32);
        let mut mod_set_ids = Vec::new();
        let mut main_id = None;

        // Resolve Ivy coordinates
        let main_ivy = if ivy_compile_coords.is_empty() {
            crate::local_repository::Resolved::default()
        } else {
            repo.resolve_artifacts(ivy_compile_coords)
        };
        let test_ivy = if ivy_test_coords.is_empty() {
            crate::local_repository::Resolved::default()
        } else {
            repo.resolve_artifacts(ivy_test_coords)
        };

        if !main_roots.is_empty() {
            let id = SourceSetId(source_sets.len() as u32);
            main_id = Some(id);
            mod_set_ids.push(id);
            let mut libraries = Vec::new();
            for jar in &main_jars {
                push_library(
                    &mut libraries,
                    Library {
                        coordinates: None,
                        sources_jar: local_sources_jar(jar),
                        jar: jar.clone(),
                    },
                );
            }
            for lib in main_ivy.libraries {
                push_library(&mut libraries, lib);
            }
            let unresolved = main_ivy.missing;
            let classpath = if unresolved.is_empty() {
                Classpath::Complete
            } else {
                Classpath::Partial
            };
            source_sets.push(SourceSet {
                id,
                module: module_id,
                name: "main".to_owned(),
                kind: SourceSetKind::Main,
                platform: Platform::Jvm,
                directories: main_roots.into_iter().collect(),
                dependencies: Vec::new(),
                libraries,
                classpath,
                unresolved,
                compiler: CompilerOptions {
                    jdk_release: main_level,
                    ..CompilerOptions::default()
                },
            });
        }

        if !test_roots.is_empty() {
            let id = SourceSetId(source_sets.len() as u32);
            mod_set_ids.push(id);
            let mut libraries = Vec::new();
            for jar in &test_jars {
                push_library(
                    &mut libraries,
                    Library {
                        coordinates: None,
                        sources_jar: local_sources_jar(jar),
                        jar: jar.clone(),
                    },
                );
            }
            for lib in test_ivy.libraries {
                push_library(&mut libraries, lib);
            }
            let unresolved = test_ivy.missing;
            let classpath = if unresolved.is_empty() {
                Classpath::Complete
            } else {
                Classpath::Partial
            };
            let mut deps = Vec::new();
            if let Some(mid) = main_id {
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
                libraries,
                classpath,
                unresolved,
                compiler: CompilerOptions {
                    jdk_release: test_level.or(main_level),
                    ..CompilerOptions::default()
                },
            });
        }

        let build_directory =
            build_dir.unwrap_or_else(|| Module::default_build_directory(&basedir));
        modules.push(Module {
            name: project_name,
            directory: basedir,
            build_directory,
            source_sets: mod_set_ids,
        });
    }

    for (sub_dir, sub_file) in sub_builds {
        if sub_file.is_file() {
            import_one_project(
                &sub_dir,
                &sub_file,
                base_repo,
                modules,
                source_sets,
                visited_projects,
                depth + 1,
            );
        }
    }
}

struct AntContext {
    props: FxHashMap<String, String>,
    paths: FxHashMap<String, XmlEl>,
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
        expand_props(text, &self.props)
    }

    fn resolve_path_node(
        &self,
        node: &XmlEl,
        basedir: &Path,
        out: &mut BTreeSet<PathBuf>,
        seen_refs: &mut FxHashSet<String>,
    ) {
        if let Some(refid) = node.attr("refid") {
            let refid = self.expand(refid);
            if seen_refs.insert(refid.clone())
                && let Some(target) = self.paths.get(&refid)
            {
                self.resolve_path_node(target, basedir, out, seen_refs);
            }
        }
        if let Some(path_attr) = node.attr("path") {
            for part in split_path_list(&self.expand(path_attr)) {
                add_classpath_entry(basedir, &part, out);
            }
        }
        if let Some(loc_attr) = node.attr("location") {
            add_classpath_entry(basedir, &self.expand(loc_attr), out);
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
                        if child.name == "include"
                            && let Some(name) = child.attr("name")
                        {
                            includes.push(self.expand(name));
                        } else if child.name == "exclude"
                            && let Some(name) = child.attr("name")
                        {
                            excludes.push(self.expand(name));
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
                        for f in self
                            .expand(files_attr)
                            .split([',', ' '])
                            .filter(|s| !s.is_empty())
                        {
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
            _ => {
                for child in &node.children {
                    self.resolve_path_node(child, basedir, out, seen_refs);
                }
            }
        }
    }
}

fn collect_properties_and_refs(node: &XmlEl, basedir: &Path, ctx: &mut AntContext) {
    match node.name.as_str() {
        "property" => {
            if let Some(env_prefix) = node.attr("environment") {
                for (k, v) in std::env::vars() {
                    ctx.props.entry(format!("{env_prefix}.{k}")).or_insert(v);
                }
            } else if let Some(file_attr) = node.attr("file") {
                let p = resolve_path(basedir, &ctx.expand(file_attr));
                if let Ok(text) = std::fs::read_to_string(&p) {
                    for (k, v) in parse_properties(&text) {
                        ctx.props.entry(k).or_insert(v);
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
        collect_properties_and_refs(child, basedir, ctx);
    }
}

fn collect_imports(
    node: &XmlEl,
    basedir: &Path,
    props: &FxHashMap<String, String>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if matches!(node.name.as_str(), "import" | "include")
        && let Some(file) = node.attr("file")
    {
        out.push(resolve_path(basedir, &expand_props(file, props)));
    }
    for child in &node.children {
        out.extend(collect_imports(child, basedir, props));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn walk_tasks(
    node: &XmlEl,
    in_test_target: bool,
    basedir: &Path,
    ctx: &AntContext,
    main_roots: &mut BTreeSet<PathBuf>,
    test_roots: &mut BTreeSet<PathBuf>,
    main_jars: &mut BTreeSet<PathBuf>,
    test_jars: &mut BTreeSet<PathBuf>,
    main_level: &mut Option<u32>,
    test_level: &mut Option<u32>,
    build_dir: &mut Option<PathBuf>,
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

            if build_dir.is_none()
                && !task_is_test
                && let Some(dest) = node.attr("destdir").or_else(|| node.attr("output"))
            {
                let p = resolve_path(basedir, &ctx.expand(dest));
                if let Some(parent) = p.parent()
                    && parent != basedir
                {
                    *build_dir = Some(parent.to_path_buf());
                }
            }

            let level = node
                .attr("release")
                .or_else(|| node.attr("source"))
                .or_else(|| node.attr("target"))
                .and_then(|v| parse_java_release(&ctx.expand(v)));
            if let Some(lv) = level {
                if task_is_test {
                    *test_level = (*test_level).max(Some(lv));
                } else {
                    *main_level = (*main_level).max(Some(lv));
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
                if child.name == "fileset"
                    && let Some(dir_attr) = child.attr("dir")
                {
                    let dir = resolve_path(basedir, &ctx.expand(dir_attr));
                    let mut found = Vec::new();
                    collect_named_files(&dir, "build.xml", 3, &mut found);
                    for f in found {
                        if let Some(p) = f.parent() {
                            sub_builds.push((p.to_path_buf(), f.clone()));
                        }
                    }
                } else if child.name == "dirset"
                    && let Some(dir_attr) = child.attr("dir")
                {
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
            main_level,
            test_level,
            build_dir,
            sub_builds,
        );
    }
}

fn parse_ivy_deps(
    ivy_root: &XmlEl,
    props: &FxHashMap<String, String>,
    compile_out: &mut Vec<Coordinates>,
    test_out: &mut Vec<Coordinates>,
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
        let org = expand_props(org, props);
        let name = expand_props(name, props);
        let rev = expand_props(rev, props);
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
        let coord = Coordinates::new(org, name, rev);
        if is_test {
            test_out.push(coord);
        } else {
            compile_out.push(coord);
        }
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
        lexically_normal(&basedir.join(p))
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
        collect_jars_recursive(&p, out);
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
            let inc = includes.is_empty() || includes.iter().any(|pat| glob_matches(pat, &rel));
            let exc = excludes.iter().any(|pat| glob_matches(pat, &rel));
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

fn contains_sources(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if contains_sources(&p) {
                return true;
            }
        } else if p.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e, "kt" | "java")) {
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
        if p.is_dir() && !entry.file_name().to_string_lossy().starts_with('.') {
            collect_named_files(&p, name, depth - 1, out);
        }
    }
}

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
    use crate::jdk::test_jdks::scratch;

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn reads_kotlin_ant_build_with_kotlinc_javac_and_ivy() {
        let dir = scratch("ant-kt");
        let ivy = dir.join(".ivy2/cache");
        write(
            &ivy,
            "org.jetbrains.kotlin/kotlin-stdlib/jars/kotlin-stdlib-2.1.0.jar",
            "",
        );

        write(&dir, "build.properties", "kotlin.ver=2.1.0\n");
        write(&dir, "lib/local.jar", "");
        write(&dir, "lib-test/junit.jar", "");
        write(&dir, "src/main/kotlin/com/acme/App.kt", "package com.acme\nclass App\n");
        write(&dir, "src/test/kotlin/com/acme/AppTest.kt", "package com.acme\nclass AppTest\n");
        write(
            &dir,
            "ivy.xml",
            r#"<ivy-module version="2.0">
  <dependencies>
    <dependency org="org.jetbrains.kotlin" name="kotlin-stdlib" rev="${kotlin.ver}"/>
    <dependency org="org.missing" name="absent" rev="1.0.0" conf="test->default"/>
  </dependencies>
</ivy-module>"#,
        );
        write(
            &dir,
            "build.xml",
            r#"<project name="demo" default="compile" basedir=".">
  <property file="build.properties"/>
  <path id="compile.cp">
    <fileset dir="lib" includes="*.jar"/>
  </path>
  <target name="compile">
    <kotlinc src="src/main/kotlin" output="build/classes" classpathref="compile.cp"/>
    <javac srcdir="src/main/kotlin" destdir="build/classes" release="17"/>
  </target>
  <target name="compile-tests">
    <kotlinc src="src/test/kotlin" output="build/test-classes">
      <classpath>
        <path refid="compile.cp"/>
        <fileset dir="lib-test" includes="*.jar"/>
      </classpath>
    </kotlinc>
  </target>
</project>"#,
        );

        let repo = LocalRepository {
            ivy_cache: Some(ivy),
            ..LocalRepository::default()
        };
        let model = read_with_repository(&dir, &repo);
        assert_eq!(model.origin, ModelOrigin::Ant);
        assert_eq!(model.modules.len(), 1);
        let main_id = model
            .source_set_of(&dir.join("src/main/kotlin/com/acme/App.kt"))
            .unwrap();
        let main_ss = model.source_set(main_id);
        assert_eq!(main_ss.classpath, Classpath::Complete);
        assert_eq!(main_ss.compiler.jdk_release, Some(17));
        assert!(main_ss.libraries.iter().any(|l| l.jar.ends_with("local.jar")));
        assert!(main_ss.libraries.iter().any(|l| l.jar.ends_with("kotlin-stdlib-2.1.0.jar")));

        let test_id = model
            .source_set_of(&dir.join("src/test/kotlin/com/acme/AppTest.kt"))
            .unwrap();
        let test_ss = model.source_set(test_id);
        assert_eq!(test_ss.kind, SourceSetKind::Test);
        assert!(test_ss.dependencies.contains(&main_id));
        assert!(test_ss.libraries.iter().any(|l| l.jar.ends_with("junit.jar")));
        assert_eq!(test_ss.classpath, Classpath::Partial);
        assert!(test_ss.unresolved.iter().any(|u| u.contains("org.missing:absent")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! semadex: JetBrains Amper project importer for Java (`project.yaml`, `module.yaml`,
//! `*.module-template.yaml`, `gradle/libs.versions.toml`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use base_db::{
    Dependency, DependencyTarget, ModuleData, ProjectGraph, Scope, SourceRoot, SourceRootKind,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::local_repo::{self, Coord, LocalRepo};
use crate::UnresolvedDep;

pub(crate) struct AmperImport {
    pub(crate) graph: ProjectGraph,
    pub(crate) build_files: Vec<PathBuf>,
    pub(crate) unresolved: Vec<UnresolvedDep>,
    pub(crate) messages: Vec<String>,
}

/// Whether `dir` is the root of a standalone JetBrains Amper project.
pub(crate) fn is_amper_root(dir: &Path) -> bool {
    dir.join("project.yaml").is_file() || dir.join("module.yaml").is_file()
}

pub(crate) fn import(root: &Path) -> AmperImport {
    import_with_repo(root, &LocalRepo::user())
}

pub(crate) fn import_with_repo(root: &Path, repo: &LocalRepo) -> AmperImport {
    let mut build_files = Vec::new();
    let messages = Vec::new();

    // Optional version catalog at `gradle/libs.versions.toml`
    let catalog_path = root.join("gradle/libs.versions.toml");
    let catalog = if catalog_path.is_file() {
        build_files.push(catalog_path.clone());
        std::fs::read_to_string(&catalog_path)
            .ok()
            .map(|t| VersionCatalog::parse(&t))
            .unwrap_or_default()
    } else {
        VersionCatalog::default()
    };

    // Discover modules from `project.yaml`, or single root `module.yaml`
    let mut module_dirs: Vec<PathBuf> = Vec::new();
    let project_yaml = root.join("project.yaml");
    if project_yaml.is_file() {
        build_files.push(project_yaml.clone());
        if let Ok(text) = std::fs::read_to_string(&project_yaml) {
            let doc = parse_yaml(&text);
            let patterns = doc.string_list("modules");
            for pat in patterns {
                expand_module_pattern(root, &pat, &mut module_dirs);
            }
        }
    }
    if root.join("module.yaml").is_file() && !module_dirs.contains(&root.to_path_buf()) {
        module_dirs.insert(0, root.to_path_buf());
    }
    module_dirs.sort();
    module_dirs.dedup();

    // Parse each module's `module.yaml` (and any `apply:` templates)
    let mut parsed_modules: Vec<ParsedModule> = Vec::new();
    for dir in module_dirs {
        let mod_yaml = dir.join("module.yaml");
        if !mod_yaml.is_file() {
            continue;
        }
        build_files.push(mod_yaml.clone());
        let parsed = parse_module(&dir, &mod_yaml, &mut build_files);
        parsed_modules.push(parsed);
    }

    let mut graph = ProjectGraph::default();
    let mut unresolved = Vec::new();
    let mut dir_to_id: FxHashMap<PathBuf, base_db::ModuleId> = FxHashMap::default();
    let mut name_to_id: FxHashMap<String, base_db::ModuleId> = FxHashMap::default();

    for m in &parsed_modules {
        let id = base_db::ModuleId(graph.modules.len() as u32);
        let canon = crate::canonicalize(&m.dir).unwrap_or_else(|_| m.dir.clone());
        dir_to_id.insert(canon, id);
        dir_to_id.insert(m.dir.clone(), id);
        name_to_id.insert(m.name.clone(), id);

        let source_roots = discover_source_roots(&m.dir, m.gradle_layout);
        graph.modules.push(ModuleData {
            name: m.name.clone(),
            root: m.dir.clone(),
            source_roots,
            compilations: Default::default(),
            language_level: m.jvm_release,
            api_release: m.jvm_release,
            test_language_level: None,
            preview: false,
            dependencies: Vec::new(),
            output_dirs: crate::conventional_output_dirs(&m.dir),
            encoding: None,
            replaced_jars: Vec::new(),
            transitive_dependencies: false,
        });
    }

    // Resolve inter-module and external library dependencies
    for (idx, m) in parsed_modules.iter().enumerate() {
        let mod_id = base_db::ModuleId(idx as u32);
        let mut deps: Vec<Dependency> = Vec::new();

        // Collect BOMs first so managed coordinates without explicit versions resolve cleanly
        let mut boms: Vec<Coord> = Vec::new();
        for entry in m.main_deps.iter().chain(&m.test_deps) {
            if entry.is_bom {
                if let Some(coord) = resolve_coord_spec(&entry.spec, &catalog, None) {
                    boms.push(coord);
                }
            }
        }
        let bom_versions = repo.bom_versions(&boms);

        for (entries, default_scope) in [(&m.main_deps, Scope::Compile), (&m.test_deps, Scope::Test)]
        {
            let mut coords = Vec::new();
            for entry in entries {
                if entry.is_bom {
                    continue;
                }
                let scope = match entry.scope.as_deref() {
                    Some("runtime-only") => {
                        if default_scope == Scope::Test {
                            Scope::Test
                        } else {
                            Scope::Runtime
                        }
                    }
                    Some("compile-only") => {
                        if default_scope == Scope::Test {
                            Scope::Test
                        } else {
                            Scope::Provided
                        }
                    }
                    _ => default_scope,
                };
                // 1. Module dependency (`../core`, `./lib`, `:core`)
                if let Some(target_mod) =
                    resolve_module_dep(root, &m.dir, &entry.spec, &dir_to_id, &name_to_id)
                {
                    if target_mod != mod_id {
                        push_dep(&mut deps, DependencyTarget::Module(target_mod), scope);
                    }
                    continue;
                }
                // 2. Local jar path
                if entry.spec.ends_with(".jar") {
                    let p = if Path::new(&entry.spec).is_absolute() {
                        PathBuf::from(&entry.spec)
                    } else {
                        m.dir.join(&entry.spec)
                    };
                    if p.is_file() {
                        let id = local_repo::intern_jar(&mut graph, p);
                        push_dep(&mut deps, DependencyTarget::Library(id), scope);
                    }
                    continue;
                }
                // 3. Maven coordinate or `$libs.*` catalog entry
                if let Some(coord) = resolve_coord_spec(&entry.spec, &catalog, Some(&bom_versions))
                {
                    coords.push((coord, scope));
                } else if let Some((g, a)) = split_ga(&entry.spec, &catalog) {
                    unresolved.push(UnresolvedDep {
                        module: mod_id,
                        group: g,
                        artifact: a,
                        scope,
                    });
                }
            }
            // Group by scope and resolve via LocalRepo
            for scope in [Scope::Compile, Scope::Provided, Scope::Runtime, Scope::Test] {
                let batch: Vec<Coord> = coords
                    .iter()
                    .filter(|(_, s)| *s == scope)
                    .map(|(c, _)| c.clone())
                    .collect();
                if batch.is_empty() {
                    continue;
                }
                let resolved = repo.resolve(batch);
                for lib in resolved.libraries {
                    let id = local_repo::intern_library(&mut graph, lib);
                    push_dep(&mut deps, DependencyTarget::Library(id), scope);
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
        graph.modules[idx].dependencies = deps;
    }

    let all_ids: Vec<base_db::ModuleId> = (0..graph.modules.len())
        .map(|i| base_db::ModuleId(i as u32))
        .collect();
    crate::inherit_module_dependencies(&mut graph.modules, &all_ids);

    build_files.sort();
    build_files.dedup();
    AmperImport {
        graph,
        build_files,
        unresolved,
        messages,
    }
}

struct ParsedModule {
    name: String,
    dir: PathBuf,
    gradle_layout: bool,
    jvm_release: Option<u32>,
    main_deps: Vec<AmperDep>,
    test_deps: Vec<AmperDep>,
}

#[derive(Debug, Clone)]
struct AmperDep {
    spec: String,
    scope: Option<String>,
    is_bom: bool,
}

fn parse_module(dir: &Path, mod_yaml: &Path, build_files: &mut Vec<PathBuf>) -> ParsedModule {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "root".to_owned());
    let mut parsed = ParsedModule {
        name,
        dir: dir.to_path_buf(),
        gradle_layout: false,
        jvm_release: None,
        main_deps: Vec::new(),
        test_deps: Vec::new(),
    };
    let mut visited = FxHashSet::default();
    ingest_module_yaml(dir, mod_yaml, &mut parsed, build_files, &mut visited, 0);
    parsed
}

fn ingest_module_yaml(
    mod_dir: &Path,
    yaml_path: &Path,
    out: &mut ParsedModule,
    build_files: &mut Vec<PathBuf>,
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

    // Apply templates first so module-local settings override them
    for tmpl in doc.string_list("apply") {
        let p = base_dir.join(tmpl);
        if p.is_file() {
            build_files.push(p.clone());
            ingest_module_yaml(mod_dir, &p, out, build_files, visited, depth + 1);
        }
    }

    if doc
        .scalar("layout")
        .is_some_and(|layout| layout.eq_ignore_ascii_case("gradle-jvm"))
    {
        out.gradle_layout = true;
    }

    // Settings: `settings.jvm.release`, `settings.java.release`, `settings@jvm.jvm.release`
    for key in ["settings", "settings@jvm", "settings@android"] {
        if let Some(settings) = doc.get(key) {
            for sub in ["jvm", "java"] {
                if let Some(rel) = settings
                    .get(sub)
                    .and_then(|n| n.scalar("release"))
                    .and_then(local_repo::parse_java_release)
                {
                    out.jvm_release = Some(rel);
                }
            }
        }
    }

    // Dependencies for main & test (common + JVM + Android)
    for (key, is_test) in [
        ("dependencies", false),
        ("dependencies@jvm", false),
        ("dependencies@android", false),
        ("test-dependencies", true),
        ("test-dependencies@jvm", true),
        ("test-dependencies@android", true),
    ] {
        if let Some(node) = doc.get(key) {
            let entries = parse_dep_list(node);
            if is_test {
                out.test_deps.extend(entries);
            } else {
                out.main_deps.extend(entries);
            }
        }
    }
}

fn parse_dep_list(node: &YamlVal) -> Vec<AmperDep> {
    let YamlVal::Seq(items) = node else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            YamlVal::Str(s) => {
                if let Some(dep) = parse_dep_scalar(s) {
                    out.push(dep);
                }
            }
            YamlVal::Map(entries) => {
                for (k, v) in entries {
                    if k == "bom" {
                        if let Some(s) = v.as_str() {
                            out.push(AmperDep {
                                spec: s.to_owned(),
                                scope: None,
                                is_bom: true,
                            });
                        }
                        continue;
                    }
                    let mut scope = None;
                    match v {
                        YamlVal::Str(val) => {
                            if matches!(val.as_str(), "compile-only" | "runtime-only") {
                                scope = Some(val.clone());
                            }
                        }
                        YamlVal::Map(sub) => {
                            if let Some((_, YamlVal::Str(s))) =
                                sub.iter().find(|(sk, _)| sk == "scope")
                            {
                                scope = Some(s.clone());
                            }
                        }
                        _ => {}
                    }
                    let is_bom = k == "$bom";
                    out.push(AmperDep {
                        spec: k.clone(),
                        scope,
                        is_bom,
                    });
                }
            }
            YamlVal::Seq(_) => {}
        }
    }
    out
}

fn parse_dep_scalar(raw: &str) -> Option<AmperDep> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix("bom:") {
        return Some(AmperDep {
            spec: rest.trim().to_owned(),
            scope: None,
            is_bom: true,
        });
    }
    Some(AmperDep {
        spec: s.to_owned(),
        scope: None,
        is_bom: false,
    })
}

fn discover_source_roots(dir: &Path, gradle_layout: bool) -> Vec<SourceRoot> {
    let has_gradle_dirs = gradle_layout
        || dir.join("src/main/java").is_dir()
        || dir.join("src/main/kotlin").is_dir()
        || dir.join("src/test/java").is_dir()
        || dir.join("src/test/kotlin").is_dir();

    let mut main_roots = BTreeSet::new();
    let mut test_roots = BTreeSet::new();
    if has_gradle_dirs {
        for rel in ["src/main/java", "src/main/kotlin"] {
            let p = dir.join(rel);
            if p.is_dir() {
                main_roots.insert(p);
            }
        }
        for rel in ["src/test/java", "src/test/kotlin"] {
            let p = dir.join(rel);
            if p.is_dir() {
                test_roots.insert(p);
            }
        }
    } else {
        for rel in ["src", "src@jvm", "src@android", "src@common"] {
            let p = dir.join(rel);
            if p.is_dir() {
                main_roots.insert(p);
            }
        }
        for rel in ["test", "test@jvm", "test@android", "test@common"] {
            let p = dir.join(rel);
            if p.is_dir() {
                test_roots.insert(p);
            }
        }
    }
    let mut roots: Vec<SourceRoot> = main_roots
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
    if roots.is_empty() {
        roots.push(SourceRoot {
            path: dir.join("src"),
            kind: SourceRootKind::Main,
        });
    }
    roots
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
        let dir = root.join(pattern);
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
            if crate::bazel::glob_matches(pattern, &rel_s) {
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
        if ns.starts_with('.') || matches!(ns.as_ref(), "build" | "target" | "out" | "node_modules")
        {
            continue;
        }
        collect_module_yamls(root, &entry.path(), out);
    }
}

fn resolve_module_dep(
    root: &Path,
    mod_dir: &Path,
    spec: &str,
    dir_to_id: &FxHashMap<PathBuf, base_db::ModuleId>,
    name_to_id: &FxHashMap<String, base_db::ModuleId>,
) -> Option<base_db::ModuleId> {
    if spec.starts_with("./") || spec.starts_with("../") || spec == "." {
        let joined = mod_dir.join(spec);
        let canon = crate::canonicalize(&joined).unwrap_or(joined);
        return dir_to_id.get(&canon).copied();
    }
    if let Some(rel) = spec.strip_prefix(':') {
        let path = root.join(rel.replace(':', "/"));
        let canon = crate::canonicalize(&path).unwrap_or(path);
        return dir_to_id
            .get(&canon)
            .copied()
            .or_else(|| name_to_id.get(rel).copied());
    }
    None
}

fn resolve_coord_spec(
    spec: &str,
    catalog: &VersionCatalog,
    bom_versions: Option<&FxHashMap<(String, String), String>>,
) -> Option<Coord> {
    if let Some(alias) = spec.strip_prefix("$libs.") {
        return catalog.lookup(alias, bom_versions);
    }
    if spec.starts_with('$') {
        return None;
    }
    if let Some(coord) = Coord::parse(spec) {
        return Some(coord);
    }
    // `group:artifact` managed by a BOM
    if let Some((g, a)) = spec.split_once(':') {
        if !a.contains(':') {
            if let Some(boms) = bom_versions {
                if let Some(v) = boms.get(&(g.to_owned(), a.to_owned())) {
                    return Some(Coord::new(g, a, v));
                }
            }
        }
    }
    None
}

fn split_ga(spec: &str, catalog: &VersionCatalog) -> Option<(String, String)> {
    if let Some(alias) = spec.strip_prefix("$libs.") {
        return catalog.lookup_ga(alias);
    }
    if spec.starts_with('$') || spec.starts_with('.') || spec.starts_with(':') {
        return None;
    }
    let parts: Vec<&str> = spec.split(':').collect();
    (parts.len() >= 2 && !parts[0].is_empty() && !parts[1].is_empty())
        .then(|| (parts[0].to_owned(), parts[1].to_owned()))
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

// ---------------------------------------------------------------------------
// `gradle/libs.versions.toml` catalog parser (used by Amper `$libs.*`)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct VersionCatalog {
    /// Normalized alias (e.g. `kotlinx.coroutines.core`) -> `(group, artifact, Option<version>)`
    entries: FxHashMap<String, (String, String, Option<String>)>,
}

impl VersionCatalog {
    fn parse(text: &str) -> VersionCatalog {
        let Ok(doc) = text.parse::<toml::Table>() else {
            return VersionCatalog::default();
        };
        let mut versions: FxHashMap<String, String> = FxHashMap::default();
        if let Some(vtab) = doc.get("versions").and_then(|v| v.as_table()) {
            for (k, v) in vtab {
                if let Some(s) = v.as_str() {
                    versions.insert(k.clone(), s.to_owned());
                } else if let Some(s) = v.get("strictly").or_else(|| v.get("require")).and_then(|x| x.as_str()) {
                    versions.insert(k.clone(), s.to_owned());
                }
            }
        }
        let mut entries = FxHashMap::default();
        if let Some(ltab) = doc.get("libraries").and_then(|v| v.as_table()) {
            for (alias, val) in ltab {
                let norm = normalize_catalog_alias(alias);
                if let Some(s) = val.as_str() {
                    if let Some(c) = Coord::parse(s) {
                        entries.insert(norm, (c.group, c.artifact, Some(c.version)));
                    } else if let Some((g, a)) = s.split_once(':') {
                        entries.insert(norm, (g.to_owned(), a.to_owned(), None));
                    }
                } else if let Some(t) = val.as_table() {
                    let ga = if let Some(m) = t.get("module").and_then(|x| x.as_str()) {
                        m.split_once(':').map(|(g, a)| (g.to_owned(), a.to_owned()))
                    } else if let (Some(g), Some(a)) = (
                        t.get("group").and_then(|x| x.as_str()),
                        t.get("name").and_then(|x| x.as_str()),
                    ) {
                        Some((g.to_owned(), a.to_owned()))
                    } else {
                        None
                    };
                    let Some((g, a)) = ga else { continue };
                    let ver = match t.get("version") {
                        Some(toml::Value::String(s)) => Some(s.clone()),
                        Some(toml::Value::Table(vt)) => vt
                            .get("ref")
                            .and_then(|r| r.as_str())
                            .and_then(|r| versions.get(r).cloned()),
                        _ => None,
                    };
                    entries.insert(norm, (g, a, ver));
                }
            }
        }
        VersionCatalog { entries }
    }

    fn lookup(
        &self,
        alias: &str,
        boms: Option<&FxHashMap<(String, String), String>>,
    ) -> Option<Coord> {
        let (g, a, ver) = self.entries.get(&normalize_catalog_alias(alias))?;
        let ver = ver
            .clone()
            .or_else(|| boms.and_then(|b| b.get(&(g.clone(), a.clone())).cloned()))?;
        Some(Coord::new(g, a, ver))
    }

    fn lookup_ga(&self, alias: &str) -> Option<(String, String)> {
        let (g, a, _) = self.entries.get(&normalize_catalog_alias(alias))?;
        Some((g.clone(), a.clone()))
    }
}

fn normalize_catalog_alias(alias: &str) -> String {
    alias.replace(['-', '_'], ".")
}

// ---------------------------------------------------------------------------
// Minimal indentation-aware YAML parser tailored to Amper manifests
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

#[derive(Debug)]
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
                // Additional sibling keys indented inside the same sequence item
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

/// Splits a YAML `key: value` pair only at a `:` followed by whitespace or end-of-line
/// (so Maven coordinates like `com.acme:lib:1.0` stay intact unless followed by `: exported`!).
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

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ja-amper-{name}-{}", std::process::id()));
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
    fn imports_amper_workspace_templates_catalog_and_source_roots() {
        let dir = scratch("workspace");
        let cache = dir.join(".amper-cache");
        write(&cache, "com/acme/json/2.0.0/json-2.0.0.jar", "fake-json");
        write(
            &cache,
            "org/junit/jupiter/junit-jupiter/5.10.0/junit-jupiter-5.10.0.jar",
            "fake-junit",
        );

        write(
            &dir,
            "gradle/libs.versions.toml",
            r#"
[versions]
junit = "5.10.0"

[libraries]
acme-json = "com.acme:json:2.0.0"
junit-jupiter = { module = "org.junit.jupiter:junit-jupiter", version.ref = "junit" }
"#,
        );
        write(
            &dir,
            "common.module-template.yaml",
            "settings:\n  jvm:\n    release: 21\n",
        );
        write(
            &dir,
            "project.yaml",
            "modules:\n  - app\n  - libs/*\n",
        );
        write(
            &dir,
            "libs/core/module.yaml",
            "product: jvm/lib\napply:\n  - ../../common.module-template.yaml\ndependencies:\n  - $libs.acme.json: exported\n",
        );
        write(&dir, "libs/core/src/Core.java", "public class Core {}");
        write(
            &dir,
            "app/module.yaml",
            r#"
product: jvm/app
apply:
  - ../common.module-template.yaml
dependencies:
  - ../libs/core
  - org.missing:absent:1.0.0
test-dependencies:
  - $libs.junit.jupiter
"#,
        );
        write(&dir, "app/src/App.java", "public class App {}");
        write(&dir, "app/src@jvm/JvmOnly.java", "public class JvmOnly {}");
        write(&dir, "app/test/AppTest.java", "public class AppTest {}");

        let repo = LocalRepo {
            maven_roots: vec![cache],
            ..LocalRepo::default()
        };
        let imported = import_with_repo(&dir, &repo);
        assert_eq!(imported.graph.modules.len(), 2);
        let app = imported
            .graph
            .modules
            .iter()
            .find(|m| m.name == "app")
            .unwrap();
        let core_idx = imported
            .graph
            .modules
            .iter()
            .position(|m| m.name == "core")
            .unwrap();
        assert_eq!(app.language_level, Some(21));
        assert!(app.source_roots.contains(&SourceRoot {
            path: dir.join("app/src"),
            kind: SourceRootKind::Main
        }));
        assert!(app.source_roots.contains(&SourceRoot {
            path: dir.join("app/src@jvm"),
            kind: SourceRootKind::Main
        }));
        assert!(app.source_roots.contains(&SourceRoot {
            path: dir.join("app/test"),
            kind: SourceRootKind::Test
        }));
        assert!(app.dependencies.iter().any(|d| {
            d.target == DependencyTarget::Module(base_db::ModuleId(core_idx as u32))
                && d.scope == Scope::Compile
        }));
        let jars: Vec<&str> = imported
            .graph
            .libraries
            .iter()
            .filter_map(|l| l.jar.file_name()?.to_str())
            .collect();
        assert!(jars.contains(&"json-2.0.0.jar"), "{jars:?}");
        assert!(jars.contains(&"junit-jupiter-5.10.0.jar"), "{jars:?}");
        assert!(
            imported
                .unresolved
                .iter()
                .any(|u| u.group == "org.missing" && u.artifact == "absent")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

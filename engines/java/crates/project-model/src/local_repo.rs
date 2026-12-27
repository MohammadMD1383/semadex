//! semadex: resolves Maven coordinates from local caches (Maven, Gradle, Amper, Ivy, Coursier)
//! with transitive POM traversal and no network calls.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use base_db::{LibraryData, LibraryId, ProjectGraph};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::xml::{self, XmlNode};

const MOST_LEVELS: usize = 20;
const MOST_PROPERTY_ROUNDS: usize = 16;

/// Local artifact caches searched for jars and POMs.
#[derive(Debug, Clone, Default)]
pub(crate) struct LocalRepo {
    /// Standard Maven-layout roots (`<group/path>/<artifact>/<version>/<artifact>-<version>.jar`),
    /// such as `~/.m2/repository` and Amper's `.m2.cache`.
    pub(crate) maven_roots: Vec<PathBuf>,
    /// Gradle cache root (`~/.gradle/caches/modules-2/files-2.1`).
    pub(crate) gradle_files: Option<PathBuf>,
    /// Ivy cache root (`~/.ivy2/cache`).
    pub(crate) ivy_cache: Option<PathBuf>,
    /// Extra directories (e.g. Bazel `external/` or Ant `lib/`) searched for `<artifact>-<version>.jar`.
    pub(crate) extra_jar_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Coord {
    pub(crate) group: String,
    pub(crate) artifact: String,
    pub(crate) version: String,
    pub(crate) extension: String,
    pub(crate) classifier: String,
}

impl Coord {
    pub(crate) fn parse(spec: &str) -> Option<Coord> {
        let parts: Vec<&str> = spec.split(':').map(str::trim).collect();
        let (extension, classifier, version) = match parts.as_slice() {
            [_, _, version] => ("jar", "", *version),
            [_, _, ext, version] => (*ext, "", *version),
            [_, _, ext, cls, version] => (*ext, *cls, *version),
            _ => return None,
        };
        if parts[0].is_empty() || parts[1].is_empty() || version.is_empty() {
            return None;
        }
        Some(Coord {
            group: parts[0].to_owned(),
            artifact: parts[1].to_owned(),
            version: version.to_owned(),
            extension: extension.to_owned(),
            classifier: classifier.to_owned(),
        })
    }

    pub(crate) fn new(group: impl Into<String>, artifact: impl Into<String>, version: impl Into<String>) -> Coord {
        Coord {
            group: group.into(),
            artifact: artifact.into(),
            version: version.into(),
            extension: "jar".to_owned(),
            classifier: String::new(),
        }
    }

    fn identity(&self) -> (String, String, String) {
        (
            self.group.clone(),
            self.artifact.clone(),
            self.classifier.clone(),
        )
    }

    pub(crate) fn display_name(&self) -> String {
        if self.classifier.is_empty() {
            format!("{}:{}:{}", self.group, self.artifact, self.version)
        } else {
            format!(
                "{}:{}:{}:{}",
                self.group, self.artifact, self.version, self.classifier
            )
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Resolved {
    pub(crate) libraries: Vec<LibraryData>,
    pub(crate) missing: Vec<(String, String)>,
}

type Exclusions = Rc<Vec<(String, String)>>;

#[derive(Clone, Debug)]
struct PomDep {
    group: String,
    artifact: String,
    version: Option<String>,
    extension: String,
    classifier: String,
    scope: Option<String>,
    optional: bool,
    exclusions: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
struct Pom {
    packaging: String,
    parent: Option<(String, String, String)>,
    properties: Vec<(String, String)>,
    dependencies: Vec<PomDep>,
    managed: Vec<PomDep>,
}

#[derive(Default, Debug)]
struct EffectivePom {
    packaging: String,
    dependencies: Vec<PomDep>,
    managed: Vec<PomDep>,
}

impl LocalRepo {
    /// Local caches present on this machine.
    pub(crate) fn user() -> LocalRepo {
        let mut maven_roots = vec![crate::maven_settings::local_repository()];
        if let Some(amper) = std::env::var_os("AMPER_CACHE_ROOT").filter(|v| !v.is_empty()) {
            let root = PathBuf::from(amper);
            for sub in [".m2.cache", "m2", ""] {
                let candidate = if sub.is_empty() { root.clone() } else { root.join(sub) };
                if candidate.is_dir() && !maven_roots.contains(&candidate) {
                    maven_roots.push(candidate);
                }
            }
        }
        if let Some(cache) = dirs::cache_dir() {
            for candidate in [
                cache.join("JetBrains/Amper/.m2.cache"),
                cache.join("JetBrains/Amper/m2"),
                cache.join("coursier/v1/https/repo1.maven.org/maven2"),
            ] {
                if candidate.is_dir() && !maven_roots.contains(&candidate) {
                    maven_roots.push(candidate);
                }
            }
        }
        if let Some(home) = dirs::home_dir() {
            for candidate in [
                home.join(".cache/JetBrains/Amper/.m2.cache"),
                home.join(".cache/JetBrains/Amper/m2"),
                home.join(".cache/coursier/v1/https/repo1.maven.org/maven2"),
            ] {
                if candidate.is_dir() && !maven_roots.contains(&candidate) {
                    maven_roots.push(candidate);
                }
            }
        }
        let gradle_home = std::env::var_os("GRADLE_USER_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".gradle")));
        let gradle_files = gradle_home.map(|h| h.join("caches/modules-2/files-2.1"));
        let ivy_cache = dirs::home_dir().map(|h| h.join(".ivy2/cache"));
        LocalRepo {
            maven_roots,
            gradle_files,
            ivy_cache,
            extra_jar_dirs: Vec::new(),
        }
    }

    /// Reads managed versions from a list of BOM coordinates (`group:artifact:version`).
    pub(crate) fn bom_versions(&self, boms: &[Coord]) -> FxHashMap<(String, String), String> {
        let mut versions = FxHashMap::default();
        for bom in boms {
            if let Some(eff) = self.effective(&bom.group, &bom.artifact, &bom.version, 0) {
                for dep in eff.managed {
                    if let Some(ver) = dep.version.filter(|v| !v.is_empty() && !v.contains("${")) {
                        versions
                            .entry((dep.group, dep.artifact))
                            .or_insert(ver);
                    }
                }
            }
        }
        versions
    }

    /// Resolves `wanted` coordinates and their transitive compile/runtime dependencies from local caches.
    pub(crate) fn resolve(&self, wanted: Vec<Coord>) -> Resolved {
        let mut resolved = Resolved::default();
        let mut seen = FxHashSet::default();
        let none: Exclusions = Rc::default();
        let mut level: Vec<(Coord, Exclusions)> =
            wanted.into_iter().map(|c| (c, none.clone())).collect();
        while !level.is_empty() {
            let mut next = Vec::new();
            for (coord, exclusions) in level {
                if !seen.insert(coord.identity()) {
                    continue;
                }
                let pom = self.effective(&coord.group, &coord.artifact, &coord.version, 0);
                let packaging = pom.as_ref().map_or("", |p| p.packaging.as_str());
                let jar = self.find_file(&coord, &coord.classifier, &coord.extension);
                let needs_jar = packaging != "pom" && coord.extension != "pom";
                if jar.is_none() && needs_jar {
                    resolved
                        .missing
                        .push((coord.group.clone(), coord.artifact.clone()));
                }
                if let Some(jar) = jar.filter(|_| coord.extension == "jar") {
                    let sources = self
                        .find_file(&coord, "sources", "jar")
                        .or_else(|| crate::sources::local_sources(&jar));
                    resolved.libraries.push(LibraryData {
                        name: coord.display_name(),
                        jar,
                        sources,
                    });
                }
                let Some(pom) = pom else { continue };
                for dep in &pom.dependencies {
                    let included_scope = matches!(
                        dep.scope.as_deref(),
                        None | Some("compile" | "runtime")
                    );
                    let excluded = exclusions.iter().any(|(g, a)| {
                        (g == "*" || *g == dep.group) && (a == "*" || *a == dep.artifact)
                    });
                    if !included_scope || dep.optional || excluded {
                        continue;
                    }
                    let below: Exclusions = if dep.exclusions.is_empty() {
                        exclusions.clone()
                    } else {
                        Rc::new([&exclusions[..], &dep.exclusions[..]].concat())
                    };
                    let version = dep
                        .version
                        .as_deref()
                        .unwrap_or("")
                        .trim_matches(['[', ']'])
                        .to_owned();
                    if version.is_empty() || version.contains("${") {
                        continue;
                    }
                    next.push((
                        Coord {
                            group: dep.group.clone(),
                            artifact: dep.artifact.clone(),
                            version,
                            extension: dep.extension.clone(),
                            classifier: dep.classifier.clone(),
                        },
                        below,
                    ));
                }
            }
            level = next;
        }
        resolved
    }

    pub(crate) fn find_file(
        &self,
        coord: &Coord,
        classifier: &str,
        extension: &str,
    ) -> Option<PathBuf> {
        let suffix = if classifier.is_empty() {
            String::new()
        } else {
            format!("-{classifier}")
        };
        let filename = format!("{}-{}{suffix}.{extension}", coord.artifact, coord.version);
        let group_rel = coord.group.replace('.', "/");
        for root in &self.maven_roots {
            let candidate = root
                .join(&group_rel)
                .join(&coord.artifact)
                .join(&coord.version)
                .join(&filename);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        if let Some(gradle) = &self.gradle_files {
            let dir = gradle
                .join(&coord.group)
                .join(&coord.artifact)
                .join(&coord.version);
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let candidate = entry.path().join(&filename);
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
        if let Some(ivy) = &self.ivy_cache {
            let base = ivy.join(&coord.group).join(&coord.artifact);
            let subdirs: &[&str] = if classifier == "sources" {
                &["sources", "jars"]
            } else if extension == "pom" {
                &["", "poms"]
            } else {
                &["jars", "bundles", "orbits", ""]
            };
            for sub in subdirs {
                let dir = if sub.is_empty() {
                    base.clone()
                } else {
                    base.join(sub)
                };
                let candidate = dir.join(&filename);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        for dir in &self.extra_jar_dirs {
            let candidate = dir.join(&filename);
            if candidate.is_file() {
                return Some(candidate);
            }
            // Bazel external repos sometimes use `<group>/<artifact>/<version>/<filename>`
            let nested = dir
                .join(&group_rel)
                .join(&coord.artifact)
                .join(&coord.version)
                .join(&filename);
            if nested.is_file() {
                return Some(nested);
            }
        }
        None
    }

    fn pom(&self, group: &str, artifact: &str, version: &str) -> Option<Pom> {
        let coord = Coord {
            group: group.to_owned(),
            artifact: artifact.to_owned(),
            version: version.to_owned(),
            extension: "pom".to_owned(),
            classifier: String::new(),
        };
        let path = self.find_file(&coord, "", "pom")?;
        let text = xml::read_lossy(&path)?;
        let root = xml::parse(&text)?;
        Some(Pom::from_xml(&root))
    }

    fn effective(
        &self,
        group: &str,
        artifact: &str,
        version: &str,
        depth: usize,
    ) -> Option<EffectivePom> {
        let mut chain = vec![self.pom(group, artifact, version)?];
        while let Some((pg, pa, pv)) = chain.last()?.parent.clone() {
            if chain.len() > MOST_LEVELS {
                return None;
            }
            chain.push(self.pom(&pg, &pa, &pv)?);
        }
        let mut props: FxHashMap<String, String> = FxHashMap::default();
        for pom in chain.iter().rev() {
            for (k, v) in &pom.properties {
                props.insert(k.clone(), v.clone());
            }
        }
        let parent = chain[0].parent.clone().unwrap_or_default();
        for (k, v) in [
            ("groupId", group),
            ("artifactId", artifact),
            ("version", version),
            ("parent.groupId", parent.0.as_str()),
            ("parent.version", parent.2.as_str()),
        ] {
            props.insert(format!("project.{k}"), v.to_owned());
            props.insert(format!("pom.{k}"), v.to_owned());
        }
        let mut eff = EffectivePom {
            packaging: chain[0].packaging.clone(),
            ..EffectivePom::default()
        };
        for m in chain.iter().flat_map(|p| &p.managed) {
            let m = m.interpolated(&props);
            if m.scope.as_deref() == Some("import") {
                if depth > MOST_LEVELS {
                    continue;
                }
                if let Some(ver) = &m.version {
                    if let Some(bom) = self.effective(&m.group, &m.artifact, ver, depth + 1) {
                        eff.managed.extend(bom.managed);
                    }
                }
            } else {
                eff.managed.push(m);
            }
        }
        for dep in chain.iter().flat_map(|p| &p.dependencies) {
            let mut dep = dep.interpolated(&props);
            if let Some(m) = eff.managed.iter().find(|m| {
                m.group == dep.group
                    && m.artifact == dep.artifact
                    && m.extension == dep.extension
                    && m.classifier == dep.classifier
            }) {
                if dep.version.is_none() {
                    dep.version = m.version.clone();
                }
                if dep.scope.is_none() {
                    dep.scope = m.scope.clone();
                }
                if dep.exclusions.is_empty() {
                    dep.exclusions = m.exclusions.clone();
                }
            }
            eff.dependencies.push(dep);
        }
        Some(eff)
    }
}

impl Pom {
    fn from_xml(root: &XmlNode) -> Pom {
        let packaging = root.child_text("packaging").unwrap_or("jar").to_owned();
        let parent = root.child("parent").and_then(|p| {
            Some((
                p.child_text("groupId")?.to_owned(),
                p.child_text("artifactId")?.to_owned(),
                p.child_text("version")?.to_owned(),
            ))
        });
        let properties = root
            .child("properties")
            .map(|props| {
                props
                    .children
                    .iter()
                    .map(|c| (c.name.clone(), c.text.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let read_deps = |node: &XmlNode| -> Vec<PomDep> {
            node.children_named("dependency")
                .filter_map(|d| {
                    let group = d.child_text("groupId")?.to_owned();
                    let artifact = d.child_text("artifactId")?.to_owned();
                    let version = d.child_text("version").map(str::to_owned);
                    let extension = match d.child_text("type").unwrap_or("jar") {
                        "bundle" | "eclipse-plugin" | "maven-plugin" | "test-jar" => "jar",
                        other => other,
                    }
                    .to_owned();
                    let classifier = d.child_text("classifier").unwrap_or("").to_owned();
                    let scope = d.child_text("scope").map(str::to_owned);
                    let optional = d.child_text("optional") == Some("true");
                    let exclusions = d
                        .child("exclusions")
                        .map(|ex| {
                            ex.children_named("exclusion")
                                .filter_map(|e| {
                                    Some((
                                        e.child_text("groupId")?.to_owned(),
                                        e.child_text("artifactId")?.to_owned(),
                                    ))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(PomDep {
                        group,
                        artifact,
                        version,
                        extension,
                        classifier,
                        scope,
                        optional,
                        exclusions,
                    })
                })
                .collect()
        };
        let dependencies = root
            .child("dependencies")
            .map(read_deps)
            .unwrap_or_default();
        let managed = root
            .path(&["dependencyManagement", "dependencies"])
            .map(read_deps)
            .unwrap_or_default();
        Pom {
            packaging,
            parent,
            properties,
            dependencies,
            managed,
        }
    }
}

impl PomDep {
    fn interpolated(&self, props: &FxHashMap<String, String>) -> PomDep {
        PomDep {
            group: expand_props(&self.group, props),
            artifact: expand_props(&self.artifact, props),
            version: self.version.as_deref().map(|v| expand_props(v, props)),
            extension: expand_props(&self.extension, props),
            classifier: expand_props(&self.classifier, props),
            scope: self.scope.as_deref().map(|s| expand_props(s, props)),
            optional: self.optional,
            exclusions: self
                .exclusions
                .iter()
                .map(|(g, a)| (expand_props(g, props), expand_props(a, props)))
                .collect(),
        }
    }
}

pub(crate) fn expand_props(text: &str, props: &FxHashMap<String, String>) -> String {
    let mut current = text.to_owned();
    for _ in 0..MOST_PROPERTY_ROUNDS {
        let mut out = String::with_capacity(current.len());
        let mut rest = current.as_str();
        let mut changed = false;
        while let Some(idx) = rest.find("${") {
            out.push_str(&rest[..idx]);
            let after = &rest[idx + 2..];
            let Some(end) = after.find('}') else {
                out.push_str(&rest[idx..]);
                rest = "";
                break;
            };
            let key = &after[..end];
            if let Some(val) = props.get(key) {
                out.push_str(val);
                changed = true;
            } else {
                out.push_str("${");
                out.push_str(key);
                out.push('}');
            }
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        current = out;
        if !changed {
            break;
        }
    }
    current
}

/// Inserts a library into `graph.libraries` (deduplicating by jar path) and returns its `LibraryId`.
pub(crate) fn intern_library(graph: &mut ProjectGraph, lib: LibraryData) -> LibraryId {
    if let Some(pos) = graph.libraries.iter().position(|l| l.jar == lib.jar) {
        if graph.libraries[pos].sources.is_none() && lib.sources.is_some() {
            graph.libraries[pos].sources = lib.sources;
        }
        return LibraryId(pos as u32);
    }
    let id = LibraryId(graph.libraries.len() as u32);
    graph.libraries.push(lib);
    id
}

/// Interns a jar path on disk into `graph.libraries`.
pub(crate) fn intern_jar(graph: &mut ProjectGraph, jar: PathBuf) -> LibraryId {
    let name = jar
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let sources = crate::sources::local_sources(&jar);
    intern_library(graph, LibraryData { name, jar, sources })
}

/// Parses a Java version string (`"1.8"`, `"8"`, `"17"`, `"21"`) into its feature version number.
pub(crate) fn parse_java_release(s: &str) -> Option<u32> {
    let s = s.trim().trim_matches(['"', '\'']);
    let s = s.strip_prefix("1.").unwrap_or(s);
    let digits = s.split(|c: char| !c.is_ascii_digit()).next()?;
    let n: u32 = digits.parse().ok()?;
    (5..=99).contains(&n).then_some(n)
}

/// Infers a Java/Kotlin package root from a source file by reading its `package ...` declaration
/// and stripping matching path segments from its parent directory.
pub(crate) fn source_root_for_file(file: &Path, fallback_root: &Path) -> PathBuf {
    let Some(parent) = file.parent() else {
        return fallback_root.to_path_buf();
    };
    if let Ok(content) = std::fs::read_to_string(file) {
        if let Some(pkg) = parse_package_decl(&content) {
            let segments: Vec<&str> = pkg.split('.').filter(|s| !s.is_empty()).collect();
            let mut dir = parent;
            let mut matched = true;
            for seg in segments.iter().rev() {
                if dir.file_name().and_then(|n| n.to_str()) == Some(*seg) {
                    match dir.parent() {
                        Some(p) => dir = p,
                        None => {
                            matched = false;
                            break;
                        }
                    }
                } else {
                    matched = false;
                    break;
                }
            }
            if matched && dir.starts_with(fallback_root) {
                return dir.to_path_buf();
            }
        }
    }
    fallback_root.to_path_buf()
}

/// Reads a `package com.example.foo;` or `package com.example.foo` header from the top of a file.
pub(crate) fn parse_package_decl(content: &str) -> Option<String> {
    let mut in_block_comment = false;
    for line in content.lines().take(60) {
        let mut s = line.trim();
        loop {
            if in_block_comment {
                if let Some(idx) = s.find("*/") {
                    s = s[idx + 2..].trim_start();
                    in_block_comment = false;
                } else {
                    s = "";
                    break;
                }
            } else if let Some(rest) = s.strip_prefix("/*") {
                if let Some(idx) = rest.find("*/") {
                    s = rest[idx + 2..].trim_start();
                } else {
                    in_block_comment = true;
                    s = "";
                    break;
                }
            } else {
                break;
            }
        }
        if s.is_empty() || s.starts_with("//") {
            continue;
        }
        if let Some(rest) = s.strip_prefix("package") {
            if rest.starts_with(char::is_whitespace) {
                let rest = rest.trim_start();
                let end = rest
                    .find(|c: char| !(c.is_alphanumeric() || c == '.' || c == '_' || c == '$'))
                    .unwrap_or(rest.len());
                let pkg = &rest[..end];
                if !pkg.is_empty() {
                    return Some(pkg.to_owned());
                }
            }
        }
        // Stop once we hit imports or declarations
        if s.starts_with("import ")
            || s.starts_with("public ")
            || s.starts_with("class ")
            || s.starts_with("interface ")
            || s.starts_with("enum ")
            || s.starts_with("record ")
            || s.starts_with("fun ")
            || s.starts_with("object ")
            || s.starts_with("sealed ")
            || s.starts_with("data ")
        {
            return None;
        }
    }
    None
}

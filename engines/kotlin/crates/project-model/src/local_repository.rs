//! semadex: libraries by their Maven coordinates, with everything they need,
//! from what Maven, Gradle and Kotlin's script runner downloaded to this
//! machine. Nothing is fetched.

use std::path::PathBuf;
use std::rc::Rc;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::Library;
use crate::maven::{MOST_PROPERTY_ROUNDS, child, children, text, text_of};

/// Parents of a POM, or BOMs that import BOMs, followed no further.
const MOST_LEVELS: usize = 20;

/// Where downloads are kept.
#[derive(Default, Clone)]
pub(crate) struct LocalRepository {
    /// `~/.m2/repository`.
    pub(crate) maven: Option<PathBuf>,
    /// `~/.gradle`.
    pub(crate) gradle_home: Option<PathBuf>,
    /// Extra Maven-layout caches (Amper `.m2.cache`, Coursier).
    pub(crate) extra_maven: Vec<PathBuf>,
    /// `~/.ivy2/cache`.
    pub(crate) ivy_cache: Option<PathBuf>,
    /// Extra directories (e.g. Bazel `external/` or Ant `lib/`) containing jars.
    pub(crate) extra_jar_dirs: Vec<PathBuf>,
}

/// `group:artifact:version`, with `:extension` and `:classifier` before the
/// version if given.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Coordinates {
    pub(crate) group: String,
    pub(crate) artifact: String,
    pub(crate) version: String,
    extension: String,
    classifier: String,
}

impl Coordinates {
    pub(crate) fn new(
        group: impl Into<String>,
        artifact: impl Into<String>,
        version: impl Into<String>,
    ) -> Coordinates {
        Coordinates {
            group: group.into(),
            artifact: artifact.into(),
            version: version.into(),
            extension: "jar".to_owned(),
            classifier: String::new(),
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Coordinates> {
        let parts: Vec<&str> = text.split(':').map(str::trim).collect();
        let (extension, classifier, version) = match parts[..] {
            [_, _, version] => ("jar", "", version),
            [_, _, extension, version] => (extension, "", version),
            [_, _, extension, classifier, version] => (extension, classifier, version),
            _ => return None,
        };
        let all_there = parts.iter().take(2).all(|part| !part.is_empty()) && !version.is_empty();
        all_there.then(|| Coordinates {
            group: parts[0].to_owned(),
            artifact: parts[1].to_owned(),
            version: version.to_owned(),
            extension: extension.to_owned(),
            classifier: classifier.to_owned(),
        })
    }

    pub(crate) fn shown(&self) -> String {
        format!("{}:{}:{}", self.group, self.artifact, self.version)
    }

    /// Two versions of the same are never both on a classpath.
    fn identity(&self) -> (String, String, String) {
        let Coordinates {
            group,
            artifact,
            classifier,
            ..
        } = self.clone();
        (group, artifact, classifier)
    }
}

/// The classpath of some coordinates.
#[derive(Default, Debug)]
pub(crate) struct Resolved {
    pub(crate) libraries: Vec<Library>,
    /// `group:artifact:version` of what isn't on this machine.
    pub(crate) missing: Vec<String>,
}

/// `group:artifact`, `*` for any.
type Exclusions = Rc<Vec<(String, String)>>;

#[derive(Clone, Debug)]
struct Dependency {
    group: String,
    artifact: String,
    version: Option<String>,
    extension: String,
    classifier: String,
    scope: Option<String>,
    optional: bool,
    exclusions: Vec<(String, String)>,
}

/// A POM as written.
#[derive(Clone, Debug)]
struct Pom {
    packaging: String,
    /// Group, artifact and version of its `<parent>`.
    parent: Option<(String, String, String)>,
    properties: Vec<(String, String)>,
    dependencies: Vec<Dependency>,
    managed: Vec<Dependency>,
}

/// A POM with what it inherits, placeholders replaced.
#[derive(Default, Debug)]
struct Effective {
    packaging: String,
    dependencies: Vec<Dependency>,
    managed: Vec<Dependency>,
}

impl LocalRepository {
    /// Local caches present on this machine (Maven, Gradle, Amper, Ivy, Coursier).
    pub(crate) fn of_user() -> LocalRepository {
        let places = crate::standard_library::Places::of_user();
        let mut extra_maven = Vec::new();
        if let Some(amper) = std::env::var_os("AMPER_CACHE_ROOT").filter(|v| !v.is_empty()) {
            let root = PathBuf::from(amper);
            for sub in [".m2.cache", "m2", ""] {
                let cand = if sub.is_empty() {
                    root.clone()
                } else {
                    root.join(sub)
                };
                if cand.is_dir() && !extra_maven.contains(&cand) {
                    extra_maven.push(cand);
                }
            }
        }
        if let Some(cache) = crate::user_directories::cache() {
            for cand in [
                cache.join("JetBrains/Amper/.m2.cache"),
                cache.join("JetBrains/Amper/m2"),
                cache.join("coursier/v1/https/repo1.maven.org/maven2"),
            ] {
                if cand.is_dir() && !extra_maven.contains(&cand) {
                    extra_maven.push(cand);
                }
            }
        }
        let home = crate::user_directories::home();
        if let Some(ref home) = home {
            for cand in [
                home.join("Library/Caches/JetBrains/Amper/.m2.cache"),
                home.join("Library/Caches/JetBrains/Amper/m2"),
                home.join("Library/Caches/Coursier/v1/https/repo1.maven.org/maven2"),
            ] {
                if cand.is_dir() && !extra_maven.contains(&cand) {
                    extra_maven.push(cand);
                }
            }
        }
        LocalRepository {
            maven: places.maven_repository,
            gradle_home: places.gradle_home,
            extra_maven,
            ivy_cache: home.map(|h| h.join(".ivy2/cache")),
            extra_jar_dirs: Vec::new(),
        }
    }

    /// Reads managed versions from a list of BOM coordinates.
    pub(crate) fn bom_versions(&self, boms: &[Coordinates]) -> FxHashMap<(String, String), String> {
        let mut versions = FxHashMap::default();
        for bom in boms {
            if let Some(eff) = self.effective(&bom.group, &bom.artifact, &bom.version, 0) {
                for dep in eff.managed {
                    if let Some(ver) = dep.version.filter(|v| !v.is_empty() && !v.contains("${")) {
                        versions.entry((dep.group, dep.artifact)).or_insert(ver);
                    }
                }
            }
        }
        versions
    }

    /// `wanted` and all it needs to run, the nearest version of each: as
    /// Maven chooses, which the script runner asks.
    pub(crate) fn resolve(&self, wanted: Vec<Coordinates>) -> Resolved {
        self.resolve_inner(wanted, true)
    }

    /// Like [`resolve`], but treats a jar found without an accompanying `.pom`
    /// (e.g. Ivy cache or Bazel external jar) as resolved rather than missing.
    pub(crate) fn resolve_artifacts(&self, wanted: Vec<Coordinates>) -> Resolved {
        self.resolve_inner(wanted, false)
    }

    fn resolve_inner(&self, wanted: Vec<Coordinates>, require_pom: bool) -> Resolved {
        let mut resolved = Resolved::default();
        let mut seen = FxHashSet::default();
        let none: Exclusions = Rc::default();
        let mut level: Vec<(Coordinates, Exclusions)> = wanted
            .into_iter()
            .map(|wanted| (wanted, none.clone()))
            .collect();
        while !level.is_empty() {
            let mut next = Vec::new();
            for (at, exclusions) in level {
                if !seen.insert(at.identity()) {
                    continue;
                }
                let pom = self.effective(&at.group, &at.artifact, &at.version, 0);
                let packaging = pom.as_ref().map_or("", |pom| pom.packaging.as_str());
                let jar = self.file(&at, &at.classifier, &at.extension);
                let needs_jar = packaging != "pom" && at.extension != "pom";
                if (require_pom && pom.is_none()) || (jar.is_none() && needs_jar) {
                    resolved.missing.push(at.shown());
                }
                if let Some(jar) = jar.filter(|_| at.extension == "jar") {
                    resolved.libraries.push(Library {
                        coordinates: Some(at.shown()),
                        jar,
                        sources_jar: self.file(&at, "sources", "jar"),
                    });
                }
                let Some(pom) = pom else { continue };
                for dependency in &pom.dependencies {
                    let runs = matches!(
                        dependency.scope.as_deref(),
                        None | Some("compile" | "runtime")
                    );
                    let excluded = exclusions.iter().any(|(group, artifact)| {
                        (group == "*" || *group == dependency.group)
                            && (artifact == "*" || *artifact == dependency.artifact)
                    });
                    if !runs || dependency.optional || excluded {
                        continue;
                    }
                    let below: Exclusions = match dependency.exclusions.is_empty() {
                        true => exclusions.clone(),
                        false => Rc::new([&exclusions[..], &dependency.exclusions[..]].concat()),
                    };
                    let version = dependency.version.clone().unwrap_or_default();
                    if version.is_empty() || version.contains("${") {
                        continue;
                    }
                    next.push((
                        Coordinates {
                            group: dependency.group.clone(),
                            artifact: dependency.artifact.clone(),
                            // `[1.2]` is exactly that one. Of a range it isn't
                            // known what was chosen, so it isn't found.
                            version: version.trim_matches(['[', ']']).to_owned(),
                            extension: dependency.extension.clone(),
                            classifier: dependency.classifier.clone(),
                        },
                        below,
                    ));
                }
            }
            level = next;
        }
        resolved
    }

    fn file(&self, of: &Coordinates, classifier: &str, extension: &str) -> Option<PathBuf> {
        let suffix = match classifier {
            "" => String::new(),
            classifier => format!("-{classifier}"),
        };
        let Coordinates {
            group,
            artifact,
            version,
            ..
        } = of;
        let name = format!("{artifact}-{version}{suffix}.{extension}");
        let group_rel = group.replace('.', "/");
        for maven in self.maven.iter().chain(&self.extra_maven) {
            let candidate = maven
                .join(&group_rel)
                .join(artifact)
                .join(version)
                .join(&name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        // Each file is in a directory named by its hash.
        if let Some(gradle_home) = &self.gradle_home {
            let cache = gradle_home.join("caches/modules-2/files-2.1");
            let version_dir = cache.join(group).join(artifact).join(version);
            if let Ok(entries) = std::fs::read_dir(version_dir) {
                for entry in entries.filter_map(Result::ok) {
                    let candidate = entry.path().join(&name);
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
        if let Some(ivy) = &self.ivy_cache {
            let base = ivy.join(group).join(artifact);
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
                let candidate = dir.join(&name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        for dir in &self.extra_jar_dirs {
            let candidate = dir.join(&name);
            if candidate.is_file() {
                return Some(candidate);
            }
            let nested = dir
                .join(&group_rel)
                .join(artifact)
                .join(version)
                .join(&name);
            if nested.is_file() {
                return Some(nested);
            }
        }
        None
    }

    fn pom(&self, group: &str, artifact: &str, version: &str) -> Option<Pom> {
        let at = Coordinates {
            group: group.to_owned(),
            artifact: artifact.to_owned(),
            version: version.to_owned(),
            extension: String::new(),
            classifier: String::new(),
        };
        let text = std::fs::read_to_string(self.file(&at, "", "pom")?).ok()?;
        Pom::parse(&text)
    }

    /// `None` when it, a parent or a BOM isn't here.
    fn effective(
        &self,
        group: &str,
        artifact: &str,
        version: &str,
        depth: usize,
    ) -> Option<Effective> {
        let mut chain = vec![self.pom(group, artifact, version)?];
        while let Some((group, artifact, version)) = chain.last()?.parent.clone() {
            if chain.len() > MOST_LEVELS {
                return None;
            }
            chain.push(self.pom(&group, &artifact, &version)?);
        }
        let mut values: FxHashMap<String, String> = FxHashMap::default();
        for pom in chain.iter().rev() {
            values.extend(pom.properties.iter().cloned());
        }
        let own_parent = chain[0].parent.clone().unwrap_or_default();
        for (name, value) in [
            ("groupId", group),
            ("artifactId", artifact),
            ("version", version),
            ("parent.groupId", &own_parent.0),
            ("parent.version", &own_parent.2),
        ] {
            values.insert(format!("project.{name}"), value.to_owned());
            values.insert(format!("pom.{name}"), value.to_owned());
        }
        let mut effective = Effective {
            packaging: chain[0].packaging.clone(),
            ..Effective::default()
        };
        for managed in chain.iter().flat_map(|pom| &pom.managed) {
            let managed = managed.interpolated(&values);
            let is_bom = managed.scope.as_deref() == Some("import");
            if !is_bom {
                effective.managed.push(managed);
                continue;
            }
            if depth > MOST_LEVELS {
                return None;
            }
            let version = managed.version.unwrap_or_default();
            let bom = self.effective(&managed.group, &managed.artifact, &version, depth + 1)?;
            effective.managed.extend(bom.managed);
        }
        // The first that manages a dependency decides.
        for dependency in chain.iter().flat_map(|pom| &pom.dependencies) {
            let mut dependency = dependency.interpolated(&values);
            let managed = effective
                .managed
                .iter()
                .find(|managed| managed.is_of(&dependency));
            if let Some(managed) = managed {
                dependency.version = dependency.version.or_else(|| managed.version.clone());
                dependency.scope = dependency.scope.or_else(|| managed.scope.clone());
                dependency
                    .exclusions
                    .extend(managed.exclusions.iter().cloned());
            }
            effective.dependencies.push(dependency);
        }
        Some(effective)
    }
}

impl Pom {
    fn parse(contents: &str) -> Option<Pom> {
        let document = roxmltree::Document::parse(contents).ok()?;
        let project = document.root_element();
        let parent = child(project, "parent").and_then(|parent| {
            Some((
                text_of(parent, "groupId")?,
                text_of(parent, "artifactId")?,
                text_of(parent, "version")?,
            ))
        });
        let dependencies_of = |section: Option<roxmltree::Node>| -> Vec<Dependency> {
            section
                .and_then(|section| child(section, "dependencies"))
                .into_iter()
                .flat_map(|dependencies| children(dependencies, "dependency"))
                .filter_map(Dependency::of)
                .collect()
        };
        Some(Pom {
            packaging: text_of(project, "packaging").unwrap_or_default(),
            parent,
            properties: child(project, "properties")
                .into_iter()
                .flat_map(|properties| properties.children().filter(roxmltree::Node::is_element))
                .map(|property| {
                    let name = property.tag_name().name().to_owned();
                    (name, text(property).unwrap_or_default())
                })
                .collect(),
            dependencies: dependencies_of(Some(project)),
            managed: dependencies_of(child(project, "dependencyManagement")),
        })
    }
}

impl Dependency {
    fn of(node: roxmltree::Node) -> Option<Dependency> {
        let exclusions = child(node, "exclusions")
            .into_iter()
            .flat_map(|exclusions| children(exclusions, "exclusion"))
            .filter_map(|exclusion| {
                Some((
                    text_of(exclusion, "groupId")?,
                    text_of(exclusion, "artifactId").unwrap_or_else(|| "*".to_owned()),
                ))
            })
            .collect();
        Some(Dependency {
            group: text_of(node, "groupId")?,
            artifact: text_of(node, "artifactId")?,
            version: text_of(node, "version"),
            extension: text_of(node, "type").unwrap_or_else(|| "jar".to_owned()),
            classifier: text_of(node, "classifier").unwrap_or_default(),
            scope: text_of(node, "scope"),
            optional: text_of(node, "optional").as_deref() == Some("true"),
            exclusions,
        })
    }

    fn is_of(&self, other: &Dependency) -> bool {
        self.group == other.group
            && self.artifact == other.artifact
            && self.classifier == other.classifier
            && self.extension == other.extension
    }

    fn interpolated(&self, values: &FxHashMap<String, String>) -> Dependency {
        Dependency {
            group: interpolate(&self.group, values),
            artifact: interpolate(&self.artifact, values),
            version: self.version.as_ref().map(|text| interpolate(text, values)),
            classifier: interpolate(&self.classifier, values),
            ..self.clone()
        }
    }
}

/// `text` with each `${name}` that has a value replaced.
fn interpolate(text: &str, values: &FxHashMap<String, String>) -> String {
    let mut text = text.to_owned();
    for _ in 0..MOST_PROPERTY_ROUNDS {
        let name = text
            .find("${")
            .and_then(|start| Some((start, start + text[start..].find('}')?)));
        let Some((start, end)) = name else { break };
        let Some(value) = values.get(&text[start + 2..end]) else {
            break;
        };
        text.replace_range(start..=end, value);
    }
    text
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

pub(crate) fn parse_java_release(s: &str) -> Option<u32> {
    let s = s.trim().trim_matches(['"', '\'']);
    let s = s.strip_prefix("1.").unwrap_or(s);
    let digits = s.split(|c: char| !c.is_ascii_digit()).next()?;
    let n: u32 = digits.parse().ok()?;
    (5..=99).contains(&n).then_some(n)
}

pub(crate) fn local_sources_jar(jar: &std::path::Path) -> Option<PathBuf> {
    let stem = jar.file_stem()?.to_string_lossy();
    let sibling = jar.with_file_name(format!("{stem}-sources.jar"));
    sibling.is_file().then_some(sibling)
}

pub(crate) fn source_root_for_file(file: &std::path::Path, fallback_root: &std::path::Path) -> PathBuf {
    let Some(parent) = file.parent() else {
        return fallback_root.to_path_buf();
    };
    if let Ok(content) = std::fs::read_to_string(file)
        && let Some(pkg) = parse_package_decl(&content)
    {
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
    fallback_root.to_path_buf()
}

fn parse_package_decl(content: &str) -> Option<String> {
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
        if let Some(rest) = s.strip_prefix("package")
            && rest.starts_with(char::is_whitespace)
        {
            let rest = rest.trim_start();
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '.' || c == '_' || c == '$'))
                .unwrap_or(rest.len());
            let pkg = &rest[..end];
            if !pkg.is_empty() {
                return Some(pkg.to_owned());
            }
        }
        if s.starts_with("import ")
            || s.starts_with("public ")
            || s.starts_with("class ")
            || s.starts_with("interface ")
            || s.starts_with("enum ")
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

    /// A repository with these artifacts: coordinates and what their POM
    /// holds besides them. `pom` ones have no jar.
    fn repository(name: &str, artifacts: &[(&str, &str)]) -> (PathBuf, LocalRepository) {
        let root = std::env::temp_dir().join(format!("ka-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (coordinates, rest) in artifacts {
            let at = Coordinates::parse(coordinates).unwrap();
            let folder = root.join(at.group.replace('.', "/")).join(&at.artifact);
            let folder = folder.join(&at.version);
            std::fs::create_dir_all(&folder).unwrap();
            let file = folder.join(format!("{}-{}", at.artifact, at.version));
            let file = file.to_str().unwrap();
            let pom =
                format!("<project xmlns=\"http://maven.apache.org/POM/4.0.0\">{rest}</project>");
            std::fs::write(format!("{file}.pom"), pom).unwrap();
            if !rest.contains("<packaging>pom") {
                std::fs::write(format!("{file}.jar"), "").unwrap();
            }
        }
        let repository = LocalRepository {
            maven: Some(root.clone()),
            gradle_home: None,
            ..LocalRepository::default()
        };
        (root, repository)
    }

    fn dependency(coordinates: &str, rest: &str) -> String {
        let parts: Vec<&str> = coordinates.split(':').collect();
        let version = match parts.get(2) {
            Some(version) => format!("<version>{version}</version>"),
            None => String::new(),
        };
        let (group, artifact) = (parts[0], parts[1]);
        format!(
            "<dependency><groupId>{group}</groupId><artifactId>{artifact}</artifactId>{version}{rest}</dependency>"
        )
    }

    fn resolved(repository: &LocalRepository, wanted: &str) -> (Vec<String>, Vec<String>) {
        let found = repository.resolve(vec![Coordinates::parse(wanted).unwrap()]);
        let libraries = found.libraries.into_iter();
        (
            libraries
                .filter_map(|library| library.coordinates)
                .collect(),
            found.missing,
        )
    }

    #[test]
    fn a_library_brings_what_it_needs_to_run() {
        let needs = [
            dependency("a:near:1", ""),
            dependency("a:runtime:1", "<scope>runtime</scope>"),
            dependency("a:tests:1", "<scope>test</scope>"),
            dependency("a:maybe:1", "<optional>true</optional>"),
            dependency(
                "a:far:1",
                "<exclusions><exclusion><groupId>a</groupId><artifactId>unwanted</artifactId></exclusion></exclusions>",
            ),
        ];
        let far = [
            dependency("a:near:2", ""),
            dependency("a:unwanted:1", ""),
            dependency("a:gone:3", ""),
        ];
        let (root, repository) = repository(
            "transitive",
            &[
                (
                    "a:lib:1",
                    &format!("<dependencies>{}</dependencies>", needs.concat()),
                ),
                ("a:near:1", ""),
                ("a:near:2", ""),
                ("a:runtime:1", ""),
                (
                    "a:far:1",
                    &format!("<dependencies>{}</dependencies>", far.concat()),
                ),
                ("a:unwanted:1", ""),
            ],
        );
        let (libraries, missing) = resolved(&repository, "a:lib:1");
        assert_eq!(libraries, ["a:lib:1", "a:near:1", "a:runtime:1", "a:far:1"]);
        assert_eq!(missing, ["a:gone:3"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn versions_come_from_parents_and_boms() {
        let managed = |rest: &str| {
            format!(
                "<dependencyManagement><dependencies>{rest}</dependencies></dependencyManagement>"
            )
        };
        let parent = "<parent><groupId>a</groupId><artifactId>parent</artifactId><version>5</version></parent>";
        let bom = dependency(
            "a:bom:${bom.version}",
            "<type>pom</type><scope>import</scope>",
        );
        let uses = [
            dependency("a:by-parent", ""),
            dependency("a:by-bom", ""),
            dependency("${project.groupId}:sibling:${project.version}", ""),
        ];
        let (root, repository) = repository(
            "managed",
            &[
                (
                    "a:lib:7",
                    &format!("{parent}<dependencies>{}</dependencies>", uses.concat()),
                ),
                (
                    "a:parent:5",
                    &format!(
                        "<packaging>pom</packaging><properties><bom.version>3</bom.version></properties>{}",
                        managed(&(bom + &dependency("a:by-parent:4", "")))
                    ),
                ),
                (
                    "a:bom:3",
                    &format!(
                        "<packaging>pom</packaging>{}",
                        managed(&dependency("a:by-bom:6", ""))
                    ),
                ),
                ("a:by-parent:4", ""),
                ("a:by-bom:6", ""),
                ("a:sibling:7", ""),
            ],
        );
        let (libraries, missing) = resolved(&repository, "a:lib:7");
        assert_eq!(
            libraries,
            ["a:lib:7", "a:by-parent:4", "a:by-bom:6", "a:sibling:7"]
        );
        assert!(missing.is_empty(), "{missing:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }
}

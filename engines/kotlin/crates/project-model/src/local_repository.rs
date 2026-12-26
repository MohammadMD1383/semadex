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
#[derive(Default)]
pub(crate) struct LocalRepository {
    /// `~/.m2/repository`.
    pub(crate) maven: Option<PathBuf>,
    /// `~/.gradle`.
    pub(crate) gradle_home: Option<PathBuf>,
}

/// `group:artifact:version`, with `:extension` and `:classifier` before the
/// version if given.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Coordinates {
    group: String,
    artifact: String,
    version: String,
    extension: String,
    classifier: String,
}

impl Coordinates {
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

    fn shown(&self) -> String {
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
    /// `wanted` and all it needs to run, the nearest version of each: as
    /// Maven chooses, which the script runner asks.
    pub(crate) fn resolve(&self, wanted: Vec<Coordinates>) -> Resolved {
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
                if pom.is_none() || jar.is_none() && needs_jar {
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
        let in_maven = self.maven.as_ref().map(|maven| {
            let folder = maven.join(group.replace('.', "/"));
            folder.join(artifact).join(version).join(&name)
        });
        if let Some(file) = in_maven.filter(|file| file.is_file()) {
            return Some(file);
        }
        // Each file is in a directory named by its hash.
        let cache = self
            .gradle_home
            .as_ref()?
            .join("caches/modules-2/files-2.1");
        let version = cache.join(group).join(artifact).join(version);
        std::fs::read_dir(version)
            .ok()?
            .filter_map(Result::ok)
            .map(|hash| hash.path().join(&name))
            .find(|file| file.is_file())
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

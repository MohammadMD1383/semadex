//! semadex: which modules' builds write sources, read from the build files'
//! text: for a build that can't be asked.

use std::path::{Path, PathBuf};

use rustc_hash::FxHashSet;

/// What a build file that has sources written mentions.
const GENERATORS: [&str; 8] = [
    "ksp",
    "kapt",
    "protobuf",
    "sqldelight",
    "apollo",
    "openapi.generator",
    "antlr",
    "jooq",
];

/// Those of `modules` (directory and path) whose build file names a generator
/// or applies a plugin of the build that does.
pub(crate) fn modules_with_generators(
    root: &Path,
    modules: &[(PathBuf, String)],
) -> FxHashSet<PathBuf> {
    let mut plugins: Vec<(String, String)> = convention_plugins(root);
    let mut generating: FxHashSet<String> = FxHashSet::default();
    // A plugin may apply another one.
    loop {
        let (applies, others): (Vec<_>, Vec<_>) = plugins
            .into_iter()
            .partition(|(_, text)| generates(text, &generating));
        plugins = others;
        if applies.is_empty() {
            break;
        }
        generating.extend(applies.into_iter().map(|(id, _)| id));
    }
    modules
        .iter()
        .map(|(directory, _)| directory)
        .filter(|directory| {
            ["build.gradle.kts", "build.gradle"]
                .iter()
                .filter_map(|name| std::fs::read_to_string(directory.join(name)).ok())
                .any(|text| generates(&text, &generating))
        })
        .cloned()
        .collect()
}

fn generates(text: &str, plugins: &FxHashSet<String>) -> bool {
    let mentions = |word: &str| {
        text.match_indices(word).any(|(start, _)| {
            let before = text[..start].chars().next_back();
            let after = text[start + word.len()..].chars().next();
            let ends = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
            ends(before) && ends(after)
        })
    };
    GENERATORS.iter().any(|generator| mentions(generator))
        || plugins.iter().any(|id| {
            [format!("\"{id}\""), format!("'{id}'"), format!("`{id}`")]
                .iter()
                .any(|quoted| text.contains(quoted))
        })
}

/// The id and text of the plugins that the build has as scripts:
/// `buildSrc/src/main/kotlin/org/example/client.gradle.kts` is
/// `org.example.client`.
fn convention_plugins(root: &Path) -> Vec<(String, String)> {
    let mut builds = vec![root.to_path_buf()];
    builds.extend(
        crate::gradle::included_builds(root)
            .into_iter()
            .map(|build| build.directory),
    );
    let mut found = Vec::new();
    for entry in builds
        .iter()
        .flat_map(|build| crate::gradle::own_entries(build))
    {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy();
        let Some(stem) = [".gradle.kts", ".gradle"]
            .iter()
            .find_map(|extension| name.strip_suffix(extension))
        else {
            continue;
        };
        let parts: Vec<String> = path
            .parent()
            .into_iter()
            .flat_map(Path::components)
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect();
        let Some(start) = parts
            .windows(3)
            .rposition(|three| three[0] == "src" && three[1] == "main")
        else {
            continue;
        };
        let mut id = parts[start + 3..].to_vec();
        id.push(stem.to_owned());
        if let Ok(text) = std::fs::read_to_string(path) {
            found.push((id.join("."), text));
        }
    }
    found
}

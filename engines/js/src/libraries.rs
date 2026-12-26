//! The declarations of JavaScript itself and the DOM. tsrs has them inside its binary; on disk
//! they can be shown and asked about like any other file.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::LazyLock;
use tsrs_vfs::{FS, bundled};

/// Of tsrs, which decides what is in the files.
const VERSION: &str = "7.1.0";

/// The folder with them, written on first use, or tsrs's own when there is no place for it.
pub fn folder() -> String {
    write().map_or_else(bundled::default_lib_path, |d| d.to_string_lossy().into_owned())
}

/// Whether a page or a worker has a variable or function of this name.
pub fn is_of_a_page(name: &str) -> bool {
    static NAMES: LazyLock<HashSet<String>> = LazyLock::new(|| {
        let (files, from) = (crate::projects::file_system(), bundled::default_lib_path());
        let text = ["lib.dom.d.ts", "lib.webworker.d.ts"].iter().filter_map(|f| files.read_file(&format!("{from}/{f}"))).collect::<String>();
        let names = text.lines().filter_map(|l| ["var ", "function ", "const ", "namespace "].iter().find_map(|k| l.strip_prefix("declare ")?.strip_prefix(k)));
        names.filter_map(|n| Some(n.split(|c: char| !c.is_alphanumeric() && c != '_').next()?.to_owned())).collect()
    });
    NAMES.contains(name)
}

fn write() -> Option<PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).filter(|d| d.is_absolute());
    let cache = cache.or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?.join("semadex");
    let folder = cache.join(format!("typescript-lib-{VERSION}"));
    if folder.is_dir() {
        return Some(folder);
    }
    let from = bundled::default_lib_path();
    let files = crate::projects::file_system();
    // Under another name until all are there; the last of several engines to finish finds it done.
    let part = cache.join(format!("typescript-lib-{}.part", std::process::id()));
    std::fs::create_dir_all(&part).ok()?;
    let written = files.get_accessible_entries(&from).files.iter().try_for_each(|f| std::fs::write(part.join(&**f), files.read_file(&format!("{from}/{f}"))?).ok());
    let done = written.and_then(|()| std::fs::rename(&part, &folder).ok());
    if done.is_none() {
        let _ = std::fs::remove_dir_all(&part);
    }
    folder.is_dir().then_some(folder)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_version_is_that_of_the_crate() {
        assert!(include_str!("../Cargo.toml").contains(&format!("tsrs_vfs = \"={}\"", super::VERSION)));
    }
}

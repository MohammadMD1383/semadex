//! The types of Node for projects without a config that don't have them, which is most of plain
//! JavaScript. They are fetched once and kept outside of the project, as editors do it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Set, nothing is fetched. What was fetched before is used.
const OFF: &str = "SEMADEX_NO_FETCH";
/// How long the first question may wait for them.
const PATIENCE: Duration = Duration::from_secs(25);
/// Without a network the next try is a day later.
const PAUSE: Duration = Duration::from_secs(24 * 60 * 60);

/// The major version of Node that the project runs on.
fn major(root: &Path) -> Option<u32> {
    let number = |t: &str| t.trim_start_matches(|c: char| !c.is_ascii_digit()).split(|c: char| !c.is_ascii_digit()).next()?.parse().ok();
    let named = [".nvmrc", ".node-version"].iter().find_map(|f| number(&std::fs::read_to_string(root.join(f)).ok()?));
    let installed = || number(&String::from_utf8_lossy(&Command::new("node").arg("--version").stdin(Stdio::null()).output().ok()?.stdout));
    named.or_else(installed).filter(|n| (16..100).contains(n))
}

/// The folder with `@types/node`, to be named in `typeRoots`.
pub fn folder(root: &Path) -> Option<PathBuf> {
    if root.join("node_modules/@types/node").is_dir() {
        return None;
    }
    let cache = PathBuf::from(crate::pnp::cache_folder());
    let version = major(root).map_or_else(|| "latest".to_owned(), |m| m.to_string());
    let dir = cache.join(format!("node-types-{version}"));
    let types = dir.join("node_modules/@types");
    if types.is_dir() {
        return Some(types);
    }
    let failed = dir.with_extension("failed");
    let lately = failed.metadata().and_then(|m| m.modified()).is_ok_and(|m| m.elapsed().is_ok_and(|e| e < PAUSE));
    if lately || std::env::var_os(OFF).is_some() {
        return None;
    }
    let part = dir.with_extension(format!("{}.part", std::process::id()));
    let done = fetch(&part, &version).filter(|()| std::fs::rename(&part, &dir).is_ok() || types.is_dir());
    let _ = std::fs::remove_dir_all(&part);
    if done.is_none() {
        let _ = std::fs::write(&failed, "");
        return None;
    }
    let _ = std::fs::remove_file(&failed);
    Some(types)
}

fn fetch(to: &Path, version: &str) -> Option<()> {
    let _ = std::fs::remove_dir_all(to);
    std::fs::create_dir_all(to).ok()?;
    std::fs::write(to.join("package.json"), "{\"private\": true}").ok()?;
    let package = format!("@types/node@{version}");
    let args = ["install", "--ignore-scripts", "--no-audit", "--no-fund", "--no-package-lock", "--prefer-offline", "--fetch-retries=0", "--fetch-timeout=10000", &package];
    let mut npm = crate::platform::command("npm").current_dir(to).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok()?;
    let start = Instant::now();
    loop {
        match npm.try_wait() {
            Ok(Some(status)) => return (status.success() && to.join("node_modules/@types/node").is_dir()).then_some(()),
            Ok(None) if start.elapsed() < PATIENCE => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = npm.kill();
                let _ = npm.wait();
                return None;
            }
        }
    }
}

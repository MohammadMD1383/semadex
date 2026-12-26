//! Adding and removing plugins. They come as archives: from the release that belongs to this
//! build, from any address, or from a file or folder.

use crate::error::{Error, Result};
use crate::plugin::{self, Plugin};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Where the archives of this version are, next to a list of their checksums.
fn release() -> String {
    std::env::var("SEMADEX_PLUGINS_URL").ok().filter(|u| !u.is_empty()).map_or_else(
        || format!("{}/releases/download/v{}", env!("CARGO_PKG_REPOSITORY"), env!("CARGO_PKG_VERSION")),
        |u| u.trim_end_matches('/').to_owned(),
    )
}

const SUMS: &str = "SHA256SUMS";

/// `x86_64-linux`, as in the names of the archives.
fn platform() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

fn archive_name(id: &str) -> String {
    format!("semadex-plugin-{id}-{}.tar.gz", platform())
}

/// The plugins of this repository, with the files they are for.
const OURS: &[(&str, &[&str])] = &[
    ("jvm", &["java", "kt", "kts"]),
    ("js", &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"]),
    ("php", &["php"]),
    ("go", &["go"]),
    ("rust", &["rs", "Cargo.toml"]),
    ("python", &["py", "pyi"]),
];

/// The plugin of ours that would handle a file.
pub fn plugin_for(file: &Path) -> Option<&'static str> {
    let part = |p: Option<&std::ffi::OsStr>| OURS.iter().find(|(_, files)| p.and_then(|p| p.to_str()).is_some_and(|p| files.contains(&p)));
    part(file.file_name()).or_else(|| part(file.extension())).map(|(id, _)| *id)
}

pub fn list() -> Value {
    let (found, problems) = plugin::discover();
    let own = plugin::user_dir();
    let items: Vec<Value> = found
        .iter()
        .map(|p| {
            let files: Vec<&String> = p.engines.iter().flat_map(|e| e.languages.keys()).collect();
            json!({"id": p.id, "name": p.name, "version": p.version, "files": files, "dir": p.dir,
                "removable": own.as_ref().is_some_and(|d| p.dir.starts_with(d))})
        })
        .collect();
    let more: Vec<&str> = OURS.iter().map(|(id, _)| *id).filter(|id| !found.iter().any(|p| p.id == *id)).collect();
    json!({"total": items.len(), "items": items, "available": more, "problems": problems})
}

/// Installs a plugin over an older one of the same id.
pub fn install(source: &str, cwd: &Path) -> Result<Value> {
    let home = plugin::user_dir().ok_or_else(|| Error::usage("neither HOME nor XDG_DATA_HOME is set"))?;
    std::fs::create_dir_all(&home).map_err(|e| Error::io(home.display(), e))?;
    // On the same disk as its final place, and not read as a plugin: the manifest is deeper.
    let work = Scratch::new(&home)?;
    let unpacked = work.0.join("plugin");
    std::fs::create_dir(&unpacked).map_err(|e| Error::io(unpacked.display(), e))?;
    let local = cwd.join(source);
    if local.is_dir() {
        // Links are followed, so what is installed doesn't depend on the folder any more.
        run(Command::new("cp").arg("-RL").arg(local.join(".")).arg(&unpacked))?;
    } else if local.is_file() {
        unpack(&local, &unpacked)?;
    } else if source.contains("://") {
        let to = work.0.join("archive");
        download(source, &to)?;
        unpack(&to, &unpacked)?;
    } else {
        let to = work.0.join("archive");
        from_release(source, &to)?;
        unpack(&to, &unpacked)?;
    }
    let dir = manifest_dir(&unpacked).ok_or_else(|| Error::usage(format!("{source} has no plugin.toml")))?;
    let new = check(&dir)?;
    let to = home.join(&new.id);
    let before = std::fs::read_to_string(to.join("plugin.toml")).ok().and_then(|t| plugin::parse(&t, &to).ok());
    // Running engines keep the files they have open.
    if to.exists() {
        std::fs::rename(&to, work.0.join("old")).map_err(|e| Error::io(to.display(), e))?;
    }
    std::fs::rename(&dir, &to).map_err(|e| Error::io(to.display(), e))?;
    let mut v = json!({"id": new.id, "version": new.version, "dir": to, "replaced": before.map(|p| p.version)});
    // A folder that is searched first can still hide it.
    if let Some(p) = plugin::discover().0.iter().find(|p| p.id == new.id && p.dir != to) {
        v["hidden_by"] = json!(p.dir);
    }
    Ok(v)
}

pub fn remove(id: &str) -> Result<Value> {
    let (found, _) = plugin::discover();
    let home = plugin::user_dir().unwrap_or_default();
    match found.iter().find(|p| p.id == id) {
        Some(p) if p.dir.parent() == Some(&home) => {
            // Only a link goes when the plugin is one to a folder elsewhere.
            let gone = if p.dir.is_symlink() { std::fs::remove_file(&p.dir) } else { std::fs::remove_dir_all(&p.dir) };
            gone.map_err(|e| Error::io(p.dir.display(), e))?;
            Ok(json!({"id": id, "removed": p.dir}))
        }
        Some(p) => Err(Error::usage(format!("`{id}` was not installed by `semadex plugin install`; it is in {}", p.dir.display()))),
        None => Err(Error::not_found(format!("no plugin `{id}` is installed"))),
    }
}

fn from_release(id: &str, to: &Path) -> Result<()> {
    if !valid_id(id) {
        return Err(Error::usage(format!("`{id}` is no file, no address and no name of a plugin")));
    }
    let base = release();
    let sums = to.with_extension("sums");
    download(&format!("{base}/{SUMS}"), &sums)
        .map_err(|e| Error::new(e.kind, format!("no downloads for semadex {}: {}; a checkout can build its plugins with scripts/build-engines.sh", env!("CARGO_PKG_VERSION"), e.message)))?;
    let list = std::fs::read_to_string(&sums).map_err(|e| Error::io(sums.display(), e))?;
    let name = archive_name(id);
    // `sha256sum` writes a star in front of the name of a file read as binary.
    let entries = || list.lines().filter_map(|l| l.split_once(' ')).map(|(sum, n)| (sum, n.trim_start().trim_start_matches('*')));
    let Some((want, _)) = entries().find(|(_, n)| *n == name) else {
        let suffix = format!("-{}.tar.gz", platform());
        let have: Vec<&str> = entries().filter_map(|(_, n)| n.strip_prefix("semadex-plugin-")?.strip_suffix(&suffix)).collect();
        let have = if have.is_empty() { format!("none for {}", platform()) } else { have.join(", ") };
        return Err(Error::not_found(format!("{base} has no plugin `{id}`; there: {have}")));
    };
    download(&format!("{base}/{name}"), to)?;
    let mut hash = Sha256::new();
    let mut file = std::fs::File::open(to).map_err(|e| Error::io(to.display(), e))?;
    std::io::copy(&mut file, &mut hash).map_err(|e| Error::io(to.display(), e))?;
    let got: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if !want.eq_ignore_ascii_case(&got) {
        return Err(Error::io(&name, format!("the checksum is {got} and should be {want}; nothing was installed")));
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// The unpacked archive itself, or the one folder in it.
fn manifest_dir(unpacked: &Path) -> Option<PathBuf> {
    let mut inner = std::fs::read_dir(unpacked).ok()?.flatten().map(|e| e.path());
    let has = |d: &Path| d.join("plugin.toml").is_file();
    if has(unpacked) { Some(unpacked.to_owned()) } else { inner.find(|d| has(d)) }
}

/// The plugin, if it can work on this machine.
fn check(dir: &Path) -> Result<Plugin> {
    let file = dir.join("plugin.toml");
    let text = std::fs::read_to_string(&file).map_err(|e| Error::io(file.display(), e))?;
    let p = plugin::parse(&text, dir)?;
    if !valid_id(&p.id) {
        return Err(Error::usage(format!("`{}` is no valid id of a plugin", p.id)));
    }
    let programs = p.engines.iter().map(|e| &e.command[0]).chain(p.debuggers.iter().map(|d| &d.command[0]));
    for c in programs.map(Path::new).filter(|c| c.starts_with(dir)) {
        if !c.is_file() {
            let c = c.strip_prefix(dir).unwrap_or(c);
            return Err(Error::usage(format!("the plugin `{}` lacks its program {}; it may have to be built first", p.id, c.display())));
        }
    }
    Ok(p)
}

fn download(url: &str, to: &Path) -> Result<()> {
    // Only these, so a redirect can't lead to a file of this machine.
    let from = ["file", "http"].iter().find(|s| url.starts_with(&format!("{s}://"))).map_or("=https".into(), |s| format!("={s}"));
    let mut c = Command::new("curl");
    c.args(["--fail", "--silent", "--show-error", "--location", "--retry", "2", "--connect-timeout", "20", "--proto", &from]);
    c.args(["--proto-redir", "=https", "--output"]).arg(to).arg("--").arg(url);
    run(&mut c).map_err(|e| Error::io(url, e.message.trim_start_matches("curl: ").to_owned()))
}

fn unpack(archive: &Path, to: &Path) -> Result<()> {
    run(Command::new("tar").arg("-xzf").arg(archive).arg("-C").arg(to).arg("--no-same-owner"))
}

fn run(c: &mut Command) -> Result<()> {
    let name = c.get_program().to_string_lossy().into_owned();
    let out = c.stdin(Stdio::null()).output().map_err(|e| Error::io(format!("`{name}`, which this needs"), e))?;
    if out.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&out.stderr);
    Err(Error::internal(format!("{name}: {}", text.trim())))
}

/// A folder that goes away with this value.
struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> Result<Scratch> {
        let dir = parent.join(format!(".install-{}", std::process::id()));
        std::fs::create_dir(&dir).map_err(|e| Error::io(dir.display(), e))?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

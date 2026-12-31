//! Adding and removing plugins. They come as archives: from the release that belongs to this
//! build, from a release of someone else's repository, from any address, or from a file or folder.

use crate::error::{Error, Result};
use crate::plugin::{self, Plugin};
use crate::{platform, text};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// Where the archives of this version are, next to a list of their checksums.
fn release() -> String {
    std::env::var("SEMADEX_PLUGINS_URL").ok().filter(|u| !u.is_empty()).map_or_else(
        || format!("{}/releases/download/v{}", env!("CARGO_PKG_REPOSITORY"), env!("CARGO_PKG_VERSION")),
        |u| u.trim_end_matches('/').to_owned(),
    )
}

/// Where the repositories of others are. Another place is for a GitHub of a company, or a mirror.
fn github() -> String {
    let own = std::env::var("SEMADEX_GITHUB_URL").ok().filter(|u| !u.is_empty());
    own.map_or_else(|| "https://github.com".into(), |u| u.trim_end_matches('/').to_owned())
}

const SUMS: &str = "SHA256SUMS";

/// Where an installed plugin came from, in its folder.
const SOURCE: &str = ".source";

/// `x86_64-linux` or `x86_64-windows`, as in the names of the archives.
fn platform_name() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

fn preferred_ext() -> &'static str {
    if cfg!(windows) { ".zip" } else { ".tar.gz" }
}

fn archive_candidates(id: &str) -> Vec<String> {
    let plat = platform_name();
    if cfg!(windows) {
        vec![
            format!("semadex-plugin-{id}-{plat}.zip"),
            format!("semadex-plugin-{id}-{plat}.tar.gz"),
            format!("semadex-plugin-{id}-any.zip"),
            format!("semadex-plugin-{id}-any.tar.gz"),
        ]
    } else {
        vec![
            format!("semadex-plugin-{id}-{plat}.tar.gz"),
            format!("semadex-plugin-{id}-{plat}.zip"),
            format!("semadex-plugin-{id}-any.tar.gz"),
            format!("semadex-plugin-{id}-any.zip"),
        ]
    }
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

/// A plugin of someone else, from `community-plugins.toml`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Outside {
    id: String,
    repository: String,
    files: Vec<String>,
    about: String,
}

/// The list comes with the program, so it needs no network.
fn outside() -> &'static [Outside] {
    static LIST: OnceLock<Vec<Outside>> = OnceLock::new();
    LIST.get_or_init(|| parse_outside(include_str!("../../../community-plugins.toml")).unwrap_or_default())
}

fn parse_outside(text: &str) -> std::result::Result<Vec<Outside>, toml::de::Error> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct List {
        #[serde(default)]
        plugin: Vec<Outside>,
    }
    toml::from_str::<List>(text).map(|l| l.plugin)
}

/// How to get a plugin for a file that nothing installed handles: one of ours, or else one of the list.
pub fn advice_for(file: &Path) -> Option<String> {
    advice(file, outside())
}

fn advice(file: &Path, outside: &[Outside]) -> Option<String> {
    let parts = [file.file_name(), file.extension()].map(|p| p.and_then(|p| p.to_str()));
    let mut parts = parts.into_iter().flatten();
    let ours = parts.clone().find_map(|p| OURS.iter().find(|(_, files)| files.contains(&p)));
    if let Some((id, _)) = ours {
        return Some(format!("`semadex plugin install {id}` gets one"));
    }
    let o = parts.find_map(|p| outside.iter().find(|o| o.files.iter().any(|f| f == p)))?;
    Some(format!("there is one from outside semadex, {}: `semadex plugin install {}` gets it", o.about, o.repository))
}

pub fn list() -> Value {
    let (found, problems) = plugin::discover();
    let own = plugin::user_dir();
    let items: Vec<Value> = found
        .iter()
        .map(|p| {
            let files: Vec<&String> = p.engines.iter().flat_map(|e| e.languages.keys()).collect();
            json!({"id": p.id, "name": p.name, "version": p.version, "files": files, "dir": p.dir,
                "removable": own.as_ref().is_some_and(|d| p.dir.starts_with(d)), "from": source_of(&p.dir)})
        })
        .collect();
    let more: Vec<&str> = OURS.iter().map(|(id, _)| *id).filter(|id| !found.iter().any(|p| p.id == *id)).collect();
    let outside: Vec<Value> = outside()
        .iter()
        .filter(|o| !found.iter().any(|p| p.id == o.id))
        .map(|o| json!({"id": o.id, "repository": o.repository, "files": o.files, "about": o.about}))
        .collect();
    json!({"total": items.len(), "items": items, "available": more, "outside": outside, "problems": problems})
}

/// Known for what came from a repository or an address.
fn source_of(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(SOURCE)).ok().map(|s| s.trim().to_owned())
}

/// Installs a plugin over an older one of the same id. One of someone else takes the place of a plugin
/// that came from elsewhere only with `replace`.
pub fn install(source: &str, replace: bool, cwd: &Path) -> Result<Value> {
    let home = plugin::user_dir()
        .ok_or_else(|| Error::usage("neither XDG_DATA_HOME, LOCALAPPDATA, nor HOME/USERPROFILE is set"))?;
    std::fs::create_dir_all(&home).map_err(|e| Error::io(home.display(), e))?;
    // On the same disk as its final place, and not read as a plugin: the manifest is deeper.
    let work = Scratch::new(&home)?;
    let unpacked = work.0.join("plugin");
    std::fs::create_dir(&unpacked).map_err(|e| Error::io(unpacked.display(), e))?;
    let local = cwd.join(source);
    let (mut from, mut unchecked) = (None, None);
    if local.is_dir() {
        // Links are followed, so what is installed doesn't depend on the folder any more.
        copy_dir_all(&local, &unpacked)?;
    } else if local.is_file() {
        unpack(&local, &unpacked)?;
    } else if let Some(r) = Repository::parse(source) {
        let to = work.0.join("archive");
        if !r.fetch(&to)? {
            unchecked = Some(format!("the release has no {SUMS}"));
        }
        unpack(&to, &unpacked)?;
        from = Some(r.name);
    } else if source.contains("://") {
        let to = work.0.join("archive");
        download(source, &to)?;
        unpack(&to, &unpacked)?;
        unchecked = Some("an address has no checksum".into());
        from = Some(source.to_owned());
    } else {
        let to = work.0.join("archive");
        from_release(source, &to)?;
        unpack(&to, &unpacked)?;
    }
    let dir = manifest_dir(&unpacked).ok_or_else(|| Error::usage(format!("{source} has no plugin.toml")))?;
    let new = check(&dir)?;
    let to = home.join(&new.id);
    // The archive doesn't say where it is from.
    let _ = std::fs::remove_file(dir.join(SOURCE));
    if let Some(from) = &from {
        let old = plugin::discover().0.into_iter().find(|p| p.id == new.id);
        let origin = old.as_ref().and_then(|p| source_of(&p.dir));
        let other = match &old {
            _ if replace || origin.as_ref() == Some(from) => None,
            Some(p) => Some(format!("another `{}`{} is in {}", new.id, origin.map_or(String::new(), |o| format!(" from {o}")), p.dir.display())),
            None => OURS.iter().any(|(id, _)| *id == new.id).then(|| "semadex has one of that name".into()),
        };
        if let Some(other) = other {
            return Err(Error::usage(format!("{from} calls its plugin `{}`, and {other}; nothing was installed. `--replace` installs it all the same", new.id)));
        }
        std::fs::write(dir.join(SOURCE), from).map_err(|e| Error::io(dir.display(), e))?;
    }
    let before = std::fs::read_to_string(to.join("plugin.toml")).ok().and_then(|t| plugin::parse(&t, &to).ok());
    // Running engines keep the files they have open.
    if to.exists() {
        std::fs::rename(&to, work.0.join("old")).map_err(|e| {
            if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied {
                Error::io(to.display(), format!("{e} (stop semadex before replacing a plugin whose engine is running)"))
            } else {
                Error::io(to.display(), e)
            }
        })?;
    }
    std::fs::rename(&dir, &to).map_err(|e| Error::io(to.display(), e))?;
    let mut v = json!({"id": new.id, "version": new.version, "dir": to, "replaced": before.map(|p| p.version), "from": from, "unchecked": unchecked});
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
            let gone = if p.dir.is_symlink() {
                if cfg!(windows) {
                    std::fs::remove_dir(&p.dir).or_else(|_| std::fs::remove_file(&p.dir))
                } else {
                    std::fs::remove_file(&p.dir)
                }
            } else {
                std::fs::remove_dir_all(&p.dir)
            };
            gone.map_err(|e| Error::io(p.dir.display(), e))?;
            Ok(json!({"id": id, "removed": p.dir}))
        }
        Some(p) => Err(Error::usage(format!("`{id}` was not installed by `semadex plugin install`; it is in {}", p.dir.display()))),
        None => Err(Error::not_found(format!("no plugin `{id}` is installed"))),
    }
}

fn from_release(id: &str, to: &Path) -> Result<()> {
    if !valid_id(id) {
        return Err(Error::usage(format!("`{id}` is no file, no address, no owner/repository and no name of a plugin")));
    }
    if let Some(o) = outside().iter().find(|o| o.id == id) {
        return Err(Error::usage(format!("`{id}` comes from outside semadex: `semadex plugin install {}`", o.repository)));
    }
    let base = release();
    let sums = to.with_extension("sums");
    download(&format!("{base}/{SUMS}"), &sums)
        .map_err(|e| Error::new(e.kind, format!("no downloads for semadex {}: {}; a checkout can build its plugins with scripts/build-engines.sh", env!("CARGO_PKG_VERSION"), e.message)))?;
    let sums = Sums::read(&sums)?;
    let Some(name) = archive_candidates(id).into_iter().find(|n| sums.of(n).is_some()) else {
        let mut have: Vec<&str> = sums.names().filter_map(id_in).collect();
        have.sort_unstable();
        have.dedup();
        let have = if have.is_empty() { format!("none for {}", platform_name()) } else { have.join(", ") };
        return Err(Error::not_found(format!("{base} has no plugin `{id}`; there: {have}")));
    };
    download(&format!("{base}/{name}"), to)?;
    sums.compare(&name, to)
}

fn strip_archive_ext(name: &str) -> Option<&str> {
    name.strip_suffix(".zip").or_else(|| name.strip_suffix(".tar.gz"))
}

/// The id in the name of an archive that this system can use.
fn id_in(archive: &str) -> Option<&str> {
    let name = strip_archive_ext(archive.strip_prefix("semadex-plugin-")?)?;
    // For all systems, when it only names programs that are installed already.
    name.strip_suffix(&platform_name()).or_else(|| name.strip_suffix("any"))?.strip_suffix('-')
}

/// The list of checksums of a release, as `sha256sum` writes it.
struct Sums(String);

impl Sums {
    fn read(file: &Path) -> Result<Sums> {
        std::fs::read_to_string(file).map(Sums).map_err(|e| Error::io(file.display(), e))
    }

    fn entries(&self) -> impl Iterator<Item = (&str, &str)> + Clone {
        // There is a star in front of the name of a file read as binary.
        self.0
            .lines()
            .filter_map(|l| l.trim_end().split_once(' '))
            .map(|(sum, n)| (sum, n.trim_start().trim_start_matches('*')))
    }

    fn names(&self) -> impl Iterator<Item = &str> + Clone {
        self.entries().map(|(_, n)| n)
    }

    fn of(&self, name: &str) -> Option<&str> {
        self.entries().find(|(_, n)| *n == name).map(|(sum, _)| sum)
    }

    fn compare(&self, name: &str, file: &Path) -> Result<()> {
        let want = self.of(name).ok_or_else(|| Error::io(name, format!("it is not in {SUMS}; nothing was installed")))?;
        let mut hash = Sha256::new();
        let mut open = std::fs::File::open(file).map_err(|e| Error::io(file.display(), e))?;
        std::io::copy(&mut open, &mut hash).map_err(|e| Error::io(file.display(), e))?;
        let got: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if !want.eq_ignore_ascii_case(&got) {
            return Err(Error::io(name, format!("the checksum is {got} and should be {want}; nothing was installed")));
        }
        Ok(())
    }
}

/// `owner/repo` or `owner/repo@v1.2.0`, also as the address of its page.
#[derive(Debug, PartialEq)]
struct Repository {
    name: String,
    tag: Option<String>,
}

impl Repository {
    fn parse(source: &str) -> Option<Repository> {
        let page = source.strip_prefix(&github()).and_then(|s| s.strip_prefix('/'));
        let source = page.map_or(source, |s| s.trim_end_matches('/').trim_end_matches(".git"));
        let (name, tag) = source.split_once('@').map_or((source, None), |(n, t)| (n, Some(t)));
        let (owner, repo) = name.split_once('/')?;
        let plain = |s: &str, more: &[u8]| {
            !s.is_empty() && !s.starts_with('.') && !s.contains("..") && s.bytes().all(|b| b.is_ascii_alphanumeric() || more.contains(&b))
        };
        let valid = plain(owner, b"-_") && plain(repo, b"-_.") && tag.is_none_or(|t| plain(t, b"-_./+"));
        valid.then(|| Repository { name: name.to_owned(), tag: tag.map(str::to_owned) })
    }

    /// Downloads the archive for this system, and says whether there was a checksum to compare it with.
    fn fetch(&self, to: &Path) -> Result<bool> {
        let releases = format!("{}/{}/releases", github(), self.name);
        let base = match &self.tag {
            Some(t) => format!("{releases}/download/{t}"),
            None => format!("{releases}/latest/download"),
        };
        let file = to.with_extension("sums");
        if let Err(e) = download(&format!("{base}/{SUMS}"), &file) {
            // Either there is none, or something else is wrong.
            let assets = self.assets(&file)?;
            if assets.iter().any(|a| a == SUMS) {
                return Err(e);
            }
            download(&format!("{base}/{}", self.choose(assets.iter().map(String::as_str))?), to)?;
            return Ok(false);
        }
        let sums = Sums::read(&file)?;
        let name = self.choose(sums.names())?;
        download(&format!("{base}/{name}"), to)?;
        sums.compare(name, to)?;
        Ok(true)
    }

    /// The names of the files of the release.
    fn assets(&self, file: &Path) -> Result<Vec<String>> {
        let site = github();
        let api = if site == "https://github.com" { "https://api.github.com".into() } else { format!("{site}/api/v3") };
        let release = self.tag.as_ref().map_or("latest".into(), |t| format!("tags/{t}"));
        download(&format!("{api}/repos/{}/releases/{release}", self.name), file)
            .map_err(|e| Error::new(e.kind, format!("no release {}of {} could be read, and no such file is here: {}", self.tag.as_ref().map_or(String::new(), |t| format!("{t} ")), self.name, e.message)))?;
        let text = std::fs::read_to_string(file).map_err(|e| Error::io(file.display(), e))?;
        let v: Value = serde_json::from_str(&text).map_err(|e| Error::io(&self.name, e))?;
        Ok(v["assets"].as_array().into_iter().flatten().filter_map(|a| Some(a["name"].as_str()?.to_owned())).collect())
    }

    fn choose<'a>(&self, names: impl Iterator<Item = &'a str> + Clone) -> Result<&'a str> {
        let plat = platform_name();
        let pref_ext = preferred_ext();
        let rank = |n: &str| -> u8 {
            let native = strip_archive_ext(n).is_some_and(|s| s.ends_with(&format!("-{plat}")));
            let pref = n.ends_with(pref_ext);
            match (native, pref) {
                (true, true) => 0,
                (true, false) => 1,
                (false, true) => 2,
                (false, false) => 3,
            }
        };
        let mut best: std::collections::BTreeMap<&str, &str> = std::collections::BTreeMap::new();
        for n in names.clone() {
            let Some(id) = id_in(n) else { continue };
            match best.get(id) {
                Some(&prev) if rank(prev) <= rank(n) => {}
                _ => {
                    best.insert(id, n);
                }
            }
        }
        let fit: Vec<&str> = best.into_values().collect();
        match fit[..] {
            [one] => Ok(one),
            [] => {
                let have: Vec<&str> = names.filter(|n| n.starts_with("semadex-plugin-")).collect();
                let have = if have.is_empty() { "no plugin for semadex".into() } else { have.join(", ") };
                Err(Error::not_found(format!("the release of {} has nothing for {}; there: {have}", self.name, plat)))
            }
            _ => Err(Error::usage(format!("the release of {} has several plugins, so give the address of one: {}", self.name, fit.join(", ")))),
        }
    }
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
        if platform::existing_program(c).is_none() {
            let c = c.strip_prefix(dir).unwrap_or(c);
            return Err(Error::usage(format!("the plugin `{}` lacks its program {}; it may have to be built first", p.id, c.display())));
        }
    }
    Ok(p)
}

pub fn download(url: &str, to: &Path) -> Result<()> {
    if url.starts_with("file://") {
        let src = text::path_of(url).ok_or_else(|| Error::io(url, "not a local file URI"))?;
        std::fs::copy(&src, to).map_err(|e| Error::io(url, e))?;
        return Ok(());
    }
    // Only these, so a redirect can't lead to a file of this machine.
    let from = if url.starts_with("http://") { "=http" } else { "=https" };
    let mut c = Command::new("curl");
    c.args(["--fail", "--silent", "--show-error", "--location", "--retry", "2", "--connect-timeout", "20", "--proto", from]);
    c.args(["--proto-redir", "=https", "--output"]).arg(to).arg("--").arg(url);
    platform::hide_window(&mut c);
    run(&mut c).map_err(|e| Error::io(url, e.message.trim_start_matches("curl: ").to_owned()))
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst).map_err(|e| Error::io(dst.display(), e))?;
    for entry in std::fs::read_dir(src).map_err(|e| Error::io(src.display(), e))? {
        let entry = entry.map_err(|e| Error::io(src.display(), e))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        // Follow symlinks so the installed plugin does not depend on the source folder.
        let meta = std::fs::metadata(&from).map_err(|e| Error::io(from.display(), e))?;
        if meta.is_dir() {
            copy_dir_all(&from, &to)?;
        } else {
            std::fs::copy(&from, &to).map_err(|e| Error::io(to.display(), e))?;
            #[cfg(unix)]
            {
                let _ = std::fs::set_permissions(&to, meta.permissions());
            }
        }
    }
    Ok(())
}

fn unpack(archive: &Path, to: &Path) -> Result<()> {
    let mut file = std::fs::File::open(archive).map_err(|e| Error::io(archive.display(), e))?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic).map_err(|e| Error::io(archive.display(), e))?;
    file.rewind().map_err(|e| Error::io(archive.display(), e))?;
    if n >= 4 && (&magic == b"PK\x03\x04" || &magic == b"PK\x05\x06") {
        let mut zip = zip::ZipArchive::new(file).map_err(|e| Error::internal(format!("zip: {e}")))?;
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i).map_err(|e| Error::internal(format!("zip: {e}")))?;
            let Some(rel) = entry.enclosed_name() else {
                return Err(Error::internal(format!("zip: unsafe path `{}`", entry.name())));
            };
            let out = to.join(rel);
            if entry.is_dir() {
                std::fs::create_dir_all(&out).map_err(|e| Error::io(out.display(), e))?;
            } else {
                if let Some(parent) = out.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| Error::io(parent.display(), e))?;
                }
                let mut dst = std::fs::File::create(&out).map_err(|e| Error::io(out.display(), e))?;
                std::io::copy(&mut entry, &mut dst).map_err(|e| Error::io(out.display(), e))?;
                #[cfg(unix)]
                if let Some(mode) = entry.unix_mode() {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&out, std::fs::Permissions::from_mode(mode & 0o777));
                }
            }
        }
        return Ok(());
    }
    let gz = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(gz);
    tar.set_preserve_permissions(cfg!(unix));
    tar.set_unpack_xattrs(false);
    tar.unpack(to).map_err(|e| Error::internal(format!("tar: {e}")))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repositories_are_told_from_other_sources() {
        let at = |s: &str| Repository::parse(s).map(|r| (r.name, r.tag.unwrap_or_default()));
        let is = |name: &str, tag: &str| Some((name.to_owned(), tag.to_owned()));
        assert_eq!(at("someone/semadex-cpp"), is("someone/semadex-cpp", ""));
        assert_eq!(at("someone/cpp@v1.2.0"), is("someone/cpp", "v1.2.0"));
        assert_eq!(at("https://github.com/someone/cpp.git"), is("someone/cpp", ""));
        for other in ["go", "../new/go", "a/b/c", "/a/b", "a/..", "a/b@../c", "https://github.com/a/b/releases/download/v1/x.tar.gz", "https://a.example/b"] {
            assert_eq!(at(other), None, "{other}");
        }
    }

    #[test]
    fn the_list_of_outside_plugins_is_in_order() {
        let list = parse_outside(include_str!("../../../community-plugins.toml")).unwrap();
        for o in &list {
            assert!(valid_id(&o.id) && !OURS.iter().any(|(id, _)| *id == o.id), "{} is no id, or one of ours", o.id);
            assert!(Repository::parse(&o.repository).is_some_and(|r| r.tag.is_none() && r.name == o.repository), "{}", o.repository);
            assert!(!o.files.is_empty() && o.files.iter().all(|f| !f.starts_with(['.', '*'])), "{}: files are endings without a dot", o.id);
            assert!((1..=100).contains(&o.about.len()) && !o.about.contains('\n') && !o.about.ends_with('.'), "{}: about is one line", o.id);
        }
        assert!(list.windows(2).all(|w| w[0].id < w[1].id), "sorted by id, each once");
    }

    #[test]
    fn outside_plugins_are_named_as_such() {
        let list = parse_outside(
            "[[plugin]]\nid = 'cpp'\nrepository = 'someone/cpp'\nfiles = ['cpp', 'CMakeLists.txt', 'go']\nabout = 'C++ with clangd'",
        )
        .unwrap();
        let of = |f: &str| advice(Path::new(f), &list);
        let cpp = Some("there is one from outside semadex, C++ with clangd: `semadex plugin install someone/cpp` gets it".to_owned());
        assert_eq!(of("src/a.cpp"), cpp);
        assert_eq!(of("CMakeLists.txt"), cpp);
        assert_eq!(of("a.go"), Some("`semadex plugin install go` gets one".into()));
        assert_eq!(of("a.txt"), None);
    }
}

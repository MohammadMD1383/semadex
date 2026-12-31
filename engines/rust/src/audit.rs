//! Known vulnerabilities in the crates of `Cargo.lock`, from the RustSec advisory database.
//! Only the database is fetched, as a whole; nothing about the project leaves the machine.

use crate::{Engine, child::Answer, failure, manifest, text};
use semver::{Op, Version, VersionReq};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use toml_edit::{Document, Table};

const DATABASE: &str = "https://github.com/rustsec/advisory-db";
/// So long a copy counts as new.
const FRESH: Duration = Duration::from_secs(24 * 3600);
/// So many places in the project's own code are told for one advisory.
const PLACES: usize = 5;

struct Crate {
    name: String,
    version: Version,
    /// From crates.io, which is what the advisories are about.
    public: bool,
    /// Without a source it is one of the project.
    own: bool,
    needs: Vec<String>,
}

fn lock(text: &str) -> Result<Vec<Crate>, String> {
    let doc = Document::parse(text).map_err(|e| format!("Cargo.lock: {e}"))?;
    let packages = doc.get("package").and_then(|p| p.as_array_of_tables());
    let all = packages.into_iter().flatten().filter_map(|t| {
        let get = |k: &str| t.get(k).and_then(|v| v.as_str());
        let source = get("source");
        let needs = t.get("dependencies").and_then(|d| d.as_array()).into_iter().flatten();
        Some(Crate {
            name: get("name")?.to_owned(),
            version: Version::parse(get("version")?).ok()?,
            public: source.is_some_and(|s| s.contains("github.com/rust-lang/crates.io-index") || s.contains("index.crates.io")),
            own: source.is_none(),
            needs: needs.filter_map(|v| v.as_str()).map(str::to_owned).collect(),
        })
    });
    Ok(all.collect())
}

/// The shortest way from a package of the project to a crate, without the crate itself.
fn way(all: &[Crate], to: usize) -> Vec<String> {
    let by_name = |need: &str| {
        // `name`, `name 1.2.3` or `name 1.2.3 (source)`
        let mut parts = need.split(' ');
        let (name, version) = (parts.next().unwrap_or(""), parts.next());
        all.iter().position(|c| c.name == name && version.is_none_or(|v| c.version.to_string() == v))
    };
    let mut from: HashMap<usize, Option<usize>> = all.iter().enumerate().filter(|(_, c)| c.own).map(|(i, _)| (i, None)).collect();
    let mut todo: VecDeque<usize> = from.keys().copied().collect();
    todo.make_contiguous().sort_unstable();
    while let Some(i) = todo.pop_front().filter(|i| *i != to) {
        for n in all[i].needs.iter().filter_map(|n| by_name(n)) {
            from.entry(n).or_insert_with(|| {
                todo.push_back(n);
                Some(i)
            });
        }
    }
    let mut out = Vec::new();
    let mut at = from.get(&to).copied().flatten();
    while let Some(i) = at {
        out.push(if all[i].own { all[i].name.clone() } else { format!("{} {}", all[i].name, all[i].version) });
        at = from[&i];
    }
    out.reverse();
    out
}

#[derive(Debug, PartialEq)]
struct Advisory {
    id: String,
    title: String,
    url: String,
    /// `unmaintained`, `unsound` or `notice`; a vulnerability has none.
    kind: Option<String>,
    patched: Vec<VersionReq>,
    unaffected: Vec<VersionReq>,
    /// The functions it is about, with full paths.
    functions: Vec<String>,
    platforms: Vec<String>,
}

fn strings(t: Option<&Table>, key: &str) -> Vec<String> {
    let list = t.and_then(|t| t.get(key)).and_then(|v| v.as_array());
    list.into_iter().flatten().filter_map(|v| v.as_str()).map(str::to_owned).collect()
}

/// An advisory is Markdown after a block of TOML. `None` for one that was withdrawn.
fn advisory(file: &str) -> Option<Advisory> {
    let (head, body) = file.trim_start().strip_prefix("```toml")?.split_once("\n```")?;
    let doc = Document::parse(head).ok()?;
    let table = |k: &str| doc.get(k).and_then(|t| t.as_table());
    let about = table("advisory")?;
    if about.contains_key("withdrawn") {
        return None;
    }
    let get = |k: &str| about.get(k).and_then(|v| v.as_str()).map(|s| s.trim().to_owned());
    let versions = |k: &str| strings(table("versions"), k).iter().filter_map(|v| VersionReq::parse(v).ok()).collect();
    let affected = table("affected");
    let functions = affected.and_then(|t| t.get("functions")).and_then(|t| t.as_table_like());
    let id = get("id")?;
    Some(Advisory {
        title: body.lines().find_map(|l| l.strip_prefix("# ")).unwrap_or("").trim().to_owned(),
        url: format!("https://rustsec.org/advisories/{id}"),
        id,
        kind: get("informational"),
        patched: versions("patched"),
        unaffected: versions("unaffected"),
        functions: functions.into_iter().flat_map(|t| t.iter().map(|(k, _)| k.to_owned()).collect::<Vec<_>>()).collect(),
        platforms: [strings(affected, "os"), strings(affected, "arch")].concat(),
    })
}

impl Advisory {
    fn hits(&self, v: &Version) -> bool {
        !self.patched.iter().chain(&self.unaffected).any(|r| r.matches(v))
    }

    /// Whether a patched version can come without a change to who asks for the crate.
    fn is_near(&self, v: &Version) -> bool {
        let Ok(same) = VersionReq::parse(&format!("^{v}")) else { return false };
        let first =
            self.patched.iter().flat_map(|r| &r.comparators).filter(|c| matches!(c.op, Op::GreaterEq | Op::Caret | Op::Exact | Op::Tilde));
        first.map(|c| Version::new(c.major, c.minor.unwrap_or(0), c.patch.unwrap_or(0))).any(|p| p > *v && same.matches(&p))
    }
}

/// A copy of the database, and what is to be said about its age.
fn database(offline: bool) -> Result<(PathBuf, Option<String>), String> {
    let set = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let cache = set("XDG_CACHE_HOME")
        .or_else(|| if cfg!(windows) { set("LOCALAPPDATA") } else { None })
        .or_else(|| set("HOME").or_else(|| set("USERPROFILE")).map(|h| h.join(".cache")))
        .ok_or("HOME is not set")?
        .join("semadex");
    let dir = cache.join("advisory-db");
    let stamp = cache.join("advisory-db.fetched");
    let age = std::fs::metadata(&stamp).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    let there = dir.join("crates").is_dir();
    if there && age.is_some_and(|a| a < FRESH) {
        return Ok((dir, None));
    }
    let old = || age.map_or("of unknown age".to_owned(), |a| format!("{} days old", a.as_secs() / 86400));
    if offline {
        return if there {
            Ok((dir, Some(format!("the advisories are {}", old()))))
        } else {
            Err("there is no copy of the advisories yet; run it once without `--offline`".into())
        };
    }
    std::fs::create_dir_all(&cache).map_err(|e| format!("{}: {e}", cache.display()))?;
    let git = |args: &[&str], at: &Path| {
        let mut c = Command::new("git");
        c.args(args).current_dir(at).env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null());
        let o = c.output().map_err(|e| format!("could not run git: {e}"))?;
        if o.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&o.stderr).trim().to_owned()) }
    };
    let done = if there {
        git(&["fetch", "--quiet", "--depth=1", DATABASE, "HEAD"], &dir)
            .and_then(|()| git(&["reset", "--quiet", "--hard", "FETCH_HEAD"], &dir))
    } else {
        // Beside its place, so that a broken download is never taken for a copy.
        let new = tempfile::tempdir_in(&cache).map_err(|e| e.to_string())?;
        let to = new.path().join("db");
        git(&["clone", "--quiet", "--depth=1", DATABASE, &to.to_string_lossy()], &cache).and_then(|()| {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::rename(&to, &dir).map_err(|e| e.to_string())
        })
    };
    match done {
        Ok(()) => {
            let _ = std::fs::write(&stamp, "");
            Ok((dir, None))
        }
        Err(e) if there => Ok((dir, Some(format!("the advisories are {}; new ones could not be fetched: {e}", old())))),
        Err(e) => Err(format!("the advisories could not be fetched from {DATABASE}: {e}")),
    }
}

/// Ids that the project has decided to live with, in the files of cargo-audit and cargo-deny.
fn ignored(root: &Path) -> HashSet<String> {
    let mut out = HashSet::new();
    for f in [".cargo/audit.toml", "audit.toml", "deny.toml", ".cargo/deny.toml"] {
        let Ok(t) = std::fs::read_to_string(root.join(f)) else { continue };
        let Ok(doc) = Document::parse(t.as_str()) else { continue };
        let list = doc.get("advisories").and_then(|a| a.get("ignore")).and_then(|i| i.as_array());
        for v in list.into_iter().flatten() {
            let id = v.as_str().or_else(|| v.as_inline_table().and_then(|t| t.get("id")).and_then(|v| v.as_str()));
            out.extend(id.map(str::to_owned));
        }
    }
    out
}

/// Where the project's code names what the functions belong to: the type, or the function itself.
fn named(files: &[(PathBuf, String)], functions: &[String]) -> Vec<(PathBuf, usize)> {
    let of = |f: &String| {
        let parts: Vec<&str> = f.split("::").collect();
        let owner = parts.len().checked_sub(2).map(|i| parts[i]).filter(|o| o.starts_with(char::is_uppercase));
        owner.or(parts.last().copied()).map(str::to_owned)
    };
    let words: HashSet<String> = functions.iter().filter_map(of).collect();
    let mut out = Vec::new();
    for (f, t) in files {
        for (i, l) in t.lines().enumerate() {
            let code = l.split("//").next().unwrap_or("");
            if code.split(|c| !text::is_name_char(c)).any(|w| words.contains(w)) {
                out.push((f.clone(), i + 1));
            }
        }
    }
    out
}

pub fn run(e: &Engine, p: &Value) -> Answer {
    let mut offline = false;
    for a in p["args"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        match a {
            "--offline" => offline = true,
            a => return Err(failure(format!("`{a}` is not known here; there is only `--offline`"))),
        }
    }
    let cwd = Path::new(p["cwd"].as_str().unwrap_or("/"));
    let near = cwd.join(manifest::NAME);
    let w = e
        .workspace(&near)
        .or_else(|| e.workspace(&e.root().join(manifest::NAME)))
        .ok_or_else(|| failure("there is no Cargo project here"))?;
    let root = w.root.clone();
    let file = root.join("Cargo.lock");
    let text = std::fs::read_to_string(&file).map_err(|_| failure("there is no Cargo.lock; `cargo generate-lockfile` makes one"))?;
    let all = lock(&text).map_err(failure)?;
    let (db, age) = database(offline).map_err(failure)?;
    if let Some(a) = age {
        e.left_out(&a);
    }
    let ignored = ignored(&root);
    let mut left = 0;
    let mut sources: Option<Vec<(PathBuf, String)>> = None;
    let mut found: BTreeMap<(usize, String), (String, Value)> = BTreeMap::new();
    for (i, c) in all.iter().enumerate().filter(|(_, c)| c.public) {
        for f in std::fs::read_dir(db.join("crates").join(&c.name)).into_iter().flatten().flatten() {
            let Some(a) = std::fs::read_to_string(f.path()).ok().and_then(|t| advisory(&t)).filter(|a| a.hits(&c.version)) else {
                continue;
            };
            if ignored.contains(&a.id) {
                left += 1;
                continue;
            }
            let rank = match a.kind.as_deref() {
                None => 0,
                Some("unsound") => 1,
                _ => 2,
            };
            let way = way(&all, i);
            let fixed: Vec<String> = a.patched.iter().map(VersionReq::to_string).collect();
            let mut t = format!("{} {}: {}\n  {}", c.name, c.version, a.title, a.url);
            if !way.is_empty() {
                t.push_str(&format!("\n  needed by {}", way.join(" > ")));
            }
            let update = a.is_near(&c.version).then(|| {
                format!(
                    "cargo update {}",
                    if all.iter().filter(|o| o.name == c.name).count() > 1 { format!("{}@{}", c.name, c.version) } else { c.name.clone() }
                )
            });
            match (fixed.is_empty(), &update) {
                (true, _) if rank == 2 => {}
                (true, _) => t.push_str("\n  no version is fixed"),
                (_, Some(u)) => t.push_str(&format!("\n  fixed in {}; `{u}` gets it", fixed.join(" or "))),
                _ => t.push_str(&format!("\n  fixed in {}, which whoever needs it has to allow first", fixed.join(" or "))),
            }
            if !a.platforms.is_empty() {
                t.push_str(&format!("\n  only on {}", a.platforms.join(", ")));
            }
            let mut uses = Vec::new();
            if !a.functions.is_empty() {
                let sources = sources.get_or_insert_with(|| {
                    let rust = text::files_below(&root).filter(|f| f.extension().is_some_and(|e| e == "rs"));
                    rust.filter_map(|f| Some((f.strip_prefix(&root).unwrap_or(&f).to_owned(), std::fs::read_to_string(&f).ok()?))).collect()
                });
                let places = named(sources, &a.functions);
                t.push_str(&format!("\n  it is about {}", a.functions.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ")));
                t.push_str(&match places.len() {
                    0 => "; your own code doesn't name it, but other crates may".to_owned(),
                    n => {
                        let shown: Vec<String> = places.iter().take(PLACES).map(|(f, l)| format!("{}:{l}", crate::text::slash(f))).collect();
                        format!(
                            "; that name is in your code at {}{}",
                            shown.join(", "),
                            if n > PLACES { format!(" and {} more", n - PLACES) } else { String::new() }
                        )
                    }
                });
                uses = places.iter().map(|(f, l)| json!({"file": f, "line": l})).collect();
            }
            let data = json!({"id": a.id, "crate": c.name, "version": c.version.to_string(), "title": a.title, "url": a.url,
                "kind": a.kind.as_deref().unwrap_or("vulnerability"), "fixed_in": fixed, "update": update, "needed_by": way,
                "functions": a.functions, "platforms": a.platforms, "named_at": uses});
            found.insert((rank, format!("{} {} {}", c.name, c.version, a.id)), (t, data));
        }
    }
    let count = |rank: usize| found.keys().filter(|(r, _)| *r == rank).count();
    let mut out = Vec::new();
    for (rank, title) in
        [(0, "Vulnerabilities:"), (1, "Safe functions that can break memory safety:"), (2, "No longer maintained, or other notices:")]
    {
        if count(rank) > 0 {
            out.push(title.to_owned());
            out.extend(found.iter().filter(|((r, _), _)| *r == rank).map(|(_, (t, _))| t.clone()));
            out.push(String::new());
        }
    }
    let public = all.iter().filter(|c| c.public).count();
    out.push(format!("{public} crates of Cargo.lock looked up: {} vulnerabilities, {} unsound, {} notices", count(0), count(1), count(2)));
    if left > 0 {
        out.push(format!("{left} more are ignored by the project's audit.toml or deny.toml"));
    }
    let list: Vec<&Value> = found.values().map(|(_, d)| d).collect();
    Ok(json!({"ok": count(0) == 0, "text": out.join("\n"), "data": {"advisories": list, "crates": public, "ignored": left}}))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "```toml\n[advisory]\nid = \"RUSTSEC-2026-0001\"\npackage = \"x\"\n\n[versions]\npatched = [\">= 1.51.6, < 1.52.0\", \">= 1.53.3\"]\nunaffected = [\"< 0.3.2\"]\n\n[affected]\nos = [\"windows\"]\n\n[affected.functions]\n\"x::io::Fd::new\" = [\">= 0.3.2\"]\n```\n\n# `Fd` is wrong\n\nText.\n";

    #[test]
    fn versions_decide() {
        let a = advisory(FILE).unwrap();
        let v = |t: &str| Version::parse(t).unwrap();
        assert_eq!((a.title.as_str(), a.kind.as_deref(), a.platforms.len()), ("`Fd` is wrong", None, 1));
        assert_eq!(["0.3.1", "0.3.2", "1.51.7", "1.52.0", "1.54.0"].map(|t| a.hits(&v(t))), [false, true, false, true, false]);
        assert!(a.is_near(&v("1.52.0")) && !a.is_near(&v("0.3.2")));
        assert_eq!(advisory(&FILE.replace("package =", "withdrawn = \"2026-01-01\"\npackage =")), None);
    }

    #[test]
    fn the_shortest_way_is_told() {
        let all = lock(
            "[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"a\", \"b 2.0.0\"]\n\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\ndependencies = [\"b 1.0.0\"]\n\n\
             [[package]]\nname = \"b\"\nversion = \"1.0.0\"\n source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"b\"\nversion = \"2.0.0\"\nsource = \"git+https://x\"\n",
        )
        .unwrap();
        assert_eq!((way(&all, 2), way(&all, 3)), (vec!["app".to_owned(), "a 1.0.0".into()], vec!["app".to_owned()]));
        assert_eq!(all.iter().map(|c| c.public).collect::<Vec<_>>(), [false, true, true, false]);
    }

    #[test]
    fn own_code_is_searched_for_the_type() {
        let files = [(PathBuf::from("a.rs"), "// Fd::new\nlet x = io::Fd::new();\nlet new = 1;\n".to_owned())];
        assert_eq!(named(&files, &["x::io::Fd::new".into()]), [(PathBuf::from("a.rs"), 2)]);
    }
}

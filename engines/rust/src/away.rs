//! Rust without Cargo: single files that are built with `rustc`, and projects of other build tools that describe
//! their crates in a `rust-project.json`, as Bazel and Buck can write it.
//!
//! All tools here speak Cargo. So such a project gets a copy of its files in the cache, with a `Cargo.toml` that says
//! the same. The rest of the engine works in the copy and knows nothing of this: paths are translated where messages
//! come in and go out.

use crate::text;
use proc_macro2::{TokenStream, TokenTree};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, hash_map::DefaultHasher};
use std::fmt::Write;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Descriptions of a project, as rust-analyzer finds them too.
const DESCRIBED: [&str; 2] = ["rust-project.json", ".rust-project.json"];
/// Signs of a build tool that knows more of the crates than their files tell.
const OTHER_TOOLS: [(&str, &str); 7] = [
    ("MODULE.bazel", "Bazel: `bazel run @rules_rust//tools/rust_analyzer:gen_rust_project`"),
    ("WORKSPACE.bazel", "Bazel: `bazel run @rules_rust//tools/rust_analyzer:gen_rust_project`"),
    ("WORKSPACE", "Bazel: `bazel run @rules_rust//tools/rust_analyzer:gen_rust_project`"),
    (".buckconfig", "Buck: `rust-project develop`"),
    ("Kbuild", "the Linux kernel: `make rust-analyzer`"),
    ("meson.build", "Meson: it is in the build folder"),
    ("BUILD.gn", "GN: `gn gen --export-rust-project`"),
];
/// The file of a copy that says what it is a copy of.
const HOME: &str = ".semadex-home";
const CONFIG: &str = ".cargo/config.toml";
/// Other build tools don't tell the compiler which names `cfg` knows, and libraries can forbid others.
const UNCHECKED: [&str; 2] = ["--check-cfg=cfg(any())", "--check-cfg=cfg(feature, values(any()))"];
/// A function for build scripts.
const COPY: &str = "
fn copy(from: &std::path::Path, to: &std::path::Path) {
    let _ = std::fs::create_dir_all(to);
    for e in std::fs::read_dir(from).into_iter().flatten().flatten() {
        let (a, b) = (e.path(), to.join(e.file_name()));
        if a.is_dir() { copy(&a, &b) } else { drop(std::fs::copy(&a, &b)) }
    }
}
";
/// Folder of the copy for the packages that have no folder of their own.
const EXTRA: &str = "semadex-crates";
/// More crates than this are the test cases of a compiler, not programs.
const MOST_ROOTS: usize = 400;
/// Other files are only copied for `include_str!` and the like.
const LARGE: u64 = 1 << 20;

static AWAY: OnceLock<Away> = OnceLock::new();

pub struct Away {
    home: PathBuf,
    place: PathBuf,
}

/// The copy that this engine works in, if there is one.
pub fn get() -> Option<&'static Away> {
    AWAY.get()
}

/// Why nothing is checked in a folder without a `Cargo.toml`, and what would help.
pub fn missing(root: &Path) -> String {
    let tool = OTHER_TOOLS.iter().find(|(f, _)| root.join(f).exists());
    let help = tool.map_or(String::new(), |(_, how)| {
        format!(". A `rust-project.json` beside it tells how the crates are built; to write it with {how}")
    });
    format!("no Cargo.toml in this folder or above it, so this file was not checked{help}")
}

/// Copies the project if it does without Cargo.
pub fn begin(home: &Path) {
    if let Some(a) = Away::of(home) {
        let _ = AWAY.set(a);
    }
}

fn is_rust(p: &Path) -> bool {
    p.extension().is_some_and(|e| e == "rs")
}

impl Away {
    fn of(home: &Path) -> Option<Away> {
        if home.join("Cargo.toml").exists() || home.parent().is_none() {
            return None;
        }
        let copies = cache()?.join("semadex/rust");
        // Messages about the index name it.
        let name = crate_name(&home.file_name().unwrap_or_default().to_string_lossy());
        let place = copies.join(format!("{name}-{:016x}", hash(home)));
        let a = Away { home: home.to_owned(), place };
        let files = a.files();
        if description(home).is_none() && !is_loose(home, &files) {
            return None;
        }
        sweep(&copies);
        a.fill(&files).ok()?;
        Some(a)
    }

    /// What Cargo has to be told to find the copy, as a person would write it.
    pub fn option(&self) -> String {
        let home = std::env::var("HOME").unwrap_or_default();
        let at = self.place.join("Cargo.toml").to_string_lossy().into_owned();
        match at.strip_prefix(&home).filter(|r| !home.is_empty() && r.starts_with('/')) {
            Some(rest) => format!("--manifest-path=~{rest}"),
            None => format!("--manifest-path={at}"),
        }
    }

    /// The project's files that a build can need.
    fn files(&self) -> Vec<PathBuf> {
        let mut all: Vec<PathBuf> = text::files_below(&self.home).filter(|f| f.is_file()).collect();
        // Hidden ones that Cargo or rustup go by.
        let hidden = [".cargo/config.toml", ".rustfmt.toml", ".clippy.toml"].map(|f| self.home.join(f));
        all.extend(hidden.into_iter().filter(|f| f.is_file()));
        all
    }

    /// Brings the copy up to date. Returns whether its crates changed.
    pub fn refresh(&self) -> bool {
        self.fill(&self.files()).unwrap_or(false)
    }

    fn fill(&self, files: &[PathBuf]) -> std::io::Result<bool> {
        std::fs::create_dir_all(&self.place)?;
        // Tells the walk through the files, and backup programs, that this is no project.
        put(&self.place.join(HOME), self.home.to_string_lossy().as_bytes())?;
        let mut kept = HashSet::new();
        for f in files {
            let Ok(inside) = f.strip_prefix(&self.home) else { continue };
            if inside == Path::new("Cargo.lock") || !is_rust(f) && f.metadata().is_ok_and(|m| m.len() > LARGE) {
                continue;
            }
            let to = self.place.join(inside);
            let mut content = std::fs::read(f)?;
            if is_rust(f) && content.starts_with(b"#!") || content.starts_with(b"---") {
                blank(&mut content);
            }
            put(&to, &content)?;
            kept.insert(to);
        }
        let manifests = match description(&self.home) {
            Some((at, d)) => self.described(&at, &d),
            None => self.loose(files),
        };
        if description(&self.home).is_some() {
            let config = self.place.join(CONFIG);
            let own = if kept.contains(&config) { std::fs::read_to_string(&config)? } else { String::new() };
            if let Ok(mut d) = own.parse::<toml_edit::DocumentMut>() {
                let build = d.entry("build").or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
                if let Some(build) = build.as_table_like_mut().filter(|b| !b.contains_key("rustflags")) {
                    build.insert("rustflags", toml_edit::value(UNCHECKED.into_iter().collect::<toml_edit::Array>()));
                    put(&config, d.to_string().as_bytes())?;
                }
            }
        }
        let mut changed = false;
        for (f, t) in &manifests {
            changed |= put(f, t.as_bytes())?;
            kept.insert(f.clone());
        }
        let old: Vec<PathBuf> = text::files_below(&self.place).filter(|f| f.is_file() && !kept.contains(f)).collect();
        for f in old.iter().filter(|f| f.file_name().is_none_or(|n| n != "Cargo.lock")) {
            changed |= f.file_name().is_some_and(|n| n == "Cargo.toml");
            std::fs::remove_file(f)?;
        }
        Ok(changed)
    }

    /// One package with a target for each file that no other one includes, and one for each script that brings its
    /// own manifest.
    fn loose(&self, files: &[PathBuf]) -> BTreeMap<PathBuf, String> {
        let (roots, texts) = roots(files);
        let edition = files.iter().find_map(|f| said_edition(f)).unwrap_or("2024".into());
        let inside = |f: &Path| f.strip_prefix(&self.home).unwrap_or(f).to_owned();
        let name = |f: &Path| {
            let long = inside(f).with_extension("").iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join("_");
            let short = f.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let once = roots.iter().filter(|r| r.file_stem() == f.file_stem()).count() == 1;
            crate_name(if once { &short } else { &long })
        };
        let mut out = BTreeMap::new();
        let mut members = Vec::new();
        let (scripts, plain): (Vec<&PathBuf>, Vec<&PathBuf>) = roots.iter().partition(|f| front(&texts[*f]).is_some());
        for f in scripts {
            let own = front(&texts[f]).map(|r| &texts[f][r]).unwrap_or("");
            let folder = format!("{EXTRA}/{}", name(f));
            if let Some(t) = script_manifest(own, &name(f), &self.place.join(inside(f))) {
                out.insert(self.place.join(&folder).join("Cargo.toml"), t);
                members.push(quoted(&folder));
            }
        }
        let is_bin = |f: &Path| has_main(&texts[f]);
        let libs = plain.iter().filter(|f| !is_bin(f)).count();
        let workspace = format!("[workspace]\nresolver = \"3\"\nmembers = [{}]\n", members.join(", "));
        let mut t = if plain.is_empty() { workspace } else { manifest("loose", &edition, &workspace) };
        for f in plain {
            let path = quoted(&inside(f).to_string_lossy());
            let name = quoted(&name(f));
            let _ = match (is_bin(f), libs) {
                (true, _) => write!(t, "\n[[bin]]\nname = {name}\npath = {path}\n"),
                (false, 1) => write!(t, "\n[lib]\nname = {name}\npath = {path}\n"),
                // A package has only one library, and as many examples as it likes.
                (false, _) => write!(t, "\n[[example]]\nname = {name}\npath = {path}\ncrate-type = [\"lib\"]\ntest = true\n"),
            };
        }
        out.insert(self.place.join("Cargo.toml"), t);
        out
    }

    /// The manifests for the crates in a `rust-project.json`, and build scripts that set what it asks for.
    fn described(&self, at: &Path, d: &Value) -> BTreeMap<PathBuf, String> {
        let crates = Crate::all(at, d);
        let used: HashSet<usize> = crates.iter().flatten().flat_map(|c| c.deps.iter().map(|d| d.1)).collect();
        let at = |c: &Crate| c.file.strip_prefix(&self.home).map_or(c.file.clone(), |f| self.place.join(f));
        // Which crates are one package. Programs go with the library beside them.
        let mut groups: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
        let mut roots = HashSet::new();
        for (i, c) in crates.iter().enumerate() {
            let Some(c) = c else { continue };
            let inside = c.file.starts_with(&self.home);
            let folder = c.file.parent().unwrap_or(&c.file);
            let folder = if folder.ends_with("src") { folder.parent().unwrap_or(folder) } else { folder };
            let folder = folder.strip_prefix(&self.home).map_or(folder.to_owned(), |f| self.place.join(f));
            let is_lib = !c.is_program(used.contains(&i));
            let taken = groups.get(&folder).is_some_and(|g| {
                let same = |k: &usize| crates[*k].as_ref().is_some_and(|o| o.sets() == c.sets() && o.edition == c.edition);
                !g.iter().all(same) || is_lib && g.iter().any(|k| !crates[*k].as_ref().is_some_and(|o| o.is_program(used.contains(k))))
            });
            // The tests of a crate are listed as one more crate of the same files.
            if !roots.insert(c.file.clone()) && !used.contains(&i) {
                continue;
            }
            let folder = match (inside, taken) {
                (true, false) => folder,
                (true, true) => self.place.join(EXTRA).join(format!("{i}-{}", c.name)),
                // Not of the project: beside it, where its problems are not reported.
                (false, _) => self.place.with_extension("deps").join(format!("{i}-{}", c.name)),
            };
            groups.entry(folder).or_default().push(i);
        }
        let home_of: HashMap<usize, &PathBuf> = groups.iter().flat_map(|(f, g)| g.iter().map(move |i| (*i, f))).collect();
        let mut out = BTreeMap::new();
        for (folder, group) in &groups {
            let all: Vec<(usize, &Crate)> = group.iter().filter_map(|i| Some((*i, crates[*i].as_ref()?))).collect();
            let Some((first, c)) = all.first() else { continue };
            let is_main = *folder == self.place;
            let mut t = manifest(&format!("{}-{first}", c.name), &c.edition, if is_main { "WORKSPACE" } else { "" });
            let (features, cfgs) = c.sets();
            if !cfgs.is_empty() || !c.env.is_empty() {
                let script = folder.join("semadex-build.rs");
                let mut s = String::from("fn main() {\n");
                for f in cfgs {
                    let name = f.split('=').next().unwrap_or(f).trim();
                    let _ = writeln!(
                        s,
                        "    println!(\"cargo::rustc-check-cfg=cfg({{}})\", {});",
                        quoted(&if f.contains('=') { format!("{name}, values(any())") } else { name.to_owned() })
                    );
                    let _ = writeln!(s, "    println!(\"cargo::rustc-cfg={{}}\", {});", quoted(f));
                }
                // Cargo has its own idea of this one, so what is in there goes to that place.
                if let Some(made) = c.env.get("OUT_DIR") {
                    let _ = writeln!(
                        s,
                        "    copy(std::path::Path::new({}), std::path::Path::new(&std::env::var(\"OUT_DIR\").unwrap()));",
                        quoted(made)
                    );
                    let _ = writeln!(s, "    println!(\"cargo::rerun-if-changed={{}}\", {});", quoted(made));
                }
                for (k, v) in c.env.iter().filter(|(k, _)| *k != "OUT_DIR") {
                    let _ = writeln!(s, "    println!(\"cargo::rustc-env={{}}\", {});", quoted(&format!("{k}={v}")));
                }
                s.push_str("    println!(\"cargo::rerun-if-changed=semadex-build.rs\");\n}\n");
                if c.env.contains_key("OUT_DIR") {
                    s.push_str(COPY);
                }
                out.insert(script, s);
                t = t.replacen("build = false", "build = \"semadex-build.rs\"", 1);
            }
            for (i, c) in &all {
                let path = quoted(&at(c).to_string_lossy());
                let name = quoted(&c.name);
                let _ = match c.is_program(used.contains(i)) {
                    true => write!(t, "\n[[bin]]\nname = {name}\npath = {path}\n"),
                    false => write!(t, "\n[lib]\nname = {name}\npath = {path}\nproc-macro = {}\ndoctest = false\n", c.is_macro),
                };
            }
            if !features.is_empty() {
                let list: Vec<String> = features.iter().filter(|f| *f != "default").map(|f| quoted(f)).collect();
                let _ = write!(t, "\n[features]\ndefault = [{}]\n", list.join(", "));
                for f in features.iter().filter(|f| *f != "default") {
                    let _ = writeln!(t, "{} = []", quoted(f));
                }
            }
            let deps: BTreeSet<&(String, usize)> = all.iter().flat_map(|(_, c)| &c.deps).collect();
            if !folder.starts_with(&self.place) {
                t.push_str("\n[lints.rust]\nwarnings = \"allow\"\n");
            }
            t.push_str("\n[dependencies]\n");
            for (name, to) in deps {
                let (Some(home), Some(c)) = (home_of.get(to), crates[*to].as_ref()) else { continue };
                if *home != folder {
                    let first = groups[*home][0];
                    let package = quoted(&format!("{}-{first}", crates[first].as_ref().map_or(&c.name, |c| &c.name)));
                    let _ = writeln!(t, "{} = {{ package = {package}, path = {} }}", quoted(name), quoted(&home.to_string_lossy()));
                }
            }
            out.insert(folder.join("Cargo.toml"), t);
        }
        let members: Vec<String> = groups
            .keys()
            .filter(|f| f.starts_with(&self.place) && **f != self.place)
            .map(|f| quoted(&f.strip_prefix(&self.place).unwrap_or(f).to_string_lossy()))
            .collect();
        let workspace = format!("[workspace]\nresolver = \"3\"\nmembers = [{}]\n", members.join(", "));
        let main = out.entry(self.place.join("Cargo.toml")).or_insert_with(|| "WORKSPACE".into());
        *main = main.replacen("WORKSPACE", &workspace, 1);
        out
    }

    /// Writes the new text of a file of the copy to the project itself.
    pub fn give_back(&self, f: &Path, new: &str) -> std::io::Result<()> {
        let Ok(inside) = f.strip_prefix(&self.place) else { return Ok(()) };
        let home = self.home.join(inside);
        let old = std::fs::read_to_string(&home)?;
        // The copy has no manifest at the start of a script.
        let kept = front(&old).map_or(0, |r| old[r.end..].find('\n').map_or(old.len(), |i| r.end + i));
        let new = if kept > 0 { format!("{}{}", &old[..kept], new.get(kept..).unwrap_or("")) } else { new.to_owned() };
        if old == new { Ok(()) } else { std::fs::write(home, new) }
    }

    /// Formats with rustfmt, which finds the modules of a file itself. It would not accept a script's manifest.
    fn format(&self, args: &[String]) -> std::process::ExitCode {
        let shown = |b: &[u8]| String::from_utf8_lossy(b).replace(&*self.place.to_string_lossy(), &self.home.to_string_lossy());
        let mut good = true;
        let all = crate::cargo::targets(&self.place);
        let own = |f: &Path| f.strip_prefix(&self.place).map(|i| self.home.join(i)).unwrap_or(f.to_owned());
        let is_script = |f: &Path| std::fs::read_to_string(own(f)).is_ok_and(|t| front(&t).is_some());
        let editions = said_editions(&self.place);
        let (scripts, plain): (Vec<_>, Vec<_>) =
            all.iter().filter(|t| t.root.starts_with(&self.place) && own(&t.root).is_file()).partition(|t| is_script(&t.root));
        let mut c = Vec::new();
        for t in plain {
            let mut r = crate::cargo::command("rustfmt");
            r.args(["--edition", editions.get(&t.root).map_or("2024", String::as_str)]).args(args).arg(&t.root).current_dir(&self.place);
            c.push(r);
        }
        for mut r in c {
            match r.output() {
                Ok(o) => {
                    print!("{}", shown(&o.stdout));
                    eprint!("{}", shown(&o.stderr));
                    good &= o.status.success();
                }
                Err(e) => {
                    eprintln!("error: could not run rustfmt: {e}");
                    return 1.into();
                }
            }
        }
        for f in self.files().iter().filter(|f| is_rust(f)) {
            let copy = self.place.join(f.strip_prefix(&self.home).unwrap_or(f));
            if let Ok(new) = std::fs::read_to_string(&copy)
                && let Err(e) = self.give_back(&copy, &new)
            {
                eprintln!("error: {}: {e}", f.display());
                good = false;
            }
        }
        for t in scripts {
            let f = own(&t.root);
            let edition = editions.get(&t.root).map_or("2024", String::as_str);
            if let Err(e) = format_script(&f, edition, args.iter().any(|a| a == "--check")) {
                eprintln!("error: {}: {e}", f.display());
                good = false;
            }
        }
        if good { 0.into() } else { 1.into() }
    }

    /// Paths in what the core asks.
    pub fn inward(&self, v: &mut Value) {
        match v {
            Value::String(s) => {
                let is_uri = s.starts_with("file://");
                let path = if is_uri { text::path_of(s) } else { Some(PathBuf::from(&*s)) };
                // `src/a.rs:3:4` is a path for this purpose.
                if let Some(i) = path.as_deref().and_then(|p| p.strip_prefix(&self.home).ok()) {
                    let to = if i.as_os_str().is_empty() { self.place.clone() } else { self.place.join(i) };
                    *s = if is_uri { text::uri(&to) } else { to.to_string_lossy().into_owned() };
                }
            }
            Value::Array(l) => l.iter_mut().for_each(|v| self.inward(v)),
            // What a file holds stays as it is, but for the manifest of a script.
            Value::Object(o) => o.iter_mut().for_each(|(k, v)| match v {
                Value::String(t) if k == "text" => {
                    if front(t).is_some() {
                        let mut new = std::mem::take(t).into_bytes();
                        blank(&mut new);
                        *t = String::from_utf8(new).unwrap_or_default();
                    }
                }
                _ if k == "newText" => {}
                v => self.inward(v),
            }),
            _ => {}
        }
    }

    /// Paths in what it is told.
    pub fn outward(&self, v: &mut Value) {
        let place = self.place.to_string_lossy();
        let place_uri = text::uri(&self.place);
        match v {
            Value::String(s) => {
                if s.contains(&place_uri) || s.contains(&*place) {
                    *s = s.replace(&place_uri, &text::uri(&self.home)).replace(&*place, &self.home.to_string_lossy());
                }
            }
            Value::Array(l) => l.iter_mut().for_each(|v| self.outward(v)),
            Value::Object(o) => {
                // `changes` of an edit has files as keys.
                if o.keys().any(|k| k.contains(&place_uri) || k.contains(&*place)) {
                    let all = std::mem::take(o);
                    for (k, v) in all {
                        let mut k = json!(k);
                        self.outward(&mut k);
                        o.insert(k.as_str().unwrap_or("").to_owned(), v);
                    }
                }
                o.values_mut().for_each(|v| self.outward(v));
            }
            _ => {}
        }
    }
}

/// A command of Cargo for a project that does without, such as `run tool.rs`, as it is for the copy.
fn for_copy(a: &Away, root: &Path, args: &[String]) -> Result<Vec<String>, String> {
    let mut args = args.to_vec();
    // A program is named by its file.
    if let Some(f) = args.get(1).filter(|f| args[0] == "run" && f.ends_with(".rs")) {
        let at = crate::cargo::normal(&root.join(f));
        let at = at.strip_prefix(&a.home).map_or(at.clone(), |i| a.place.join(i));
        let all = crate::cargo::targets(&a.place);
        let t = all.into_iter().find(|t| t.root == at && t.kind == "bin").ok_or(format!("{f} is no program of its own"))?;
        let rest = args.split_off(2);
        args.truncate(1);
        args.extend(["-q".into(), "-p".into(), t.package_name, "--bin".into(), t.written]);
        // What follows is for the program.
        if !rest.is_empty() && rest[0] != "--" {
            args.push("--".into());
        }
        args.extend(rest);
    }
    let mut own = vec![format!("--manifest-path={}", a.place.join("Cargo.toml").display())];
    // Cargo reads it only when it starts in that folder.
    if a.place.join(CONFIG).is_file() {
        own.push(format!("--config={}", a.place.join(CONFIG).display()));
    }
    let at = args.len().min(1);
    args.splice(at..at, own);
    Ok(args)
}

/// Runs a command of Cargo for a project that does without: `rust-engine cargo test`.
pub fn cargo(args: &[String]) -> std::process::ExitCode {
    let root = std::env::current_dir().unwrap_or_default();
    let fail = |why: String| {
        eprintln!("error: {why}");
        std::process::ExitCode::from(1)
    };
    let Some(a) = Away::of(&root) else { return fail(missing(&root)) };
    if args.first().is_some_and(|c| c == "fmt") {
        return a.format(&args[1..]);
    }
    let args = match for_copy(&a, &root, args) {
        Ok(args) => args,
        Err(e) => return fail(e),
    };
    match crate::cargo::command("cargo").args(args).stdin(std::process::Stdio::inherit()).status() {
        Ok(s) => (s.code().unwrap_or(1) as u8).into(),
        Err(e) => fail(format!("could not run cargo: {e}")),
    }
}

/// Arguments of Cargo and variables for it.
type Call = (Vec<String>, Vec<(String, String)>);

/// The same for a program to debug: with options that make it name the files of the project, not those of the copy.
pub fn to_debug(root: &Path, args: &[String]) -> Result<Option<Call>, String> {
    let Some(a) = Away::of(root) else { return Ok(None) };
    let args = for_copy(&a, root, args)?;
    let remap = format!("--remap-path-prefix={}={}", a.place.display(), a.home.display());
    // Its own folder: other options mean that everything is built again.
    let target = a.place.join("target/debugger").to_string_lossy().into_owned();
    let flags = std::iter::once(remap.as_str()).chain(UNCHECKED).collect::<Vec<_>>().join("\x1f");
    Ok(Some((args, vec![("CARGO_ENCODED_RUSTFLAGS".into(), flags), ("CARGO_TARGET_DIR".into(), target)])))
}

/// The edition of each target in the workspace at `root`.
fn said_editions(root: &Path) -> HashMap<PathBuf, String> {
    let mut out = HashMap::new();
    for p in crate::cargo::packages(root) {
        for t in p["targets"].as_array().into_iter().flatten() {
            if let (Some(f), Some(e)) = (t["src_path"].as_str(), t["edition"].as_str()) {
                out.insert(PathBuf::from(f), e.to_owned());
            }
        }
    }
    out
}

/// Formats what follows on the manifest of a script.
fn format_script(f: &Path, edition: &str, check: bool) -> Result<(), String> {
    use std::io::Write;
    let text = std::fs::read_to_string(f).map_err(|e| e.to_string())?;
    let Some(r) = front(&text) else { return Ok(()) };
    let end = r.end + text[r.end..].find('\n').map_or(text.len() - r.end, |i| i + 1);
    let mut c = crate::cargo::command("rustfmt");
    c.args(["--edition", edition]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
    let mut child = c.current_dir(f.parent().unwrap_or(f)).spawn().map_err(|e| format!("could not run rustfmt: {e}"))?;
    child.stdin.take().expect("piped").write_all(&text.as_bytes()[end..]).map_err(|e| e.to_string())?;
    let done = child.wait_with_output().map_err(|e| e.to_string())?;
    if !done.status.success() {
        return Err("rustfmt could not format it".into());
    }
    let empty = &text[end..text[end..].find(|c: char| !c.is_whitespace()).map_or(end, |i| end + i)];
    let new = format!("{}{}{}", &text[..end], if empty.is_empty() { "" } else { "\n" }, String::from_utf8_lossy(&done.stdout));
    match (new == text, check) {
        (true, _) => Ok(()),
        (false, true) => Err("is not formatted".into()),
        _ => std::fs::write(f, new).map_err(|e| e.to_string()),
    }
}

/// The manifest that a script begins with: the lines between two lines of dashes.
fn front(t: &str) -> Option<std::ops::Range<usize>> {
    let start = if t.starts_with("#!") && !t.starts_with("#![") { t.find('\n')? + 1 } else { 0 };
    let start = start + (t[start..].len() - t[start..].trim_start().len());
    let dashes = t[start..].len() - t[start..].trim_start_matches('-').len();
    if dashes < 3 {
        return None;
    }
    let from = start + t[start..].find('\n')? + 1;
    let fence = &t[start..start + dashes];
    let mut at = from;
    for l in t[from..].split_inclusive('\n') {
        if l.trim_end() == fence {
            return Some(from..at);
        }
        at += l.len();
    }
    None
}

/// Spaces in place of a script's manifest, which only a nightly compiler accepts. All places stay what they are.
fn blank(t: &mut [u8]) {
    let range = std::str::from_utf8(t).ok().and_then(|s| {
        let r = front(s)?;
        let from = s[..r.start].trim_end().rfind('\n').map_or(0, |i| i + 1);
        Some(from..r.end + s[r.end..].find('\n').unwrap_or(s.len() - r.end))
    });
    if let Some(r) = range {
        t[r].iter_mut().filter(|b| **b != b'\n').for_each(|b| *b = b' ');
    }
}

/// The manifest of a script as one of a package.
fn script_manifest(own: &str, name: &str, file: &Path) -> Option<String> {
    let mut d: toml_edit::DocumentMut = own.parse().ok()?;
    for k in ["workspace", "bin", "lib", "profile", "patch", "replace"] {
        d.remove(k);
    }
    let package = d.entry("package").or_insert(toml_edit::Item::Table(toml_edit::Table::new())).as_table_like_mut()?;
    let default = [("name", name), ("version", "0.0.0"), ("edition", "2024")];
    for (k, v) in default {
        package.entry(k).or_insert(toml_edit::value(v));
    }
    let mut t = d.to_string();
    let _ = write!(t, "\n[[bin]]\nname = {}\npath = {}\n", quoted(name), quoted(&file.to_string_lossy()));
    Some(t)
}

fn cache() -> Option<PathBuf> {
    let set = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let dir = set("XDG_CACHE_HOME")
        .or_else(|| if cfg!(windows) { set("LOCALAPPDATA") } else { None })
        .or_else(|| set("HOME").or_else(|| set("USERPROFILE")).map(|h| h.join(".cache")))?;
    std::fs::create_dir_all(&dir).ok()?;
    // Compilers name files by their true path.
    let real = dir.canonicalize().ok()?;
    #[cfg(windows)]
    if let Some(s) = real.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        return Some(PathBuf::from(s));
    }
    Some(real)
}

/// Removes the copies of projects that are gone.
fn sweep(copies: &Path) {
    for c in std::fs::read_dir(copies).into_iter().flatten().flatten().map(|e| e.path()) {
        if std::fs::read_to_string(c.join(HOME)).is_ok_and(|home| !Path::new(&home).exists()) {
            let _ = std::fs::remove_dir_all(c.with_extension("deps"));
            let _ = std::fs::remove_dir_all(c);
        }
    }
}

fn hash(p: &Path) -> u64 {
    let mut h = DefaultHasher::new();
    p.hash(&mut h);
    h.finish()
}

/// Writes a file unless that is what it holds. Cargo goes by the time of the last change.
fn put(f: &Path, new: &[u8]) -> std::io::Result<bool> {
    if std::fs::read(f).is_ok_and(|old| old == new) {
        return Ok(false);
    }
    if let Some(d) = f.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(f, new)?;
    Ok(true)
}

fn description(home: &Path) -> Option<(PathBuf, Value)> {
    let at = DESCRIBED.iter().map(|f| home.join(f)).find(|f| f.is_file())?;
    let d: Value = serde_json::from_slice(&std::fs::read(&at).ok()?).ok()?;
    d["crates"].is_array().then_some((at, d))
}

/// Files for `rustc` alone. With crates of Cargo or of another tool around, they are part of something else.
fn is_loose(home: &Path, files: &[PathBuf]) -> bool {
    files.iter().any(|f| is_rust(f))
        && !files.iter().any(|f| f.file_name().is_some_and(|n| n == "Cargo.toml"))
        && !OTHER_TOOLS.iter().any(|(f, _)| home.join(f).exists())
        && !home.ancestors().skip(1).any(|d| d.join("Cargo.toml").is_file())
        && (1..=MOST_ROOTS).contains(&roots(files).0.len())
}

fn tokens(t: &str) -> TokenStream {
    let t = match front(t) {
        Some(r) => t[r.end..].split_once('\n').map_or("", |(_, r)| r),
        None if t.starts_with("#!") && !t.starts_with("#![") => t.split_once('\n').map_or("", |(_, r)| r),
        None => t,
    };
    t.parse().unwrap_or_default()
}

fn has_main(t: &str) -> bool {
    let all: Vec<TokenTree> = tokens(t).into_iter().collect();
    all.windows(2).any(|w| matches!(w, [TokenTree::Ident(a), TokenTree::Ident(b)] if a == "fn" && b == "main"))
}

/// The files that are crates of their own, because no other one includes them, and the text of all.
fn roots(files: &[PathBuf]) -> (Vec<PathBuf>, HashMap<PathBuf, String>) {
    let read = |f: &PathBuf| Some((f.clone(), std::fs::read_to_string(f).ok()?));
    let texts: HashMap<PathBuf, String> = files.iter().filter(|f| is_rust(f)).filter_map(read).collect();
    let mut included = HashSet::new();
    for (f, t) in &texts {
        let folder = f.parent().unwrap_or(f);
        parts(tokens(t), &[folder.to_owned(), folder.join(f.file_stem().unwrap_or_default())], &mut |all: Vec<PathBuf>| {
            // A module of a module is in a folder with the name of that one, but only the first file tells which it is.
            if let Some(m) = all.into_iter().rev().map(|m| crate::cargo::normal(&m)).find(|m| m != f && texts.contains_key(m)) {
                included.insert(m);
            }
        });
    }
    let mut roots: Vec<PathBuf> = texts.keys().filter(|f| !included.contains(*f)).cloned().collect();
    roots.sort();
    (roots, texts)
}

/// Where the files can be that a file includes, for each of them.
fn parts(t: TokenStream, folders: &[PathBuf; 2], tell: &mut dyn FnMut(Vec<PathBuf>)) {
    let all: Vec<TokenTree> = t.into_iter().collect();
    let word = |i: usize, s: &str| matches!(all.get(i), Some(TokenTree::Ident(x)) if x == s);
    let sign = |i: usize, c: char| matches!(all.get(i), Some(TokenTree::Punct(p)) if p.as_char() == c);
    let mut path = None;
    for i in 0..all.len() {
        match &all[i] {
            TokenTree::Group(g) if i > 0 && sign(i - 1, '#') => {
                let inner: Vec<TokenTree> = g.stream().into_iter().collect();
                if let [TokenTree::Ident(k), TokenTree::Punct(_), TokenTree::Literal(l)] = &inner[..]
                    && k == "path"
                {
                    path = unquoted(&l.to_string());
                }
            }
            TokenTree::Ident(x) if x == "mod" => {
                let Some(TokenTree::Ident(name)) = all.get(i + 1) else { continue };
                let name = name.to_string().trim_start_matches("r#").to_owned();
                match all.get(i + 2) {
                    Some(TokenTree::Punct(p)) if p.as_char() == ';' => tell(match path.take() {
                        Some(p) => folders.iter().rev().map(|d| d.join(&p)).collect(),
                        None => folders.iter().flat_map(|d| [d.join(&name).join("mod.rs"), d.join(format!("{name}.rs"))]).collect(),
                    }),
                    Some(TokenTree::Group(g)) => parts(g.stream(), &folders.clone().map(|d| d.join(&name)), tell),
                    _ => {}
                }
            }
            TokenTree::Group(g) if i > 1 && sign(i - 1, '!') && word(i - 2, "include") => {
                if let Some(TokenTree::Literal(l)) = g.stream().into_iter().next()
                    && let Some(p) = unquoted(&l.to_string())
                {
                    tell(vec![folders[0].join(p)]);
                }
            }
            TokenTree::Group(g) => parts(g.stream(), folders, tell),
            _ => {}
        }
    }
}

fn unquoted(l: &str) -> Option<String> {
    Some(l.strip_prefix('"')?.strip_suffix('"')?.to_owned())
}

/// The edition that a script or a formatter's settings name.
fn said_edition(f: &Path) -> Option<String> {
    let name = f.file_name()?.to_str()?;
    let known = ["Makefile", "makefile", "GNUmakefile", "justfile", "rustfmt.toml", ".rustfmt.toml", "README.md"];
    if !known.contains(&name) && !["sh", "mk", "yml", "yaml"].iter().any(|e| f.extension().is_some_and(|x| x == *e)) {
        return None;
    }
    let t = std::fs::read_to_string(f).ok()?;
    let year = |i: usize| {
        let rest = t[i + "edition".len()..].trim_start_matches([' ', '=', '"', '\'', ':']);
        rest.get(..4).filter(|y| ["2015", "2018", "2021", "2024"].contains(y)).map(str::to_owned)
    };
    t.match_indices("edition").find_map(|(i, _)| year(i))
}

fn crate_name(s: &str) -> String {
    let s: String = s.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    if s.starts_with(|c: char| c.is_ascii_alphabetic()) { s } else { format!("x{s}") }
}

/// A string of TOML, and of Rust.
fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n"))
}

fn manifest(name: &str, edition: &str, workspace: &str) -> String {
    format!(
        "{workspace}\n[package]\nname = {}\nversion = \"0.0.0\"\nedition = {}\npublish = false\nbuild = false\nautolib = false\n\
         autobins = false\nautoexamples = false\nautotests = false\nautobenches = false\n",
        quoted(name),
        quoted(edition)
    )
}

/// A crate of a `rust-project.json`.
struct Crate {
    name: String,
    file: PathBuf,
    edition: String,
    /// The name it is used by, and which one it is.
    deps: Vec<(String, usize)>,
    features: Vec<String>,
    cfgs: Vec<String>,
    env: BTreeMap<String, String>,
    is_macro: bool,
    kind: Option<String>,
    has_main: bool,
}

impl Crate {
    /// All of them, in the order in which they mention each other. Those of the compiler are left out.
    fn all(at: &Path, d: &Value) -> Vec<Option<Crate>> {
        let base = at.parent().unwrap_or(at);
        let read = |c: &Value| {
            let file = crate::cargo::normal(&base.join(c["root_module"].as_str()?));
            let text = std::fs::read_to_string(&file).ok()?;
            let stem = file.file_stem()?.to_string_lossy().into_owned();
            let name = crate_name(c["display_name"].as_str().unwrap_or(&stem));
            if ["core", "alloc", "std", "test", "proc_macro", "compiler_builtins"].contains(&name.as_str())
                && c["is_workspace_member"] != json!(true)
            {
                return None;
            }
            let list = |k: &str| c[k].as_array().into_iter().flatten();
            // The compiler sets these itself.
            let own = ["test", "debug_assertions", "unix", "windows", "panic", "rust_analyzer"];
            let cfgs = list("cfg").filter_map(Value::as_str).filter(|c| {
                let name = c.split('=').next().unwrap_or("").trim();
                !own.contains(&name) && !name.starts_with("target_")
            });
            let feature = |c: &str| Some(c.strip_prefix("feature")?.trim_start().strip_prefix('=')?.trim().trim_matches('"').to_owned());
            let (features, cfgs): (Vec<&str>, Vec<&str>) = cfgs.partition(|c| feature(c).is_some());
            Some(Crate {
                has_main: has_main(&text),
                name,
                file,
                edition: c["edition"].as_str().unwrap_or("2021").to_owned(),
                deps: list("deps").filter_map(|d| Some((d["name"].as_str()?.to_owned(), d["crate"].as_u64()? as usize))).collect(),
                features: features.into_iter().filter_map(feature).collect(),
                cfgs: cfgs.into_iter().map(str::to_owned).collect(),
                env: c["env"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect(),
                is_macro: c["is_proc_macro"] == json!(true),
                kind: c["build"]["target_kind"].as_str().map(str::to_owned),
            })
        };
        let mut all: Vec<Option<Crate>> = d["crates"].as_array().into_iter().flatten().map(read).collect();
        let there: Vec<bool> = all.iter().map(Option::is_some).collect();
        for c in all.iter_mut().flatten() {
            c.deps.retain(|(_, i)| there.get(*i) == Some(&true));
        }
        all
    }

    fn is_program(&self, used: bool) -> bool {
        match self.kind.as_deref() {
            Some("bin") => true,
            Some("lib") => false,
            _ => self.has_main && !used && !self.is_macro,
        }
    }

    fn sets(&self) -> (&[String], &[String]) {
        (&self.features, &self.cfgs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_keeps_its_lines_without_its_manifest() {
        let t = "#!/usr/bin/env cargo\n---\n[dependencies]\na = \"1\"\n---\nfn main() {}\n";
        assert_eq!(&t[front(t).unwrap()], "[dependencies]\na = \"1\"\n");
        let mut b = t.as_bytes().to_vec();
        blank(&mut b);
        let b = String::from_utf8(b).unwrap();
        assert_eq!((b.len(), b.lines().count()), (t.len(), t.lines().count()));
        assert!(b.starts_with("#!/usr/bin/env cargo\n   \n") && b.trim_end().ends_with("\n   \nfn main() {}"), "{b}");
        for t in ["fn main() {}\n", "#![allow(dead_code)]\n---\n", "---\nnever ends\n", ""] {
            assert_eq!(front(t), None);
        }
        let m = script_manifest("[package]\nedition = \"2021\"\n[dependencies]\na = \"1\"\n", "tool", Path::new("/c/tool.rs")).unwrap();
        assert!(m.contains("edition = \"2021\"") && m.contains("name = \"tool\"") && m.contains("a = \"1\""), "{m}");
    }

    #[test]
    fn files_that_others_include_are_no_crates() {
        let dir = tempfile::tempdir().unwrap();
        let all = [
            ("main.rs", "mod a;\n#[path = \"odd/name.rs\"]\nmod b;\nmod inner { mod deep; }\nfn main() {}"),
            ("a.rs", "mod c;"),
            ("a/c.rs", "include!(\"made.rs\");"),
            ("a/made.rs", ""),
            ("odd/name.rs", ""),
            ("inner/deep.rs", ""),
            ("c.rs", "pub fn alone() {}"),
            ("tool.rs", "#!/usr/bin/env x\nfn main() {}"),
        ];
        let files: Vec<PathBuf> = all.iter().map(|(f, _)| dir.path().join(f)).collect();
        for (f, (_, t)) in files.iter().zip(all) {
            put(f, t.as_bytes()).unwrap();
        }
        let (roots, texts) = roots(&files);
        let names: Vec<_> = roots.iter().map(|f| f.file_name().unwrap().to_str().unwrap()).collect();
        assert_eq!(names, ["c.rs", "main.rs", "tool.rs"]);
        assert_eq!(roots.iter().map(|f| has_main(&texts[f])).collect::<Vec<_>>(), [false, true, true]);
    }
}

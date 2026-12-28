//! Errors and warnings from the project's own compiler: `cargo check`, read as JSON.
//!
//! Only the compiler knows all errors of a Rust program, borrow checking above all, so nothing
//! else is asked. Cargo compiles only what changed since the last run.

use crate::child::failure;
use crate::{manifest, text};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Cargo is not asked again within this time when no file changed. It covers what we can't see
/// change, such as a file that only a build script reads.
const FRESH: Duration = Duration::from_secs(3);

/// `[workspace.metadata.semadex]` in Cargo.toml, or `[package.metadata.semadex]` without a workspace.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Settings {
    pub all_features: bool,
    pub features: Vec<String>,
    pub no_default_features: bool,
    pub target: Option<String>,
}

/// Code whose use depends on what is compiled along with it.
const UNUSED: [&str; 4] = ["unused_imports", "dead_code", "unused_variables", "unused_macros"];

impl Settings {
    fn read(v: &Value) -> Settings {
        Settings {
            all_features: v["features"] == json!("all"),
            features: v["features"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect(),
            no_default_features: v["no-default-features"] == json!(true),
            target: v["target"].as_str().map(str::to_owned),
        }
    }

    pub fn is_default(&self) -> bool {
        *self == Settings::default()
    }

    /// As it is told to people.
    pub fn shown(&self) -> String {
        if self.is_default() { "the default build".into() } else { format!("the build with `{}`", self.flags().join(" ")) }
    }

    /// What keeps `rustc` in the folder `at` from compiling for this platform.
    pub fn missing(&self, at: &Path, rustc: Command) -> Option<String> {
        let target = self.target.as_ref()?;
        let mut rustc = rustc;
        let o = rustc.args(["--print", "target-libdir", "--target", target]).current_dir(at).stderr(Stdio::null()).output().ok()?;
        let there = String::from_utf8_lossy(&o.stdout).trim().to_owned();
        // Cargo knows more about a platform that is described by a file.
        (o.status.success() && !Path::new(&there).is_dir()).then(|| format!("the standard library for {target} is not installed"))
    }

    /// The flags that cargo and ridx share.
    pub fn flags(&self) -> Vec<String> {
        let mut f = Vec::new();
        if self.all_features {
            f.push("--all-features".into());
        }
        if !self.features.is_empty() {
            f.extend(["--features".into(), self.features.join(",")]);
        }
        if self.no_default_features {
            f.push("--no-default-features".into());
        }
        if let Some(t) = &self.target {
            f.extend(["--target".into(), t.clone()]);
        }
        f
    }
}

/// A change the compiler suggests.
#[derive(Debug, Clone)]
pub struct Fix {
    pub title: String,
    /// The compiler is sure that this is what was meant.
    pub sure: bool,
    /// File, LSP range, new text.
    pub edits: Vec<(PathBuf, Value, String)>,
}

#[derive(Debug, Clone)]
pub struct Problem {
    pub lsp: Value,
    /// The compiler's own words, without what is added to them.
    head: String,
    /// How many targets have it.
    pub times: usize,
    /// For one in a macro of the project: the calls that bring it out.
    calls: BTreeSet<(PathBuf, [u64; 4])>,
    pub fixes: Vec<Fix>,
}

impl Problem {
    pub fn new(lsp: Value, head: String, fixes: Vec<Fix>) -> Problem {
        Problem { lsp, head, times: 1, fixes, calls: BTreeSet::new() }
    }

    /// Where a `use` is missing, by the compiler's opinion, and the `use`. Of several the first.
    pub fn import(&self) -> Option<&(PathBuf, Value, String)> {
        let line = |f: &'_ Fix| f.edits.len() == 1 && f.edits[0].2.trim().starts_with("use ");
        self.fixes.iter().find(|f| line(f)).map(|f| &f.edits[0])
    }
}

/// Why a file has no problems.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    Checked,
    /// A crate it needs has errors.
    Blocked,
    /// Its target needs a nightly compiler.
    Nightly,
    /// No target includes it.
    Unlinked,
}

#[derive(Debug, Default)]
pub struct Report {
    pub problems: BTreeMap<PathBuf, Vec<Problem>>,
    /// How many targets that compiled include a file.
    compiled: HashMap<PathBuf, usize>,
    /// Root files of targets with errors.
    broken: HashSet<PathBuf>,
    blocked: HashSet<PathBuf>,
    nightly: HashSet<PathBuf>,
    /// What keeps Cargo from compiling anything, with its place.
    pub stopped: Option<(PathBuf, String)>,
    /// What it doesn't cover, in words.
    pub gaps: Vec<String>,
}

impl Report {
    pub fn coverage(&self, file: &Path) -> Coverage {
        if self.compiled.contains_key(file) || self.problems.contains_key(file) {
            return Coverage::Checked;
        }
        // The compiler lists a target's files only when it succeeds. Of the targets that did not,
        // the one whose folder is nearest decides.
        let depth = |set: &HashSet<PathBuf>| {
            set.iter()
                .filter(|r| *r == file || r.parent().is_some_and(|d| file.starts_with(d)))
                .map(|r| if r == file { usize::MAX } else { r.components().count() })
                .max()
        };
        let sets = [(&self.broken, Coverage::Checked), (&self.blocked, Coverage::Blocked), (&self.nightly, Coverage::Nightly)];
        sets.iter().filter_map(|(s, c)| Some((depth(s)?, *c))).max_by_key(|(d, _)| *d).map_or(Coverage::Unlinked, |(_, c)| c)
    }

    /// Adds what another build of the project has to say.
    fn join(&mut self, build: &Settings, other: Report) {
        for (file, l) in other.problems {
            let of_file = self.problems.entry(file).or_default();
            for mut p in l {
                let twin = of_file
                    .iter_mut()
                    .find(|o| o.lsp["range"] == p.lsp["range"] && o.lsp["code"] == p.lsp["code"] && same(&o.head, &p.head));
                if let Some(o) = twin {
                    o.times += p.times;
                    continue;
                }
                let m = p.lsp["message"].as_str().unwrap_or("").to_owned();
                p.lsp["message"] = json!(format!("{m}\nnote: in {}", build.shown()));
                of_file.push(p);
            }
        }
        for (f, n) in other.compiled {
            *self.compiled.entry(f).or_default() += n;
        }
        self.gaps.extend(other.gaps.iter().map(|g| format!("{}: {g}", build.shown())));
        self.broken.extend(other.broken);
        self.blocked.extend(other.blocked);
        self.nightly.extend(other.nightly);
    }

    /// Takes back what suggests to remove code that another target or build uses.
    fn mind_other_uses(&mut self, whose: &str) {
        for (file, problems) in &mut self.problems {
            for p in problems.iter_mut().filter(|p| UNUSED.contains(&p.lsp["code"].as_str().unwrap_or(""))) {
                let m = p.lsp["message"].as_str().unwrap_or("").to_owned();
                let note = match self.compiled.get(file) {
                    _ if m.contains(" does use it") => continue,
                    Some(n) if p.times < *n => format!("\nnote: another {whose} does use it"),
                    // With errors around, some target may use it in code the compiler did not get to.
                    None => String::new(),
                    _ => continue,
                };
                // The compiler sees one target at a time; its suggestion would break the others.
                p.fixes.clear();
                p.lsp["message"] = json!(m.split("\nhelp: ").next().unwrap_or("").to_owned() + &note);
            }
        }
    }

    /// The compiler reports what is wrong in a macro of the project where the macro stands. The mistake
    /// can be in a call of it as well, whose file must not look right then.
    fn tell_callers(&mut self) {
        const SHOWN: usize = 5;
        let mut told: Vec<(PathBuf, Problem)> = Vec::new();
        for (file, problems) in &mut self.problems {
            for p in problems.iter_mut().filter(|p| !p.calls.is_empty()) {
                let calls: Vec<_> = std::mem::take(&mut p.calls).into_iter().collect();
                let related = |(at, r): &(PathBuf, [u64; 4]), m: &str| related_at(&(at.clone(), from_corners(*r)), m);
                let mut of_macro = p.lsp["relatedInformation"].as_array().cloned().unwrap_or_default();
                let left = calls.len().saturating_sub(SHOWN);
                for (i, c) in calls.iter().take(SHOWN).enumerate() {
                    let more = if i == SHOWN - 1 && left > 0 { format!(", and {left} more do") } else { String::new() };
                    of_macro.push(related(c, &format!("this call of the macro brings it out{more}")));
                }
                if p.lsp["severity"] == json!(1) {
                    let here = related_at(&(file.clone(), p.lsp["range"].clone()), "it stands in this macro");
                    for of_file in calls.chunk_by(|a, b| a.0 == b.0).filter(|c| c[0].0 != *file) {
                        let mut lsp = p.lsp.clone();
                        lsp["range"] = from_corners(of_file[0].1);
                        let others = of_file[1..].iter().map(|c| related(c, "the same from this call"));
                        lsp["relatedInformation"] = std::iter::once(here.clone()).chain(others).collect();
                        told.push((of_file[0].0.clone(), Problem::new(lsp, p.head.clone(), Vec::new())));
                    }
                }
                p.lsp["relatedInformation"] = json!(of_macro);
            }
        }
        for (file, p) in told {
            self.problems.entry(file).or_default().push(p);
        }
    }

    /// Errors that another report doesn't have. Lines move, so they are told apart by their words.
    pub fn errors_since(&self, before: &Report) -> Vec<(PathBuf, Problem)> {
        self.new_since(before, |p| p.lsp["severity"] == json!(1))
    }

    /// Those that `before` lacks, of the wanted ones.
    pub fn new_since(&self, before: &Report, wanted: impl Fn(&Problem) -> bool) -> Vec<(PathBuf, Problem)> {
        let errors = |r: &'_ Report| -> Vec<(PathBuf, Problem)> {
            let all = r.problems.iter().flat_map(|(f, l)| l.iter().map(move |p| (f, p)));
            all.filter(|(_, p)| wanted(p)).map(|(f, p)| (f.clone(), p.clone())).collect()
        };
        let mut old: Vec<String> = errors(before).into_iter().map(|(_, p)| p.head).collect();
        let mut new = errors(self);
        new.retain(|(_, p)| match old.iter().position(|o| *o == p.head) {
            Some(i) => {
                old.swap_remove(i);
                false
            }
            None => true,
        });
        new
    }

    /// The same about a project in another folder.
    pub fn moved(self, from: &Path, to: &Path) -> Report {
        let path = |p: PathBuf| p.strip_prefix(from).map_or_else(|_| p.clone(), |rest| to.join(rest));
        let (old, new) = (text::uri(from), text::uri(to));
        fn uris(v: &mut Value, old: &str, new: &str) {
            match v {
                Value::Object(o) => {
                    for (k, v) in o {
                        match v {
                            Value::String(s) if k == "uri" && s.starts_with(old) => s.replace_range(..old.len(), new),
                            v => uris(v, old, new),
                        }
                    }
                }
                Value::Array(a) => a.iter_mut().for_each(|v| uris(v, old, new)),
                _ => {}
            }
        }
        let problem = |mut p: Problem| {
            uris(&mut p.lsp, &old, &new);
            for e in p.fixes.iter_mut().flat_map(|f| &mut f.edits) {
                e.0 = path(std::mem::take(&mut e.0));
            }
            p
        };
        let set = |s: HashSet<PathBuf>| s.into_iter().map(path).collect();
        Report {
            problems: self.problems.into_iter().map(|(f, l)| (path(f), l.into_iter().map(problem).collect())).collect(),
            compiled: self.compiled.into_iter().map(|(f, n)| (path(f), n)).collect(),
            broken: set(self.broken),
            blocked: set(self.blocked),
            nightly: set(self.nightly),
            stopped: self.stopped.map(|(f, why)| (path(f), why)),
            gaps: self.gaps,
        }
    }

    /// Cargo compiled nothing. An answer all the same if it says where the reason is.
    fn stopped_by(mut self, stderr: &str, root: &Path, meta: &Value) -> Result<Report, Value> {
        let said = manifest::said(stderr, root, meta);
        let first = said.iter().flat_map(|(f, l)| l.iter().map(move |p| (f, p))).find(|(_, p)| p.lsp["severity"] == json!(1));
        let Some((f, p)) = first else {
            // No file is to blame, such as for a wrong flag in Cargo's configuration. Other workspaces go on.
            let manifest = root.join("Cargo.toml");
            let why = complaint(stderr);
            let why = why.strip_prefix("error: ").unwrap_or(&why).to_owned();
            let head = why.lines().next().unwrap_or("Cargo failed").to_owned();
            let p = manifest::problem(manifest::top(), true, why, Vec::new());
            self.stopped = Some((manifest.clone(), format!("1:1: {head}")));
            self.problems.entry(manifest).or_default().push(p);
            return Ok(self);
        };
        let at = &p.lsp["range"]["start"];
        let place = |k: &str| at[k].as_u64().unwrap_or(0) + 1;
        let why = p.head.lines().next().unwrap_or("");
        self.stopped = Some((f.clone(), format!("{}:{}: {why}", place("line"), place("character"))));
        self.add(said);
        Ok(self)
    }

    fn add(&mut self, said: BTreeMap<PathBuf, Vec<Problem>>) {
        for (f, l) in said {
            self.problems.entry(f).or_default().extend(l);
        }
    }

    pub fn times_compiled(&self, file: &Path) -> usize {
        self.compiled.get(file).copied().unwrap_or(usize::MAX)
    }

    /// Whether a target's root file is one that could not be checked.
    pub fn is_blocked_root(&self, file: &Path) -> bool {
        self.blocked.contains(file)
    }
}

/// Whether the project is built with a nightly compiler. The index's own compiler is a stable one,
/// which has to be told to accept unstable features then.
pub fn is_nightly(root: &Path) -> bool {
    let o = command("rustc").arg("--version").current_dir(root).stderr(Stdio::null()).output();
    o.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("nightly"))
}

/// Whether a workspace is the package of `cargo fuzz`.
fn is_fuzz(root: &Path) -> bool {
    let toml = std::fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    let mark = |l: &str| l.split_once('=').is_some_and(|(k, v)| k.trim() == "cargo-fuzz" && v.trim().starts_with("true"));
    toml.lines().any(mark)
}

pub fn command(program: &str) -> Command {
    let mut c = Command::new(program);
    // Set by a cargo or rustup that started us, and wrong for the project.
    for v in ["CARGO", "RUSTUP_TOOLCHAIN", "RUSTC", "CARGO_MANIFEST_DIR"] {
        c.env_remove(v);
    }
    c.stdin(Stdio::null()).env("CARGO_TERM_COLOR", "never");
    c
}

/// Memory that programs can still get, in MB.
pub fn available_memory() -> u64 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: MEMORYSTATUSEX is zero-initialized with dwLength set to its struct size.
        let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: status is a valid writable MEMORYSTATUSEX with dwLength initialized.
        if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 {
            return status.ullAvailPhys >> 20;
        }
        u64::MAX
    }
    #[cfg(not(windows))]
    {
        if cfg!(target_os = "macos") {
            let o = Command::new("vm_stat").stdin(Stdio::null()).stderr(Stdio::null()).output();
            return o.ok().and_then(|o| free_pages(&String::from_utf8_lossy(&o.stdout))).unwrap_or(u64::MAX);
        }
        let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
        let machine = field(&read(Path::new("/proc/meminfo")), "MemAvailable:").map_or(u64::MAX, |kb| kb >> 10);
        machine.min(left_in_groups(&read(Path::new("/proc/self/cgroup")), read).unwrap_or(u64::MAX))
    }
}

/// A number after a label at the start of a line.
#[cfg(any(not(windows), test))]
fn field(text: &str, label: &str) -> Option<u64> {
    text.lines().find_map(|l| l.strip_prefix(label)?.split_whitespace().next()?.parse().ok())
}

/// What the limits of a container, or of a service, leave for programs, in MB. Each of the groups around this process
/// can have one. Files that the system keeps in memory count as used there, but it takes them back.
#[cfg(any(not(windows), test))]
fn left_in_groups(own: &str, read: impl Fn(&Path) -> String) -> Option<u64> {
    let mut left = None;
    for l in own.lines() {
        let mut parts = l.splitn(3, ':').skip(1);
        let (Some(kind), Some(path)) = (parts.next(), parts.next()) else { continue };
        let (top, limit, used, cache) = match kind {
            "" => ("/sys/fs/cgroup", "memory.max", "memory.current", "inactive_file "),
            k if k.split(',').any(|k| k == "memory") => {
                ("/sys/fs/cgroup/memory", "memory.limit_in_bytes", "memory.usage_in_bytes", "total_inactive_file ")
            }
            _ => continue,
        };
        // In a container the path can be that of the machine, and what is at the top belongs to the container.
        let at = Path::new(top).join(path.trim_start_matches('/'));
        for d in at.ancestors().take_while(|d| d.starts_with(top)) {
            let number = |name: &str| read(&d.join(name)).trim().parse::<u64>().ok();
            if let (Some(all), Some(used)) = (number(limit), number(used)) {
                let used = used.saturating_sub(field(&read(&d.join("memory.stat")), cache).unwrap_or(0));
                let here = all.saturating_sub(used) >> 20;
                left = Some(left.map_or(here, |l: u64| l.min(here)));
            }
        }
    }
    left
}

/// What `vm_stat` of macOS counts as unused or easy to take back, in MB.
#[cfg(any(not(windows), test))]
fn free_pages(text: &str) -> Option<u64> {
    let size: u64 = text.split_once("page size of ")?.1.split(' ').next()?.parse().ok()?;
    let pages = |label: &str| text.lines().find_map(|l| l.strip_prefix(label)?.trim().trim_end_matches('.').parse::<u64>().ok());
    let all = pages("Pages free:")? + pages("Pages inactive:")? + pages("Pages speculative:").unwrap_or(0);
    Some((all * size) >> 20)
}

#[test]
fn free_memory_of_macos_is_read() {
    let text = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\nPages free:                               64000.\n\
                Pages active:                            300000.\nPages inactive:                           64000.\nPages speculative:                            0.\n";
    assert_eq!(free_pages(text), Some(2000));
}

/// The folder of the Cargo workspace a file belongs to.
pub fn workspace_of(file: &Path) -> Option<PathBuf> {
    let manifest = file.ancestors().skip(1).map(|d| d.join("Cargo.toml")).find(|m| m.is_file())?;
    let o = command("cargo")
        .args(["locate-project", "--workspace", "--message-format=plain", "--manifest-path"])
        .arg(&manifest)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let found = String::from_utf8(o.stdout).ok()?;
    let found = Path::new(found.trim());
    // A manifest cargo can't read still is the project; the check says what is wrong with it.
    Some(if found.is_absolute() { found } else { &manifest }.parent()?.to_owned())
}

/// What Cargo knows about a workspace and all it needs, as far as it is on disk.
pub fn everything(root: &Path) -> Value {
    let ask = |more: &[&str]| -> Option<Value> {
        let o = command("cargo")
            .args(["metadata", "--all-features", "--offline", "--format-version=1"])
            .args(more)
            .arg("--manifest-path")
            .arg(root.join("Cargo.toml"))
            .stderr(Stdio::null())
            .output();
        o.ok().filter(|o| o.status.success()).and_then(|o| serde_json::from_slice(&o.stdout).ok())
    };
    // What only other platforms need was perhaps never loaded.
    let host = || {
        let o = command("rustc").arg("-vV").current_dir(root).output().ok()?;
        String::from_utf8_lossy(&o.stdout).lines().find_map(|l| l.strip_prefix("host: ")).map(str::to_owned)
    };
    ask(&[]).or_else(|| ask(&["--filter-platform", &host()?])).unwrap_or_default()
}

pub fn packages(root: &Path) -> Vec<Value> {
    let o = command("cargo")
        .args(["metadata", "--no-deps", "--offline", "--format-version=1", "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .stderr(Stdio::null())
        .output();
    let known: Value = o.ok().and_then(|o| serde_json::from_slice(&o.stdout).ok()).unwrap_or_default();
    known["packages"].as_array().cloned().unwrap_or_default()
}

/// A line of a `Cargo.toml` that asks for a crate.
pub struct Dependency {
    pub manifest: PathBuf,
    pub line: usize,
    pub name: String,
    /// It asks for features, which is a reason to have it without naming it.
    pub features: bool,
    /// Tests, benchmarks or examples do name it.
    pub only_tests: bool,
}

/// Dependencies that no Rust file and no text of their package names, not even in a comment, and no macro that
/// it may call. Those that only tests name are there too, if they are not among those of tests.
pub fn unnamed_dependencies(root: &Path) -> Vec<Dependency> {
    // With the crates themselves, whose names may differ from those of their packages.
    let known = everything(root);
    let all = known["packages"].as_array().map_or(&[][..], Vec::as_slice);
    let members = known["workspace_members"].as_array().map_or(&[][..], Vec::as_slice);
    let nodes = known["resolve"]["nodes"].as_array().map_or(&[][..], Vec::as_slice);
    let mut written: HashMap<&str, String> = HashMap::new();
    let mut out = Vec::new();
    for p in all.iter().filter(|p| members.contains(&p["id"])) {
        let Some(manifest) = p["manifest_path"].as_str().map(PathBuf::from) else { continue };
        let Ok(toml) = std::fs::read_to_string(&manifest) else { continue };
        let folder = manifest.parent().unwrap_or(root);
        let (mut words, mut in_tests): (HashSet<String>, HashSet<String>) = Default::default();
        let tests = ["tests", "benches", "examples"].map(|d| folder.join(d));
        for f in crate::text::files_below(folder).filter(|f| f.extension().is_some_and(|e| e == "rs" || e == "md")) {
            let nearest = f.ancestors().skip(1).find(|d| d.join("Cargo.toml").is_file());
            if nearest == Some(folder)
                && let Ok(t) = std::fs::read_to_string(&f)
            {
                let of = if tests.iter().any(|d| f.starts_with(d)) { &mut in_tests } else { &mut words };
                of.extend(t.split(|c: char| !crate::text::is_name_char(c)).filter(|w| !w.is_empty()).map(str::to_owned));
            }
        }
        let resolved = nodes.iter().find(|n| n["id"] == p["id"]).and_then(|n| n["deps"].as_array()).map_or(&[][..], Vec::as_slice);
        let switched: Vec<&str> = p["features"]
            .as_object()
            .into_iter()
            .flatten()
            .flat_map(|(_, v)| v.as_array().into_iter().flatten())
            .filter_map(Value::as_str)
            .collect();
        let mut macros: Option<Vec<&str>> = None;
        for d in p["dependencies"].as_array().into_iter().flatten() {
            let Some(package) = d["name"].as_str() else { continue };
            let name = d["rename"].as_str().unwrap_or(package);
            // Its own feature switches it, or passes one on to it.
            let by_feature = |f: &&str| {
                let f = f.trim_start_matches("dep:");
                f.split(['/', '?']).next() == Some(name)
            };
            if switched.iter().any(by_feature) || d["optional"] == true {
                continue;
            }
            let found = resolved.iter().filter_map(|r| {
                let of = all.iter().find(|p| p["id"] == r["pkg"])?;
                (of["name"] == package).then_some((r["name"].as_str()?, of))
            });
            let found: Vec<(&str, &Value)> = found.collect();
            // One that is not here can't be judged; one for a C library is linked without a word.
            if found.is_empty()
                || found.iter().any(|(n, of)| words.contains(*n) || of["links"].is_string())
                || words.contains(&name.replace('-', "_"))
            {
                continue;
            }
            let ignored = |tool: &str| p["metadata"][tool]["ignored"].as_array().is_some_and(|l| l.iter().any(|i| i == name));
            if ignored("cargo-machete") || ignored("cargo-udeps") || ignored("cargo-shear") {
                continue;
            }
            let asks = |l: &str| {
                let l = l.trim();
                let key = l.trim_start_matches(['"', '\'']).strip_prefix(name).map(|r| r.trim_start_matches(['"', '\'']).trim_start());
                key.is_some_and(|r| r.starts_with(['=', '.'])) || l.ends_with(&format!("dependencies.{name}]"))
            };
            if macros.is_none() {
                macros = Some(macros_below(p["id"].as_str().unwrap_or(""), all, nodes, &mut written));
            }
            let is_asked = |m: &&str| {
                // A path without `::` in front is the macro's own code when its package has that crate too.
                let own = all.iter().find(|p| p["id"] == **m).and_then(|p| p["dependencies"].as_array());
                let has = own.into_iter().flatten().any(|d| d["kind"].is_null() && d["name"] == package);
                found.iter().map(|(n, _)| *n).chain([name]).any(|n| is_written(&written[*m], n, !has))
            };
            if macros.iter().flatten().any(is_asked) {
                continue;
            }
            let Some(line) = toml.lines().position(asks) else { continue };
            if out.iter().any(|o: &Dependency| o.manifest == manifest && o.line == line + 1) {
                continue;
            }
            let only_tests = found.iter().any(|(n, _)| in_tests.contains(*n)) || in_tests.contains(&name.replace('-', "_"));
            if only_tests && !(d["kind"].is_null() && d["target"].is_null()) {
                continue;
            }
            let features = d["features"].as_array().is_some_and(|f| !f.is_empty());
            out.push(Dependency { manifest: manifest.clone(), line: line + 1, name: name.to_owned(), features, only_tests });
        }
    }
    out
}

/// The packages with procedural macros that a package can reach; `written` gets their code.
fn macros_below<'a>(of: &'a str, all: &'a [Value], nodes: &'a [Value], written: &mut HashMap<&'a str, String>) -> Vec<&'a str> {
    let (mut todo, mut seen, mut out) = (vec![of], HashSet::new(), Vec::new());
    while let Some(id) = todo.pop() {
        if !seen.insert(id) {
            continue;
        }
        let deps = nodes.iter().find(|n| n["id"] == id).and_then(|n| n["dependencies"].as_array());
        todo.extend(deps.into_iter().flatten().filter_map(Value::as_str));
        let Some(p) = all.iter().find(|p| p["id"] == id) else { continue };
        let is_macro = |t: &Value| t["kind"].as_array().is_some_and(|k| k.iter().any(|k| k == "proc-macro"));
        if id == of || !p["targets"].as_array().into_iter().flatten().any(is_macro) {
            continue;
        }
        out.push(id);
        written.entry(id).or_insert_with(|| {
            let folder = p["manifest_path"].as_str().and_then(|m| Path::new(m).parent()).unwrap_or(Path::new("/nowhere")).join("src");
            let rust = crate::text::files_below(&folder).filter(|f| f.extension().is_some_and(|e| e == "rs"));
            rust.filter_map(|f| std::fs::read_to_string(f).ok()).collect()
        });
    }
    out
}

/// Whether the code of a macro writes the name of a crate: `::serde::`, `extern crate serde`, `"serde"`,
/// and with `bare` also `serde::`.
fn is_written(code: &str, name: &str, bare: bool) -> bool {
    let under = name.replace('-', "_");
    [name, &under].iter().any(|n| {
        code.match_indices(*n).any(|(i, _)| {
            let (before, after) = (&code[..i], &code[i + n.len()..]);
            let is_path = |b: &str| b.strip_suffix("::").is_some_and(|b| !b.ends_with(|c: char| crate::text::is_name_char(c) || c == '>'));
            !after.starts_with(crate::text::is_name_char)
                && (is_path(before)
                    || bare && after.starts_with("::") && !before.ends_with(|c: char| crate::text::is_name_char(c) || c == ':')
                    || before.ends_with("extern crate ")
                    || before.ends_with('"') && after.starts_with('"'))
        })
    })
}

/// Folders of the packages in the workspace at `root`.
pub fn members(root: &Path) -> HashSet<PathBuf> {
    packages(root).iter().filter_map(|p| Path::new(p["manifest_path"].as_str()?).parent().map(Path::to_owned)).collect()
}

/// A crate that Cargo builds.
#[derive(Clone)]
pub struct Target {
    /// Folder of its package.
    pub package: PathBuf,
    /// Its first file.
    pub root: PathBuf,
    /// As paths write it.
    pub name: String,
    /// As `cargo` is told.
    pub written: String,
    /// `lib`, `bin`, `test`, `bench`, `example` or `custom-build`.
    pub kind: String,
    pub package_name: String,
    /// Whether others can get the package.
    pub published: bool,
}

pub fn targets(root: &Path) -> Vec<Target> {
    let mut out = Vec::new();
    for p in packages(root) {
        let Some(package) = p["manifest_path"].as_str().and_then(|m| Path::new(m).parent()) else { continue };
        for t in p["targets"].as_array().into_iter().flatten() {
            let (Some(root), Some(name)) = (t["src_path"].as_str(), t["name"].as_str()) else { continue };
            let kind = match t["kind"][0].as_str().unwrap_or("") {
                "bin" | "test" | "bench" | "example" | "custom-build" => t["kind"][0].as_str().unwrap_or(""),
                _ => "lib",
            };
            out.push(Target {
                package: package.to_owned(),
                root: root.into(),
                name: name.replace('-', "_"),
                written: name.to_owned(),
                kind: kind.to_owned(),
                package_name: p["name"].as_str().unwrap_or("").to_owned(),
                // `publish = false` is an empty list of registries.
                published: p["publish"].as_array().is_none_or(|l| !l.is_empty()),
            });
        }
    }
    out
}

/// The packages of a workspace, by name, that each of them can use: directly, or through what others hand on.
/// First those of its program and library, then with those of its tests.
pub fn within_reach(root: &Path) -> HashMap<String, [HashSet<String>; 2]> {
    let all = packages(root);
    let next = |name: &str, tests: bool| -> Vec<String> {
        let of = all.iter().filter(|p| p["name"] == name).flat_map(|p| p["dependencies"].as_array().into_iter().flatten());
        of.filter(|d| tests || d["kind"] != "dev").filter_map(|d| Some(d["name"].as_str()?.to_owned())).collect()
    };
    let reach = |name: &str, tests: bool| {
        let (mut seen, mut open) = (HashSet::new(), next(name, tests));
        while let Some(n) = open.pop() {
            if seen.insert(n.clone()) {
                // The tests of others are not part of them.
                open.extend(next(&n, false));
            }
        }
        seen
    };
    all.iter().filter_map(|p| p["name"].as_str()).map(|n| (n.to_owned(), [reach(n, false), reach(n, true)])).collect()
}

pub struct Workspace {
    pub root: PathBuf,
    last: Mutex<Option<(u64, Instant, Arc<Report>)>>,
    /// Our own findings in the manifests.
    manifests: Mutex<Option<(u64, Arc<Manifests>)>>,
}

type Manifests = BTreeMap<PathBuf, Vec<Problem>>;

impl Workspace {
    pub fn new(root: PathBuf) -> Workspace {
        Workspace { root, last: Default::default(), manifests: Default::default() }
    }

    /// Problems as of `generation`, a number that goes up when files change.
    pub fn check(&self, generation: u64) -> Result<Arc<Report>, Value> {
        // Held throughout: whoever comes second gets the answer of the first.
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((g, at, r)) = &*last
            && *g == generation
            && at.elapsed() < FRESH
        {
            return Ok(r.clone());
        }
        let r = Arc::new(self.run()?);
        *last = Some((generation, Instant::now(), r.clone()));
        Ok(r)
    }

    /// Errors that the last change brought. `None` if the state right before it was not checked.
    pub fn new_errors(&self, generation: u64) -> Result<Option<BTreeMap<PathBuf, Vec<Value>>>, Value> {
        let before = match &*self.last.lock().unwrap_or_else(|e| e.into_inner()) {
            Some((g, _, r)) if *g == generation || *g + 1 == generation => r.clone(),
            _ => return Ok(None),
        };
        let now = self.check(generation)?;
        let mut new: BTreeMap<PathBuf, Vec<Value>> = BTreeMap::new();
        for (f, p) in now.errors_since(&before) {
            new.entry(f).or_default().push(p.lsp);
        }
        Ok(Some(new))
    }

    /// Mistakes in the manifests that Cargo doesn't mention.
    pub fn manifests(&self, generation: u64) -> Arc<Manifests> {
        let mut last = self.manifests.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, m)) = last.as_ref().filter(|(g, _)| *g == generation) {
            return m.clone();
        }
        let m = Arc::new(manifest::own(&self.root));
        *last = Some((generation, m.clone()));
        m
    }

    /// The last report if nothing changed since, without running anything.
    pub fn known(&self, generation: u64) -> Option<Arc<Report>> {
        self.last.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(g, ..)| *g == generation).map(|(.., r)| r.clone())
    }

    /// What Cargo says about the packages, or why it can't.
    pub fn metadata(&self) -> Result<Value, String> {
        let o = command("cargo")
            .args(["metadata", "--no-deps", "--format-version=1"])
            .current_dir(&self.root)
            .output()
            .map_err(|e| format!("could not run cargo: {e}"))?;
        if !o.status.success() {
            return Err(String::from_utf8_lossy(&o.stderr).into_owned());
        }
        serde_json::from_slice(&o.stdout).map_err(|e| e.to_string())
    }

    pub fn settings(&self) -> Settings {
        self.metadata().map(|m| settings_in(&m, &self.root)).unwrap_or_default()
    }

    /// Further platforms and sets of features that the project is built for.
    pub fn builds(&self) -> Vec<Settings> {
        self.metadata().map(|m| builds_in(&m, &self.root)).unwrap_or_default()
    }

    fn run(&self) -> Result<Report, Value> {
        let meta = match self.metadata() {
            Ok(m) => m,
            Err(e) => return Report::default().stopped_by(&e, &self.root, &Value::Null),
        };
        self.every_build(&meta, |settings| self.run_one(&meta, settings))
    }

    /// What all builds have to say. The first one has to work.
    pub fn every_build(&self, meta: &Value, run: impl Fn(&Settings) -> Result<Report, Value>) -> Result<Report, Value> {
        let mut all = run(&settings_in(meta, &self.root))?;
        let others = builds_in(meta, &self.root);
        if all.stopped.is_some() || others.is_empty() {
            return Ok(all);
        }
        for b in &others {
            let gap = |why: &str| format!("{} was not checked: {why}", b.shown());
            if let Some(why) = b.missing(&self.root, command("rustc")) {
                let target = b.target.as_deref().unwrap_or("");
                all.gaps.push(gap(&format!("{why}; `rustup target add {target}` in the project's folder adds it")));
                continue;
            }
            match run(b) {
                Ok(r) => match &r.stopped {
                    Some((_, why)) => all.gaps.push(gap(why)),
                    None => all.join(b, r),
                },
                Err(e) => all.gaps.push(gap(e["message"].as_str().unwrap_or("cargo failed"))),
            }
        }
        all.mind_other_uses("build of the project");
        Ok(all)
    }

    fn run_one(&self, meta: &Value, settings: &Settings) -> Result<Report, Value> {
        let (r, crashed) = self.run_once(meta, settings, false)?;
        if crashed { Ok(self.run_once(meta, settings, true)?.0) } else { Ok(r) }
    }

    /// The second value says that the compiler crashed. `fresh` leaves out what it kept from the last time, which is
    /// what it mostly stumbles over.
    fn run_once(&self, meta: &Value, settings: &Settings, fresh: bool) -> Result<(Report, bool), Value> {
        let mut c = self.check_command(settings, &self.root);
        if fresh {
            c.env("CARGO_INCREMENTAL", "0");
        }
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = c.spawn().map_err(|e| failure(format!("could not run cargo: {e}")))?;
        let mut err = child.stderr.take().expect("piped");
        let stderr = std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = err.read_to_end(&mut b);
            String::from_utf8_lossy(&b).into_owned()
        });
        let lines = BufReader::new(child.stdout.take().expect("piped")).split(b'\n').map_while(Result::ok);
        let mut r = Collector { root: &self.root, report: Report::default(), done: HashSet::new(), no_tests: false };
        let mut crashed = false;
        lines.for_each(|l| {
            crashed |= is_crash(&String::from_utf8_lossy(&l));
            r.line(&l);
        });
        let status = child.wait().map_err(failure)?;
        let stderr = stderr.join().unwrap_or_default();
        Ok((r.finish(meta, status.success(), &stderr)?, crashed))
    }

    /// `cargo check` of everything, in the workspace's folder or a copy of it.
    pub fn check_command(&self, settings: &Settings, at: &Path) -> Command {
        let mut c = command("cargo");
        c.args(["check", "--workspace", "--all-targets", "--keep-going", "--message-format=json"]).args(settings.flags()).current_dir(at);
        // `cargo fuzz` builds its package with this, and what the targets call may be there only then.
        if is_fuzz(at) {
            c.args(["--config", "build.rustflags=[\"--cfg\", \"fuzzing\"]"]);
        }
        if available_memory() < 2500 {
            c.arg("--jobs=1");
        }
        c
    }

    /// Takes over what is known already about files as they are now.
    pub fn learn(&self, generation: u64, r: Report) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some((generation, Instant::now(), Arc::new(r)));
    }
}

/// Whether Cargo tells here that the compiler crashed.
pub fn is_crash(line: &str) -> bool {
    line.contains("\"message\":\"the compiler unexpectedly panicked")
}

/// What a finished `cargo check` in the folder `root` printed.
pub fn read_report<'a>(
    root: &Path,
    meta: &Value,
    out: impl Iterator<Item = &'a str>,
    success: bool,
    stderr: &str,
) -> Result<Report, Value> {
    let mut r = Collector { root, report: Report::default(), done: HashSet::new(), no_tests: false };
    out.for_each(|l| r.line(l.as_bytes()));
    r.finish(meta, success, stderr)
}

/// What `Cargo.toml` tells semadex.
fn told<'a>(meta: &'a Value, root: &Path) -> &'a Value {
    let own = &meta["metadata"]["semadex"];
    if own.is_object() {
        return own;
    }
    let manifest = root.join("Cargo.toml");
    let package =
        meta["packages"].as_array().into_iter().flatten().find(|p| p["manifest_path"].as_str().is_some_and(|m| Path::new(m) == manifest));
    package.map_or(&Value::Null, |p| &p["metadata"]["semadex"])
}

fn settings_in(meta: &Value, root: &Path) -> Settings {
    Settings::read(told(meta, root))
}

fn builds_in(meta: &Value, root: &Path) -> Vec<Settings> {
    let main = settings_in(meta, root);
    let mut out: Vec<Settings> = Vec::new();
    for b in told(meta, root)["builds"].as_array().into_iter().flatten().map(Settings::read) {
        if b != main && !out.contains(&b) {
            out.push(b);
        }
    }
    out
}

/// What cargo printed about its own failure, without the progress before it.
fn complaint(stderr: &str) -> String {
    let at = if stderr.starts_with("error") { Some(0) } else { stderr.find("\nerror").map(|i| i + 1) };
    let t = stderr[at.unwrap_or(0)..].trim();
    let mut end = t.len().min(2000);
    while !t.is_char_boundary(end) {
        end -= 1;
    }
    if t.is_empty() { "cargo failed without saying why".into() } else { t[..end].to_owned() }
}

struct Collector<'a> {
    root: &'a Path,
    report: Report,
    /// Root files of targets that compiled.
    done: HashSet<PathBuf>,
    /// The tests of a crate without `std` were left out, for which Cargo fails too.
    no_tests: bool,
}

impl Collector<'_> {
    fn line(&mut self, l: &[u8]) {
        if let Ok(m) = serde_json::from_slice::<Value>(l) {
            self.take(&m);
        }
    }

    fn take(&mut self, m: &Value) {
        let src = PathBuf::from(m["target"]["src_path"].as_str().unwrap_or(""));
        match m["reason"].as_str() {
            Some("compiler-artifact") if src.starts_with(self.root) => {
                self.done.insert(src);
                for f in m["filenames"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    self.read_dep_info(Path::new(f));
                }
            }
            Some("compiler-message") => {
                let d = &m["message"];
                let bench = m["target"]["kind"].as_array().is_some_and(|k| k.contains(&json!("bench")));
                if bench && d["code"]["code"] == json!("E0554") {
                    self.report.nightly.insert(src);
                    return;
                }
                self.message(d, &src);
            }
            _ => {}
        }
    }

    /// `foo-1234.d` next to `libfoo-1234.rmeta` lists the source files.
    fn read_dep_info(&mut self, artifact: &Path) {
        let Some(stem) = artifact.file_stem().and_then(|s| s.to_str()) else {
            return;
        };
        let names = [stem.strip_prefix("lib").unwrap_or(stem), stem];
        let Some(t) = names.iter().find_map(|n| std::fs::read_to_string(artifact.with_file_name(format!("{n}.d"))).ok()) else {
            return;
        };
        // Every file has a line of its own too: `path:`.
        for l in t.lines().filter_map(|l| l.strip_suffix(':')) {
            *self.report.compiled.entry(normal(&self.root.join(l.replace("\\ ", " ")))).or_default() += 1;
        }
    }

    fn message(&mut self, d: &Value, src: &Path) {
        let level = d["level"].as_str().unwrap_or("");
        let severity = match level {
            "warning" => 2,
            l if l.starts_with("error") => 1,
            _ => return,
        };
        let head = d["message"].as_str().unwrap_or("");
        let spans: Vec<&Value> = d["spans"].as_array().into_iter().flatten().collect();
        if spans.is_empty() && (head.starts_with("aborting due to") || head.contains(" emitted") || head.contains("warnings generated")) {
            return;
        }
        // `--all-targets` also builds the tests of a crate without `std`, for which there can be none. Its other build
        // tells all that is wrong with it.
        let no_tests = head.contains("can't find crate for `test`")
            || d["code"]["code"] == json!("E0152")
                && d["children"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|c| c["message"].as_str().is_some_and(|m| m.contains("which `test` depends on")));
        if no_tests {
            self.no_tests = true;
            return;
        }
        if severity == 1 {
            self.report.broken.insert(src.to_owned());
        }
        let primary = spans.iter().find(|s| s["is_primary"] == json!(true));
        let (path, range) = match primary.and_then(|s| self.place(s)) {
            Some(p) => p,
            // About the crate as a whole.
            None => (src.to_owned(), json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}})),
        };
        // No file of the project shows it, but nothing that needs the crate is checked.
        if severity == 1 && !path.starts_with(self.root) {
            let from = format!("{} does not compile", krate(&path));
            if !self.report.gaps.iter().any(|g| g.starts_with(&from)) {
                let line = range["start"]["line"].as_u64().unwrap_or(0) + 1;
                self.report.gaps.push(format!("{from}, and what needs it is not checked: {}:{line}: {head}", path.display()));
            }
        }
        let mut message = head.to_owned();
        if let Some(l) = primary.and_then(|s| s["label"].as_str())
            && !l.is_empty()
            && !head.contains(l)
        {
            message.push_str(&format!(": {l}"));
        }
        let mut related = Vec::new();
        let mut fixes = Vec::new();
        // The problem stands in a macro of the project, and which of its calls brings it out tells only this.
        let call = primary.and_then(|s| self.call(s)).filter(|c| *c != (path.clone(), corners(&range)));
        for s in spans.iter().filter(|s| s["is_primary"] != json!(true)) {
            if let (Some(l), Some(p)) = (s["label"].as_str().filter(|l| !l.is_empty()), self.place(s)) {
                related.push(related_at(&p, l));
            }
        }
        for c in d["children"].as_array().into_iter().flatten() {
            let t = c["message"].as_str().unwrap_or("");
            if t.contains("on by default") || t.contains("on the command line") || t.starts_with("this error originates in") {
                continue;
            }
            let inner: Vec<&Value> = c["spans"].as_array().into_iter().flatten().collect();
            let found = self.fixes(t, &inner);
            if !found.is_empty() || inner.iter().any(|s| s["suggested_replacement"].is_string()) {
                let all: Vec<&str> =
                    inner.iter().filter_map(|s| s["suggested_replacement"].as_str()).map(str::trim).filter(|s| !s.is_empty()).collect();
                let shown = if all.is_empty() || all.len() > 3 { String::new() } else { format!(": `{}`", all.join("`, `")) };
                message.push_str(&format!("\nhelp: {t}{shown}"));
                fixes.extend(found);
            } else if let Some(p) = inner.iter().find(|s| s["is_primary"] == json!(true)).and_then(|s| self.place(s)) {
                related.push(related_at(&p, t));
            } else {
                message.push_str(&format!("\n{}: {t}", c["level"].as_str().unwrap_or("note")));
            }
        }
        let code = d["code"]["code"].as_str();
        let mut lsp = json!({
            "range": range, "severity": severity, "source": if code.is_some_and(|c| c.starts_with("clippy::")) { "clippy" } else { "rustc" },
            "message": message,
        });
        if let Some(c) = code {
            lsp["code"] = json!(c);
        }
        if !related.is_empty() {
            lsp["relatedInformation"] = json!(related);
        }
        // A library and its unit tests are compiled one after the other, with mostly the same problems.
        let of_file = self.report.problems.entry(path).or_default();
        match of_file.iter_mut().find(|p| p.lsp["range"] == lsp["range"] && p.lsp["code"] == lsp["code"] && same(&p.head, head)) {
            Some(p) => {
                p.times += 1;
                p.calls.extend(call);
                // Cargo runs them at the same time, so the first one is a matter of luck.
                if (head.len(), head) < (p.head.len(), &p.head) {
                    (p.lsp, p.head) = (lsp, head.to_owned());
                }
            }
            None => {
                let calls = call.into_iter().collect();
                of_file.push(Problem { calls, ..Problem::new(lsp, head.to_owned(), fixes) });
            }
        }
    }

    /// Where the project calls the macro that made the code of a span.
    fn call(&self, s: &Value) -> Option<(PathBuf, [u64; 4])> {
        let mut last = None;
        let mut s = &s["expansion"]["span"];
        while !s.is_null() {
            let p = normal(&self.root.join(s["file_name"].as_str()?));
            if p.starts_with(self.root) && p.is_file() {
                last = Some((p, corners(&range(s))));
            }
            s = &s["expansion"]["span"];
        }
        last
    }

    /// File and LSP range of a span. For code a macro of another crate made, the call of the macro.
    fn place(&self, s: &Value) -> Option<(PathBuf, Value)> {
        let mut s = s;
        loop {
            let p = normal(&self.root.join(s["file_name"].as_str()?));
            if p.starts_with(self.root) || s["expansion"]["span"].is_null() {
                return p.is_file().then(|| (p, range(s)));
            }
            s = &s["expansion"]["span"];
        }
    }

    fn fixes(&self, title: &str, spans: &[&Value]) -> Vec<Fix> {
        let usable = |s: &&&Value| s["suggested_replacement"].is_string() && s["suggestion_applicability"] != json!("HasPlaceholders");
        let spans: Vec<&&Value> = spans.iter().filter(usable).collect();
        let mut starts = HashSet::new();
        // The compiler lists alternatives and parts of one change in the same way. Alternatives
        // are for the same place.
        let alternatives = !spans.iter().all(|s| starts.insert((s["file_name"].to_string(), s["byte_start"].as_u64())));
        let make = |group: &[&&Value]| {
            let mut edits = Vec::new();
            for s in group {
                let p = normal(&self.root.join(s["file_name"].as_str()?));
                if !p.starts_with(self.root) || !p.is_file() {
                    return None;
                }
                edits.push((p, range(s), s["suggested_replacement"].as_str()?.to_owned()));
            }
            let new = edits.iter().map(|e| e.2.trim()).filter(|t| !t.is_empty()).collect::<Vec<_>>();
            let title = if new.is_empty() || new.len() > 2 { title.to_owned() } else { format!("{title}: `{}`", new.join("`, `")) };
            let sure = group.iter().all(|s| s["suggestion_applicability"] == json!("MachineApplicable"));
            (!edits.is_empty()).then_some(Fix { title, sure, edits })
        };
        if alternatives { spans.iter().filter_map(|s| make(&[*s])).collect() } else { make(&spans).into_iter().collect() }
    }

    fn finish(mut self, meta: &Value, success: bool, stderr: &str) -> Result<Report, Value> {
        let r = &mut self.report;
        // A benchmark that this compiler can't build has only errors that follow from that.
        for b in &r.nightly {
            r.broken.remove(b);
            r.problems.remove(b);
        }
        r.tell_callers();
        r.broken.extend(manifest::all_given_up(stderr, meta));
        // Settings such as `rustflags = ["-Z.."]`. Of a workspace inside of another one, such as for a fuzzer, that says
        // nothing about the project.
        let inside = || self.root.ancestors().skip(1).any(|d| d.join("Cargo.toml").is_file());
        if !success && stderr.contains("only accepted on the nightly compiler") && inside() {
            let all = meta["packages"].as_array().into_iter().flatten().flat_map(|p| p["targets"].as_array().into_iter().flatten());
            r.nightly.extend(all.filter_map(|t| t["src_path"].as_str()).map(PathBuf::from));
            r.gaps.push(format!("not checked is {}: its settings need a nightly compiler", self.root.display()));
            return Ok(self.report);
        }
        if !success && r.broken.is_empty() && r.nightly.is_empty() && !self.no_tests {
            return self.report.stopped_by(stderr, self.root, meta);
        }
        r.add(manifest::said(stderr, self.root, meta));
        if !success {
            let targets = meta["packages"].as_array().into_iter().flatten().flat_map(|p| p["targets"].as_array().into_iter().flatten());
            for t in targets {
                let src = PathBuf::from(t["src_path"].as_str().unwrap_or(""));
                // Cargo leaves targets with `required-features` out without a word.
                let left_out = t["required-features"].as_array().is_some_and(|f| !f.is_empty());
                if !left_out && !self.done.contains(&src) && !r.broken.contains(&src) && !r.nightly.contains(&src) {
                    r.blocked.insert(src);
                }
            }
        }
        // The reason stands in no file.
        for l in stderr.lines().filter_map(|l| l.strip_prefix("error: failed to run custom build command for ")) {
            r.gaps.push(format!("not checked is what needs {}, whose build script failed", l.replace('`', "").trim()));
        }
        r.mind_other_uses("target of this crate, such as its tests,");
        Ok(self.report)
    }
}

fn related_at((path, range): &(PathBuf, Value), message: &str) -> Value {
    json!({"location": {"uri": text::uri(path), "range": range}, "message": message})
}

/// Whether two messages say the same. With `lib` and its tests a type may be `Cart` in one and `cart::Cart` in the other.
fn same(a: &str, b: &str) -> bool {
    let bare = |s: &str| {
        let mut out = String::with_capacity(s.len());
        for part in s.split_inclusive("::") {
            let kept = part.strip_suffix("::").map_or(part, |p| p.trim_end_matches(text::is_name_char));
            out.push_str(kept);
        }
        out
    };
    a == b || bare(a) == bare(b)
}

/// The library a file outside of the project belongs to: the folder above its `src`.
fn krate(file: &Path) -> String {
    let folder = file.ancestors().skip(1).find(|d| d.ends_with("src")).and_then(Path::parent).or(file.parent());
    format!("the library `{}`", folder.and_then(Path::file_name).unwrap_or_default().to_string_lossy())
}

/// A range as numbers, which have an order.
fn corners(r: &Value) -> [u64; 4] {
    ["/start/line", "/start/character", "/end/line", "/end/character"].map(|p| r.pointer(p).and_then(Value::as_u64).unwrap_or(0))
}

fn from_corners([a, b, c, d]: [u64; 4]) -> Value {
    json!({"start": {"line": a, "character": b}, "end": {"line": c, "character": d}})
}

/// The compiler counts lines and characters from 1.
fn range(s: &Value) -> Value {
    let lines: Vec<&str> = s["text"].as_array().into_iter().flatten().filter_map(|l| l["text"].as_str()).collect();
    let units = |line: Option<&&str>, col: &Value| {
        let n = (col.as_u64().unwrap_or(1) as usize).saturating_sub(1);
        line.map_or(n, |l| l.chars().take(n).map(char::len_utf16).sum())
    };
    json!({
        "start": {"line": s["line_start"].as_u64().unwrap_or(1).max(1) - 1, "character": units(lines.first(), &s["column_start"])},
        "end": {"line": s["line_end"].as_u64().unwrap_or(1).max(1) - 1, "character": units(lines.last(), &s["column_end"])},
    })
}

/// Without `.` and `..`, which paths in `#[path]` and `include!` bring in.
pub fn normal(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => drop(out.pop()),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_container_can_leave_less_than_the_machine() {
        let gb = |n: u64| (n << 30).to_string();
        let new = |p: &Path| match p.to_string_lossy().replace('\\', "/").as_str() {
            "/sys/fs/cgroup/a/memory.max" => gb(4),
            "/sys/fs/cgroup/a/memory.current" => gb(3),
            "/sys/fs/cgroup/a/memory.stat" => format!("anon 5\ninactive_file {}\n", gb(1)),
            "/sys/fs/cgroup/a/b/memory.max" => "max".into(),
            "/sys/fs/cgroup/a/b/memory.current" => gb(1),
            _ => String::new(),
        };
        assert_eq!(left_in_groups("0::/a/b\n", new), Some(2048));
        assert_eq!(left_in_groups("0::/\n", new), None);
        let old = |p: &Path| match p.to_string_lossy().replace('\\', "/").as_str() {
            "/sys/fs/cgroup/memory/memory.limit_in_bytes" => gb(4),
            "/sys/fs/cgroup/memory/memory.usage_in_bytes" => gb(1),
            _ => String::new(),
        };
        assert_eq!(left_in_groups("4:cpu,memory:/of/the/machine\n0::/\n", old), Some(3072));
    }

    #[test]
    fn columns_become_utf16() {
        let s = json!({"line_start": 3, "line_end": 4, "column_start": 3, "column_end": 2,
            "text": [{"text": "𝒳x + y"}, {"text": "𝒳)"}]});
        assert_eq!(range(&s), json!({"start": {"line": 2, "character": 3}, "end": {"line": 3, "character": 2}}));
    }

    #[test]
    fn paths_in_types_make_no_difference() {
        assert!(same("no field `x` on type `&Cart`", "no field `x` on type `&shop::cart::Cart`"));
        assert!(!same("no field `x` on type `a::B`", "no field `x` on type `a::C`"));
    }

    #[test]
    fn cargo_is_quoted_from_its_error_on() {
        assert_eq!(complaint("   Compiling a\nerror: no such feature\n\nCaused by: x\n"), "error: no such feature\n\nCaused by: x");
        assert_eq!(complaint("error: bad"), "error: bad");
    }

    #[test]
    fn the_nearest_unfinished_target_decides() {
        let mut r = Report::default();
        r.compiled.insert("/w/a/src/ok.rs".into(), 1);
        r.broken.insert("/w/a/src/lib.rs".into());
        r.blocked.insert("/w/a/src/bin/tool/main.rs".into());
        for (f, c) in [
            ("/w/a/src/ok.rs", Coverage::Checked),
            ("/w/a/src/x/y.rs", Coverage::Checked),
            ("/w/a/src/bin/tool/args.rs", Coverage::Blocked),
            ("/w/b/src/lib.rs", Coverage::Unlinked),
        ] {
            assert_eq!(r.coverage(Path::new(f)), c, "{f}");
        }
    }

    #[test]
    fn settings_come_from_the_manifest() {
        let s = Settings::read(&json!({"features": ["a", "b"], "no-default-features": true, "target": "wasm32-unknown-unknown"}));
        assert_eq!(s.flags(), ["--features", "a,b", "--no-default-features", "--target", "wasm32-unknown-unknown"]);
        assert_eq!(Settings::read(&json!({"features": "all"})).flags(), ["--all-features"]);
        assert!(Settings::read(&Value::Null).is_default());
    }
}

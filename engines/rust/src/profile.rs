//! Where a program spends its time. The kernel interrupts it a thousand times a second and hands out a piece of the
//! stack; the unwinding tables of the program tell the functions on it, and the debug information their lines.
//! Only Linux gives that to anyone. On macOS a profiler has to be signed for it, so there samply does the looking.

mod samply;

use crate::{Engine, child::Answer, debug, failure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Set for the rustc calls that cargo makes through this program.
const WRAPPER: &str = "SEMADEX_PROFILE";
/// How long a program runs when nothing else is said. The core waits ten minutes, with the build.
const SECONDS: u64 = 60;
/// So much is printed; the data has more.
const PRINTED: usize = 20;
const KEPT: usize = 200;

/// Whether this process stands in for rustc; then it ends here.
pub fn stand_in() {
    if std::env::var_os(WRAPPER).is_none() {
        return;
    }
    let mut args = std::env::args_os().skip(1);
    let Some(rustc) = args.next().filter(|p| Path::new(p).file_stem().is_some_and(|n| n.eq_ignore_ascii_case("rustc"))) else { return };
    let args: Vec<OsString> = args.collect();
    let mut c = Command::new(rustc);
    c.args(&args);
    if args.iter().any(|a| a == "--crate-name") {
        // Lines, and frames that can be followed without tables. The last of several settings counts.
        c.args(["-C", "debuginfo=1", "-C", "strip=none", "-C", "force-frame-pointers=yes"]);
    }
    std::process::exit(c.status().ok().and_then(|s| s.code()).unwrap_or(101));
}

/// One place on a stack, as the sources have it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Frame {
    name: String,
    file: Option<PathBuf>,
    line: u32,
}

/// What was seen while a program ran.
#[derive(Default)]
struct Seen {
    /// Stacks, innermost first, as numbers of places, and how often each was seen.
    stacks: HashMap<Vec<u32>, u64>,
    /// Module and address in it.
    places: Vec<(PathBuf, u64)>,
    threads: HashSet<u32>,
    lost: u64,
}

struct Ran {
    seen: Seen,
    elapsed: f64,
    /// In the program itself, and in the system for it; all of it together where the system doesn't tell them apart.
    user: f64,
    system: Option<f64>,
    /// Bytes at most.
    memory: Option<u64>,
    /// None when it was stopped.
    status: Option<std::process::ExitStatus>,
    output: String,
}

/// The path of a function, without the numbers that rustc adds and without types, which part the time of one function
/// over all that it was made for.
fn plain(name: &str) -> String {
    let name = format!("{:#}", rustc_demangle::demangle(name));
    let (mut out, mut deep, mut before) = (String::new(), 0, ' ');
    for c in name.chars() {
        let types = c == '<' && (before.is_alphanumeric() || matches!(before, '_' | ':'));
        match c {
            '<' if deep > 0 || types => {
                if deep == 0 && out.ends_with("::") {
                    out.truncate(out.len() - 2);
                }
                deep += 1;
            }
            '>' if deep > 0 && before != '-' => deep -= 1,
            c if deep == 0 => out.push(c),
            _ => {}
        }
        before = c;
    }
    // `<a::B>::c` is `a::B::c`, where no trait is named.
    if let Some((of, rest)) = out.strip_prefix('<').and_then(|o| o.split_once(">::"))
        && !of.contains([' ', '<', '&', '(', '['])
    {
        out = format!("{of}::{rest}");
    }
    match out.char_indices().nth(160) {
        Some((i, _)) => format!("{}…", &out[..i]),
        None => out,
    }
}

#[test]
fn names_have_no_types() {
    assert_eq!(plain("a::b::<fn(u8) -> C<D>>::c::<E>"), "a::b::c");
    assert_eq!(plain("<a::B<C>>::g::<D>"), "a::B::g");
    assert_eq!(plain("<a::B<C> as d::E<F>>::g::{closure#0}"), "<a::B as d::E>::g::{closure#0}");
}

/// Resolves Windows PDB symbols via `llvm-symbolizer.exe` when `addr2line` finds no DWARF data.
#[cfg(windows)]
fn symbolize_pdb(module: &Path, addrs: &[u64]) -> Vec<Vec<Frame>> {
    use std::io::Write;
    use std::process::Stdio;
    let mut out = vec![Vec::new(); addrs.len()];
    if addrs.is_empty() || !module.is_file() {
        return out;
    }
    let find_tool = || -> Option<PathBuf> {
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                let p = dir.join("llvm-symbolizer.exe");
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        let llvm = PathBuf::from(r"C:\Program Files\LLVM\bin\llvm-symbolizer.exe");
        if llvm.is_file() {
            return Some(llvm);
        }
        // Fallback to rustup's `llvm-tools` component if installed.
        let libdir = Command::new("rustc").args(["--print", "target-libdir"]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        if libdir.status.success() {
            let p = PathBuf::from(String::from_utf8_lossy(&libdir.stdout).trim()).parent()?.join("bin").join("llvm-symbolizer.exe");
            if p.is_file() {
                return Some(p);
            }
        }
        None
    };
    let Some(tool) = find_tool() else { return out };
    let Ok(mut child) = Command::new(tool)
        .args(["--output-style=JSON", "--inlines", "--no-demangle", "--obj"])
        .arg(module)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return out;
    };
    let writer = child.stdin.take().map(|mut stdin| {
        let input: String = addrs.iter().map(|a| format!("0x{a:x}\n")).collect();
        std::thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        })
    });
    let output = child.wait_with_output();
    if let Some(w) = writer {
        let _ = w.join();
    }
    let Ok(output) = output else { return out };
    for (slot, line) in out.iter_mut().zip(String::from_utf8_lossy(&output.stdout).lines()) {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        for sym in v["Symbol"].as_array().into_iter().flatten() {
            let Some(raw) = sym["FunctionName"].as_str().filter(|s| !s.is_empty() && *s != "??") else { continue };
            let file = sym["FileName"].as_str().filter(|s| !s.is_empty() && *s != "??").map(|f| crate::text::strip_verbatim(PathBuf::from(f)));
            let line = sym["Line"].as_u64().unwrap_or(0) as u32;
            slot.push(Frame { name: plain(raw), file, line });
        }
    }
    out
}

/// The frames of each place, with the functions that were put into others.
fn symbols(places: &[(PathBuf, u64)]) -> Vec<Vec<Frame>> {
    let mut loaders: HashMap<&Path, Option<addr2line::Loader>> = HashMap::new();
    let mut out = Vec::with_capacity(places.len());
    #[cfg(windows)]
    let mut missing: HashMap<&Path, Vec<(usize, u64)>> = HashMap::new();
    for (idx, (module, address)) in places.iter().enumerate() {
        let l = loaders.entry(module).or_insert_with(|| addr2line::Loader::new(module).ok());
        let mut frames = Vec::new();
        if let Some(l) = l {
            if let Ok(mut all) = l.find_frames(*address) {
                while let Ok(Some(f)) = all.next() {
                    let name = f.function.as_ref().and_then(|n| n.raw_name().ok()).map(|n| plain(&n));
                    let at = f.location.as_ref();
                    if let Some(name) = name {
                        frames.push(Frame {
                            name,
                            file: at.and_then(|l| l.file).map(|p| crate::text::strip_verbatim(PathBuf::from(p))),
                            line: at.and_then(|l| l.line).unwrap_or(0),
                        });
                    }
                }
            }
            if frames.is_empty()
                && let Some(n) = l.find_symbol(*address)
            {
                frames.push(Frame { name: plain(n), file: None, line: 0 });
            }
        }
        #[cfg(windows)]
        if frames.is_empty() {
            missing.entry(module.as_path()).or_default().push((idx, *address));
        }
        #[cfg(not(windows))]
        let _ = idx;
        out.push(frames);
    }
    #[cfg(windows)]
    for (module, entries) in missing {
        let addrs: Vec<u64> = entries.iter().map(|(_, a)| *a).collect();
        for ((idx, _), frames) in entries.into_iter().zip(symbolize_pdb(module, &addrs)) {
            if !frames.is_empty() {
                out[idx] = frames;
            }
        }
    }
    for (frames, (module, _)) in out.iter_mut().zip(places) {
        if frames.is_empty() {
            let of = module.file_name().unwrap_or_default().to_string_lossy();
            frames.push(Frame { name: format!("(in {of})"), file: None, line: 0 });
        }
    }
    out
}

#[derive(Default)]
struct Part {
    /// Times it ran itself, and times it or something it called did.
    own: u64,
    all: u64,
    /// Where in it.
    lines: BTreeMap<(PathBuf, u32), u64>,
}

fn share(n: u64, of: u64) -> String {
    format!("{:>5.1}%", n as f64 * 100.0 / of.max(1) as f64)
}

/// `run -- args`, `test name` or `bench name`, with options of cargo, or a program.
struct Asked {
    command: Vec<String>,
    seconds: u64,
}

impl Asked {
    fn read(args: &[&str]) -> Result<Asked, String> {
        let mut seconds = SECONDS;
        let mut all = args.iter().peekable();
        while let Some(a) = all.next_if(|a| a.starts_with('-')) {
            match *a {
                "--seconds" => {
                    seconds = all
                        .next()
                        .and_then(|n| n.parse().ok())
                        .filter(|n| (1..=500).contains(n))
                        .ok_or("`--seconds` needs a number up to 500")?
                }
                "--json" | "--yaml" => return Err(format!("`{a}` goes before the task: `semadex {a} run ..`")),
                a => return Err(format!("no option `{a}` here; those of cargo go after `run`, `test` or `bench`")),
            }
        }
        let mut rest: Vec<String> = all.map(|a| a.to_string()).collect();
        if rest.first().is_some_and(|f| f == "cargo") {
            rest.remove(0);
        }
        let first = rest.first().ok_or("say what to run: `run`, `test NAME`, `bench NAME` or a program, with its arguments")?.clone();
        if matches!(first.as_str(), "run" | "r" | "test" | "t" | "bench") {
            // Unoptimized code spends its time elsewhere.
            let end = rest.iter().position(|a| a == "--").unwrap_or(rest.len());
            let chosen = rest[..end].iter().any(|a| a == "--release" || a == "-r" || a.starts_with("--profile"));
            if !chosen && first != "bench" {
                rest.insert(1, "--release".into());
            }
            rest.insert(0, "cargo".into());
        }
        Ok(Asked { command: rest, seconds })
    }
}

pub fn run(e: &Engine, p: &Value) -> Answer {
    let args: Vec<&str> = p["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let cwd = Path::new(p["cwd"].as_str().unwrap_or("/"));
    let asked = Asked::read(&args).map_err(failure)?;
    // Before a build that may take minutes.
    let samply = samply::wanted().then(samply::find).transpose().map_err(failure)?;
    let root = e
        .workspace(&cwd.join("Cargo.toml"))
        .or_else(|| e.workspace(&e.root().join("Cargo.toml")))
        .map_or_else(|| cwd.to_owned(), |w| w.root.clone());
    let me = std::env::current_exe().map_err(failure)?;
    // Apart from the usual builds, which have other settings.
    let mut env: Vec<(String, String)> = vec![
        ("RUSTC_WRAPPER".into(), me.display().to_string()),
        (WRAPPER.into(), "1".into()),
        ("CARGO_TARGET_DIR".into(), root.join("target/semadex-profile").display().to_string()),
    ];
    if !cfg!(windows) && std::env::var_os("CFLAGS").is_none() {
        env.push(("CFLAGS".into(), "-fno-omit-frame-pointer -g1".into()));
    }
    let t = debug::target::find(&asked.command, cwd, &env, |_| {}).map_err(failure)?;
    let mut c = Command::new(&t.program);
    c.args(&t.args).current_dir(&t.cwd).envs(t.env.iter().map(|(k, v)| (k, v)));
    if asked.command.get(1).is_some_and(|a| a == "bench") && !t.args.iter().any(|a| a == "--bench") {
        c.arg("--bench");
    }
    let limit = Duration::from_secs(asked.seconds);
    let ran = match samply {
        Some(s) => samply::watch(&s, &c, limit),
        None => sampler::watch(c, limit),
    }
    .map_err(failure)?;
    if let Some(n) = &t.note {
        e.left_out(n);
    }
    Ok(told(e, &root, &ran, &asked))
}

fn told(e: &Engine, root: &Path, ran: &Ran, asked: &Asked) -> Value {
    let places = symbols(&ran.seen.places);
    let shown = |f: &Path| crate::text::relative(e.root(), f);
    let root_s = crate::text::slash(&crate::text::strip_verbatim(root.to_path_buf())).trim_end_matches('/').to_owned();
    let target_s = format!("{root_s}/target");
    let below = |dir: &str, f: &Path| {
        let s = crate::text::slash(&crate::text::strip_verbatim(f.to_path_buf()));
        let eq = |a: &str, b: &str| if cfg!(windows) { a.eq_ignore_ascii_case(b) } else { a == b };
        s.len() > dir.len() && s.as_bytes()[dir.len()] == b'/' && eq(&s[..dir.len()], dir)
    };
    let is_ours = |f: &Option<PathBuf>| f.as_ref().is_some_and(|f| below(&root_s, f) && !below(&target_s, f));
    let is_std = |f: &Option<PathBuf>| {
        f.as_ref().is_some_and(|f| {
            let s = f.to_string_lossy().replace('\\', "/");
            s.starts_with("/rustc") || s.contains("/rustlib/src/rust/library/")
        })
    };
    let mut parts: HashMap<&str, Part> = HashMap::new();
    let mut ours: HashSet<&str> = HashSet::new();
    let mut lines: HashMap<(&Path, u32), (u64, &str)> = HashMap::new();
    let mut all = 0;
    for (stack, &n) in &ran.seen.stacks {
        all += n;
        let frames = || stack.iter().flat_map(|p| &places[*p as usize]);
        // Time in a small function of the standard library that was put into another is time of the other.
        if let Some(first) = stack.first().map(|p| &places[*p as usize])
            && let Some(f) = first.iter().find(|f| !is_std(&f.file)).or(first.last())
        {
            parts.entry(&f.name).or_default().own += n;
        }
        let mut met: HashSet<&str> = HashSet::new();
        for f in frames() {
            let p = parts.entry(&f.name).or_default();
            // A function that calls itself counts once.
            if met.insert(&f.name) {
                p.all += n;
                if let Some(file) = &f.file
                    && f.line > 0
                {
                    *p.lines.entry((file.clone(), f.line)).or_default() += n;
                }
            }
            if is_ours(&f.file) {
                ours.insert(&f.name);
            }
        }
        // The line of the project that all below it was done for.
        if let Some(f) = frames().find(|f| is_ours(&f.file) && f.line > 0)
            && let Some(file) = &f.file
        {
            lines.entry((file, f.line)).or_insert((0, &f.name)).0 += n;
        }
    }
    let place = |p: &Part| p.lines.iter().max_by_key(|(_, n)| **n).map(|((f, l), _)| (f.clone(), *l));
    let written = |f: &Path, l: u32| if below(&root_s, f) { format!("  {}:{l}", shown(f)) } else { String::new() };
    let mut by_own: Vec<(&&str, &Part)> = parts.iter().filter(|(_, p)| p.own > 0).collect();
    by_own.sort_by_key(|(n, p)| (std::cmp::Reverse(p.own), **n));
    let mut by_all: Vec<(&&str, &Part)> = parts.iter().filter(|(n, _)| ours.contains(**n)).collect();
    by_all.sort_by_key(|(n, p)| (std::cmp::Reverse((p.all, p.own)), **n));
    let mut by_line: Vec<_> = lines.into_iter().collect();
    by_line.sort_by_key(|((f, l), (n, _))| (std::cmp::Reverse(*n), *f, *l));

    let mut text = Vec::new();
    let many = if ran.seen.threads.len() == 1 { "1 thread".into() } else { format!("{} threads", ran.seen.threads.len()) };
    text.push(format!(
        "{:.2} s, with {:.2} s of work in {many}{}{}",
        ran.elapsed,
        ran.user,
        ran.system.map(|s| format!(" and {s:.2} s in the system")).unwrap_or_default(),
        ran.memory.map(|m| format!("; at most {} MB of memory", m.div_ceil(1 << 20))).unwrap_or_default()
    ));
    // Less than one in two hundred is noise.
    let counts = |n: u64| n * 200 >= all && n > 1;
    let mut list = |title: &str, rows: Vec<String>| {
        if !rows.is_empty() {
            text.push(format!("\n{title}"));
            text.extend(rows.into_iter().take(PRINTED));
        }
    };
    let row = |(n, p): &(&&str, &Part), first: u64| {
        let at = place(p).map(|(f, l)| written(&f, l)).unwrap_or_default();
        format!("{}  {n}{at}", share(first, all))
    };
    list(
        "Lines of the project, with all that was called there",
        by_line
            .iter()
            .filter(|(_, (n, _))| counts(*n))
            .map(|((f, l), (n, name))| format!("{}{}  in {name}", share(*n, all), written(f, *l)))
            .collect(),
    );
    list("Functions of the project, with what they call", by_all.iter().filter(|(_, p)| counts(p.all)).map(|r| row(r, r.1.all)).collect());
    list("All functions, without what they call", by_own.iter().filter(|(_, p)| counts(p.own)).map(|r| row(r, r.1.own)).collect());
    if all < 50 {
        text.push(format!(
            "\ntoo little work to say much ({all} samples, one for each millisecond): repeat it in a loop, or give it more to do"
        ));
    }
    if ran.seen.lost > 0 {
        e.left_out(&format!("{} samples were lost", ran.seen.lost));
    }
    let ok = match ran.status {
        None => {
            text.push(format!("\nit was stopped after {} s; `--seconds N` changes that", asked.seconds));
            true
        }
        Some(s) if s.success() => true,
        Some(s) => {
            text.push(format!("\nthe program ended with {s}:\n{}", ran.output.trim()));
            false
        }
    };
    let round = |n: u64| (n as f64 * 1000.0 / all.max(1) as f64).round() / 10.0;
    let function = |(n, p): &(&&str, &Part)| {
        let at = place(p);
        json!({"name": n, "own": round(p.own), "all": round(p.all), "file": at.as_ref().map(|(f, _)| shown(f)), "line": at.map(|a| a.1)})
    };
    let data = json!({
        "seconds": ran.elapsed, "work": ran.user, "system": ran.system, "memory": ran.memory, "samples": all, "stopped": ran.status.is_none(),
        "lines": by_line.iter().take(KEPT).map(|((f, l), (n, name))| json!({"file": shown(f), "line": l, "share": round(*n), "in": name})).collect::<Vec<_>>(),
        "project": by_all.iter().take(KEPT).map(function).collect::<Vec<_>>(),
        "functions": by_own.iter().take(KEPT).map(function).collect::<Vec<_>>(),
    });
    json!({"ok": ok, "text": text.join("\n"), "data": data})
}

/// Reads all, so that the program can go on, and keeps the end.
fn tail(mut from: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let (mut kept, mut b) = (Vec::new(), [0u8; 1 << 14]);
        while let Ok(n @ 1..) = from.read(&mut b) {
            kept.extend_from_slice(&b[..n]);
            let more = kept.len().saturating_sub(4000);
            kept.drain(..more);
        }
        kept
    })
}

#[cfg(not(target_os = "linux"))]
mod sampler {
    pub fn watch(_: super::Command, _: super::Duration) -> Result<super::Ran, String> {
        Err("this system needs samply for it".into())
    }
}

#[cfg(target_os = "linux")]
mod sampler {
    use super::*;
    use framehop::{ExplicitModuleSectionInfo, FrameAddress, Module};
    use object::{Object, ObjectSection, ObjectSegment};
    use std::io::Write;
    use std::ops::Range;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering, fence};
    use std::time::Instant;

    #[cfg(target_arch = "x86_64")]
    mod arch {
        pub use framehop::x86_64::{CacheX86_64 as Cache, UnwindRegsX86_64, UnwinderX86_64 as Native};
        /// bp, sp and ip, in the order of their numbers.
        pub const REGISTERS: u64 = 1 << 6 | 1 << 7 | 1 << 8;
        pub fn registers(r: &[u64]) -> (u64, u64, UnwindRegsX86_64) {
            (r[2], r[1], UnwindRegsX86_64::new(r[2], r[1], r[0]))
        }
    }
    #[cfg(target_arch = "aarch64")]
    mod arch {
        pub use framehop::aarch64::{CacheAarch64 as Cache, UnwindRegsAarch64, UnwinderAarch64 as Native};
        /// fp, lr, sp and pc.
        pub const REGISTERS: u64 = 1 << 29 | 1 << 30 | 1 << 31 | 1 << 32;
        pub fn registers(r: &[u64]) -> (u64, u64, UnwindRegsAarch64) {
            (r[3], r[2], UnwindRegsAarch64::new(r[1], r[2], r[0]))
        }
    }

    type Data = Arc<[u8]>;
    /// Of the stack, for each sample. What lies deeper is followed by frame pointers.
    const STACK: u32 = 8 << 10;
    /// Samples in a second; not a round number, so that nothing regular keeps step with it.
    const RATE: u64 = 997;
    /// More than this may take a right that users don't have.
    const PAGES: usize = 128;

    /// The samples of one processor.
    struct Ring {
        _fd: OwnedFd,
        base: *mut u8,
        page: usize,
    }

    impl Drop for Ring {
        fn drop(&mut self) {
            // SAFETY: the mapping was made with this size, and nothing points into it any more.
            unsafe { libc::munmap(self.base.cast(), self.page * (PAGES + 1)) };
        }
    }

    impl Ring {
        fn open(pid: libc::pid_t, cpu: i32) -> std::io::Result<Ring> {
            // `struct perf_event_attr`, by offsets from its header file.
            let mut attr = [0u8; 112];
            let mut put = |at: usize, v: u64| attr[at..at + 8].copy_from_slice(&v.to_ne_bytes());
            const SOFTWARE: u64 = 1;
            put(0, SOFTWARE | 112 << 32); // type, size
            put(8, 0); // the processor's clock
            put(16, RATE);
            const IP: u64 = 1;
            const TID: u64 = 1 << 1;
            const CALLCHAIN: u64 = 1 << 5;
            const REGS_USER: u64 = 1 << 12;
            const STACK_USER: u64 = 1 << 13;
            put(24, IP | TID | CALLCHAIN | REGS_USER | STACK_USER);
            const DISABLED: u64 = 1;
            const INHERIT: u64 = 1 << 1;
            const NO_KERNEL: u64 = 1 << 5 | 1 << 6;
            const COMM: u64 = 1 << 9;
            const FREQ: u64 = 1 << 10;
            const ON_EXEC: u64 = 1 << 12;
            const TASK: u64 = 1 << 13;
            const NO_KERNEL_CHAIN: u64 = 1 << 21;
            const MMAP2: u64 = 1 << 23;
            const COMM_EXEC: u64 = 1 << 24;
            const MMAP: u64 = 1 << 8;
            put(40, DISABLED | INHERIT | NO_KERNEL | COMM | FREQ | ON_EXEC | TASK | NO_KERNEL_CHAIN | MMAP | MMAP2 | COMM_EXEC);
            put(80, arch::REGISTERS);
            put(88, STACK as u64);
            const CLOEXEC: u64 = 1 << 3;
            // SAFETY: the attributes are as long as they say, and the call keeps no pointer to them.
            let fd = unsafe { libc::syscall(libc::SYS_perf_event_open, attr.as_ptr(), pid, cpu, -1, CLOEXEC) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: a new descriptor that nobody else has.
            let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            // SAFETY: no pointers are involved.
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
            // SAFETY: a new mapping at a place the kernel chooses.
            let base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    page * (PAGES + 1),
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if base == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Ring { _fd: fd, base: base.cast(), page })
        }

        /// The records since the last time.
        fn drain(&self, out: &mut Vec<Vec<u8>>) {
            let size = (self.page * PAGES) as u64;
            // SAFETY: `data_head` and `data_tail` of `struct perf_event_mmap_page` are at these places of its page, and
            // the kernel reads and writes them as whole numbers.
            let (head, tail) = unsafe { (&*self.base.add(1024).cast::<AtomicU64>(), &*self.base.add(1032).cast::<AtomicU64>()) };
            let end = head.load(Ordering::Acquire);
            let mut at = tail.load(Ordering::Relaxed);
            let read = |at: u64, n: usize| -> Vec<u8> {
                let from = (at % size) as usize;
                let first = n.min(size as usize - from);
                let mut b = vec![0u8; n];
                // SAFETY: both pieces are inside of the ring, and the kernel leaves them alone until `data_tail` passes them.
                unsafe {
                    let data = self.base.add(self.page);
                    std::ptr::copy_nonoverlapping(data.add(from), b.as_mut_ptr(), first);
                    std::ptr::copy_nonoverlapping(data, b.as_mut_ptr().add(first), n - first);
                }
                b
            };
            while at < end {
                let header = read(at, 8);
                let n = u16::from_ne_bytes([header[6], header[7]]) as usize;
                if n < 8 {
                    break;
                }
                out.push(read(at, n));
                at += n as u64;
            }
            fence(Ordering::SeqCst);
            tail.store(end, Ordering::Release);
        }
    }

    /// Reads a record from front to back.
    struct Record<'a>(&'a [u8]);

    impl<'a> Record<'a> {
        fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
            let (a, b) = self.0.split_at_checked(n)?;
            self.0 = b;
            Some(a)
        }
        fn long(&mut self) -> Option<u64> {
            self.bytes(8).map(|b| u64::from_ne_bytes(b.try_into().expect("eight")))
        }
        fn int(&mut self) -> Option<u32> {
            self.bytes(4).map(|b| u32::from_ne_bytes(b.try_into().expect("four")))
        }
    }

    /// An executable file, read once.
    struct Image {
        /// Offset in the file, size, address.
        code: Vec<(u64, u64, u64)>,
        sections: Sections,
    }

    #[derive(Clone, Default)]
    struct Sections {
        text: Option<(Range<u64>, Data)>,
        frames: Option<(Range<u64>, Data)>,
        header: Option<(Range<u64>, Data)>,
        got: Option<Range<u64>>,
        debug: Option<Data>,
    }

    impl Image {
        fn read(path: &Path) -> Option<Image> {
            let data = std::fs::read(path).ok()?;
            let f = object::File::parse(&data[..]).ok()?;
            let section = |name: &str| {
                let s = f.section_by_name(name)?;
                Some((s.address()..s.address() + s.size(), Data::from(s.uncompressed_data().ok()?)))
            };
            let runs = |s: &object::Segment| matches!(s.flags(), object::SegmentFlags::Elf { p_flags, .. } if p_flags.0 & object::elf::PF_X.0 != 0);
            let code = f.segments().filter(runs).map(|s| (s.file_range().0, s.file_range().1, s.address())).collect();
            let sections = Sections {
                text: section(".text"),
                frames: section(".eh_frame"),
                header: section(".eh_frame_hdr"),
                got: section(".got").map(|s| s.0),
                debug: section(".debug_frame").map(|s| s.1),
            };
            Some(Image { code, sections })
        }
    }

    /// The code that a process has loaded.
    #[derive(Clone, Default)]
    struct Loaded {
        unwinder: arch::Native<Data>,
        /// Where, by how much it is moved, and what.
        modules: Vec<(Range<u64>, u64, PathBuf)>,
    }

    #[derive(Default)]
    struct Reader {
        images: HashMap<PathBuf, Option<Image>>,
        processes: HashMap<u32, Loaded>,
        numbers: HashMap<(PathBuf, u64), u32>,
        cache: Option<Box<arch::Cache>>,
        seen: Seen,
    }

    impl Reader {
        /// Takes a record. Stacks come last, when the modules are known.
        fn take(&mut self, all: &[Vec<u8>]) {
            const MMAP2: u32 = 10;
            const LOST: u32 = 2;
            const COMM: u32 = 3;
            const FORK: u32 = 7;
            const SAMPLE: u32 = 9;
            const BY_EXEC: u16 = 1 << 13;
            let kind = |r: &[u8]| u32::from_ne_bytes(r[..4].try_into().expect("a header"));
            let order = |r: &&Vec<u8>| match kind(r) {
                FORK => 0,
                COMM => 1,
                MMAP2 => 2,
                _ => 3,
            };
            let mut sorted: Vec<&Vec<u8>> = all.iter().collect();
            sorted.sort_by_key(order);
            for r in sorted {
                let mut b = Record(&r[8..]);
                let _ = match kind(r) {
                    FORK => self.fork(&mut b),
                    COMM if u16::from_ne_bytes([r[4], r[5]]) & BY_EXEC != 0 => b.int().map(|pid| drop(self.processes.remove(&pid))),
                    MMAP2 => self.map(&mut b),
                    LOST => b.long().and_then(|_| b.long()).map(|n| self.seen.lost += n),
                    SAMPLE => self.sample(&mut b),
                    _ => None,
                };
            }
        }

        fn fork(&mut self, b: &mut Record) -> Option<()> {
            let (pid, parent) = (b.int()?, b.int()?);
            if pid != parent
                && let Some(p) = self.processes.get(&parent)
            {
                let copy = p.clone();
                self.processes.entry(pid).or_insert(copy);
            }
            Some(())
        }

        fn map(&mut self, b: &mut Record) -> Option<()> {
            let pid = b.int()?;
            b.int()?;
            let (start, len, offset) = (b.long()?, b.long()?, b.long()?);
            b.bytes(24)?;
            let executable = b.int()? & libc::PROT_EXEC as u32 != 0;
            b.int()?;
            let name = b.0.split(|c| *c == 0).next()?;
            let path = PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(name));
            if !executable || !path.is_absolute() {
                return None;
            }
            let image = self.images.entry(path.clone()).or_insert_with(|| Image::read(&path)).as_ref()?;
            let &(from, _, address) = image.code.iter().find(|c| (c.0 & !0xffff..c.0 + c.1).contains(&offset))?;
            let moved = start.wrapping_sub(address.wrapping_add(offset).wrapping_sub(from));
            let range = start..start + len;
            let s = image.sections.clone();
            let split = |s: Option<(Range<u64>, Data)>| s.map_or((None, None), |(r, d)| (Some(r), Some(d)));
            let ((text_svma, text), (eh_frame_svma, eh_frame), (eh_frame_hdr_svma, eh_frame_hdr)) =
                (split(s.text), split(s.frames), split(s.header));
            let info = ExplicitModuleSectionInfo {
                text_svma,
                text,
                eh_frame_svma,
                eh_frame,
                eh_frame_hdr_svma,
                eh_frame_hdr,
                got_svma: s.got,
                debug_frame: s.debug,
                ..Default::default()
            };
            let p = self.processes.entry(pid).or_default();
            p.unwinder.add_module(Module::new(path.display().to_string(), range.clone(), moved, info));
            p.modules.push((range, moved, path));
            Some(())
        }

        fn sample(&mut self, b: &mut Record) -> Option<()> {
            let ip = b.long()?;
            let (pid, tid) = (b.int()?, b.int()?);
            let n = b.long()?;
            // Marks between the parts of a chain are very high numbers.
            let chain: Vec<u64> = (0..n).map_while(|_| b.long()).filter(|a| *a < u64::MAX - 4096).collect();
            let abi = b.long()?;
            let registers: Vec<u64> =
                if abi == 0 { Vec::new() } else { (0..arch::REGISTERS.count_ones()).map_while(|_| b.long()).collect() };
            let size = b.long()? as usize;
            let stack = b.bytes(size)?;
            let used = if size > 0 { (b.long()? as usize).min(size) } else { 0 };
            let stack = &stack[..used];
            self.seen.threads.insert(tid);
            let p = self.processes.entry(pid).or_default();
            let mut addresses: Vec<u64> = Vec::new();
            if registers.len() == arch::REGISTERS.count_ones() as usize {
                let (pc, sp, regs) = arch::registers(&registers);
                let mut read = |a: u64| {
                    let at = a.checked_sub(sp).ok_or(())? as usize;
                    stack.get(at..at + 8).map(|b| u64::from_ne_bytes(b.try_into().expect("eight"))).ok_or(())
                };
                let cache = self.cache.get_or_insert_with(|| Box::new(arch::Cache::new()));
                let mut frames = p.unwinder.iter_frames(pc, regs, cache, &mut read);
                while let Ok(Some(f)) = frames.next() {
                    addresses.push(match f {
                        FrameAddress::InstructionPointer(a) => a,
                        // The call is before the place to go back to.
                        FrameAddress::ReturnAddress(a) => a.get() - 1,
                    });
                    if addresses.len() > 2000 {
                        break;
                    }
                }
            }
            // The stack goes on below the piece that was taken.
            let last = addresses.last().map(|a| a + 1);
            if let Some(i) = chain.iter().rposition(|a| Some(*a) == last) {
                addresses.extend(chain[i + 1..].iter().map(|a| a.wrapping_sub(1)));
            } else if addresses.len() < 2 {
                addresses = chain.iter().enumerate().map(|(i, a)| if i == 0 { *a } else { a.wrapping_sub(1) }).collect();
            }
            if addresses.is_empty() {
                addresses.push(ip);
            }
            let mut numbers = Vec::new();
            for a in addresses {
                let Some((_, moved, path)) = p.modules.iter().rev().find(|m| m.0.contains(&a)) else { continue };
                let key = (path.clone(), a.wrapping_sub(*moved));
                let next = self.numbers.len() as u32;
                numbers.push(*self.numbers.entry(key).or_insert_with_key(|k| {
                    self.seen.places.push(k.clone());
                    next
                }));
            }
            if !numbers.is_empty() {
                *self.seen.stacks.entry(numbers).or_default() += 1;
            }
            Some(())
        }
    }

    fn refused(e: &std::io::Error) -> String {
        let level = std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid").unwrap_or_default();
        let why = match e.raw_os_error() {
            Some(libc::EACCES | libc::EPERM) if level.trim().parse::<i32>().is_ok_and(|l| l > 2) => {
                format!(
                    "this system forbids it to users: `sudo sysctl kernel.perf_event_paranoid=2` allows it until the next start (it is {} now)",
                    level.trim()
                )
            }
            Some(libc::EACCES | libc::EPERM) => {
                "this container forbids it: Docker allows it with `--cap-add PERFMON` or `--security-opt seccomp=unconfined`".into()
            }
            Some(libc::ENOSYS) => "this kernel has no `perf_event_open`".into(),
            _ => e.to_string(),
        };
        format!("the program could not be watched: {why}")
    }

    /// Runs a program and looks at its stacks.
    pub fn watch(mut c: Command, limit: Duration) -> Result<Ran, String> {
        let text = |e: std::io::Error| e.to_string();
        let mut pipes = [[0i32; 2]; 2];
        for p in &mut pipes {
            // SAFETY: there is room for both descriptors.
            if unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
                return Err(text(std::io::Error::last_os_error()));
            }
        }
        // SAFETY: new descriptors that nobody else has.
        let [hello, go] = pipes.map(|p| unsafe { (std::fs::File::from_raw_fd(p[0]), std::fs::File::from_raw_fd(p[1])) });
        let (say, wait) = (hello.1.as_raw_fd(), go.0.as_raw_fd());
        // It tells its number and waits until it is watched.
        // SAFETY: only calls that are allowed between fork and exec, on memory of this function.
        unsafe {
            c.pre_exec(move || {
                let pid = libc::getpid().to_ne_bytes();
                let mut b = [0u8; 1];
                if libc::write(say, pid.as_ptr().cast(), 4) != 4 || libc::read(wait, b.as_mut_ptr().cast(), 1) != 1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
        let program = Path::new(c.get_program()).display().to_string();
        // `spawn` comes back only once the program runs.
        let spawned = std::thread::spawn(move || {
            let r = c.spawn();
            drop(hello.1);
            r
        });
        let (mut hello, mut go) = (hello.0, go.1);
        let mut pid = [0u8; 4];
        let told = hello.read_exact(&mut pid);
        let pid = i32::from_ne_bytes(pid);
        let rings: std::io::Result<Vec<Ring>> = if told.is_ok() {
            let cpus = std::fs::read_to_string("/sys/devices/system/cpu/online").unwrap_or_default();
            numbers(cpus.trim()).into_iter().map(|cpu| Ring::open(pid, cpu)).collect()
        } else {
            Ok(Vec::new())
        };
        let start = Instant::now();
        if rings.is_ok() {
            let _ = go.write_all(&[1]);
        }
        // Without a word it gives up.
        drop(go);
        let child = spawned.join().map_err(|_| "could not start the program")?;
        let rings = rings.map_err(|e| refused(&e))?;
        let mut child = child.map_err(|e| format!("{program}: {e}"))?;
        let (out, err) = (tail(child.stdout.take().expect("piped")), tail(child.stderr.take().expect("piped")));
        let mut reader = Reader::default();
        let mut records = Vec::new();
        let mut look = |reader: &mut Reader| {
            rings.iter().for_each(|r| r.drain(&mut records));
            reader.take(&records);
            records.clear();
        };
        let (mut status, mut stopped) = (0, false);
        // SAFETY: a plain structure of numbers, for which zeros are good.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: both places are ours; the child is not waited for elsewhere.
            let r = unsafe { libc::wait4(pid, &mut status, libc::WNOHANG, &mut usage) };
            if r != 0 {
                break;
            }
            if !stopped && start.elapsed() > limit {
                stopped = true;
                // SAFETY: the group was made for this program and what it starts.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
            }
            look(&mut reader);
            std::thread::sleep(Duration::from_millis(3));
        }
        let elapsed = start.elapsed().as_secs_f64();
        look(&mut reader);
        // What it left running would keep the pipes open.
        // SAFETY: as above.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        let output = [out.join().unwrap_or_default(), err.join().unwrap_or_default()]
            .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
            .join("\n");
        let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
        Ok(Ran {
            seen: reader.seen,
            elapsed,
            user: seconds(usage.ru_utime),
            system: Some(seconds(usage.ru_stime)),
            memory: Some(usage.ru_maxrss as u64 * 1024),
            status: (!stopped).then(|| std::os::unix::process::ExitStatusExt::from_raw(status)),
            output,
        })
    }

    /// `0-3,6` as numbers.
    fn numbers(list: &str) -> Vec<i32> {
        let one = |r: &str| {
            let (a, b) = r.split_once('-').unwrap_or((r, r));
            Some(a.parse().ok()?..=b.parse().ok()?)
        };
        let all: Vec<i32> = list.split(',').filter_map(one).flatten().collect();
        if all.is_empty() { vec![0] } else { all }
    }

    #[test]
    fn lists_of_processors_are_read() {
        assert_eq!(numbers("0-2,5"), [0, 1, 2, 5]);
        assert_eq!(numbers(""), [0]);
    }
}

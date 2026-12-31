//! Has samply (<https://github.com/mstange/samply>) watch a program, and reads what it wrote down.

use super::{Ran, Seen, tail};
use object::{Object, ObjectSegment};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Names the program, and has it used on Linux too.
const NAMED: &str = "SEMADEX_SAMPLY";

pub fn wanted() -> bool {
    !cfg!(target_os = "linux") || std::env::var_os(NAMED).is_some()
}

pub fn find() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os(NAMED) {
        return Ok(p.into());
    }
    let cargo = std::env::home_dir().map(|h| h.join(".cargo/bin"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    let name = format!("samply{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&path)
        .chain(cargo)
        .chain(["/opt/homebrew/bin".into(), "/usr/local/bin".into()])
        .map(|d| d.join(&name))
        .find(|p| p.is_file())
        .ok_or("the profiler needs samply on this system: `cargo install --locked samply` installs it".into())
}

/// The parts that are needed of the format of the Firefox profiler. Its tables are columns.
#[derive(Deserialize)]
struct Profile {
    libs: Vec<Lib>,
    threads: Vec<Thread>,
}

#[derive(Deserialize)]
struct Lib {
    path: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    register_time: f64,
    unregister_time: Option<f64>,
    samples: Samples,
    stack_table: Stacks,
    frame_table: Frames,
    func_table: Functions,
    resource_table: Resources,
}

#[derive(Deserialize)]
struct Samples {
    stack: Vec<Option<u32>>,
    /// Microseconds that the thread worked since the sample before.
    #[serde(rename = "threadCPUDelta")]
    work: Vec<Option<u64>>,
}

#[derive(Deserialize)]
struct Stacks {
    prefix: Vec<Option<u32>>,
    frame: Vec<u32>,
}

#[derive(Deserialize)]
struct Frames {
    /// From the start of the library, and inside the call where it is one.
    address: Vec<i64>,
    func: Vec<u32>,
}

#[derive(Deserialize)]
struct Functions {
    resource: Vec<i64>,
}

#[derive(Deserialize)]
struct Resources {
    lib: Vec<Option<i64>>,
}

/// Where the first byte of a program lies by its own count. Programs of macOS start behind 4 GB that stay empty,
/// and Windows PE binaries start at their image base.
fn base(module: &Path) -> u64 {
    let Ok(file) = std::fs::File::open(module) else { return 0 };
    let data = object::ReadCache::new(file);
    let Ok(o) = object::File::parse(&data) else { return 0 };
    if matches!(o, object::File::Pe32(_) | object::File::Pe64(_)) {
        return o.relative_address_base();
    }
    o.segments().find(|s| matches!(s.name(), Ok(Some("__TEXT")))).map_or(0, |s| s.address())
}

/// The samples, the seconds of work in them, and how long the program ran.
fn read(p: &Profile, base: impl Fn(&Path) -> u64) -> (Seen, f64, f64) {
    let bases: Vec<u64> = p.libs.iter().map(|l| base(&l.path)).collect();
    let mut seen = Seen::default();
    let mut known: HashMap<(usize, u64), u32> = HashMap::new();
    let (mut work, mut first, mut last) = (0, f64::INFINITY, f64::NEG_INFINITY);
    for (number, t) in p.threads.iter().enumerate() {
        let mut stacks: HashMap<u32, u64> = HashMap::new();
        for (stack, us) in t.samples.stack.iter().zip(&t.samples.work) {
            // A thread that waits is written down as well.
            let us = us.unwrap_or(0);
            if let (Some(s), 1..) = (stack, us) {
                *stacks.entry(*s).or_default() += 1;
                work += us;
            }
        }
        if stacks.is_empty() {
            continue;
        }
        seen.threads.insert(number as u32);
        first = first.min(t.register_time);
        last = last.max(t.unregister_time.unwrap_or(f64::NEG_INFINITY));
        let place = |stack: u32| {
            let frame = *t.stack_table.frame.get(stack as usize)? as usize;
            let resource = *t.func_table.resource.get(*t.frame_table.func.get(frame)? as usize)?;
            let lib = (*t.resource_table.lib.get(usize::try_from(resource).ok()?)?)?;
            let lib = usize::try_from(lib).ok().filter(|l| *l < p.libs.len())?;
            Some((lib, u64::try_from(*t.frame_table.address.get(frame)?).ok()?))
        };
        for (stack, n) in stacks {
            let mut numbers = Vec::new();
            let mut at = Some(stack);
            // A caller always stands before what it calls; anything else could go round forever.
            while let Some(s) = at {
                if let Some((lib, address)) = place(s) {
                    numbers.push(*known.entry((lib, address)).or_insert_with(|| {
                        seen.places.push((p.libs[lib].path.clone(), address + bases[lib]));
                        seen.places.len() as u32 - 1
                    }));
                }
                at = t.stack_table.prefix.get(s as usize).copied().flatten().filter(|p| *p < s);
            }
            if !numbers.is_empty() {
                *seen.stacks.entry(numbers).or_default() += n;
            }
        }
    }
    (seen, work as f64 / 1e6, (last - first) / 1e3)
}

#[cfg(windows)]
fn kill_children(parent_pid: u32) {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    // SAFETY: Win32 process snapshot enumeration over valid stack-allocated PROCESSENTRY32W.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                if entry.th32ParentProcessID == parent_pid && entry.th32ProcessID != parent_pid {
                    let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                    let exe = String::from_utf16_lossy(&entry.szExeFile[..len]);
                    if !exe.eq_ignore_ascii_case("samply.exe") {
                        let h = OpenProcess(PROCESS_TERMINATE, 0, entry.th32ProcessID);
                        if !h.is_null() {
                            TerminateProcess(h, 1);
                            CloseHandle(h);
                        }
                    }
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
}

pub fn watch(samply: &Path, program: &Command, limit: Duration) -> Result<Ran, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let file = dir.path().join("profile.json");
    let mut c = Command::new(samply);
    c.args(["record", "--save-only", "--rate", "997", "--output"]).arg(&file).arg("--").arg(program.get_program()).args(program.get_args());
    c.envs(program.get_envs().filter_map(|(k, v)| Some((k, v?))));
    if let Some(d) = program.get_current_dir() {
        c.current_dir(d);
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|e| format!("{}: {e}", samply.display()))?;
    let (out, err) = (tail(child.stdout.take().expect("piped")), tail(child.stderr.take().expect("piped")));
    let start = Instant::now();
    let mut stopped = false;
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        if !stopped && start.elapsed() > limit {
            stopped = true;
            // Only the program: samply has yet to write.
            #[cfg(unix)]
            let _ = Command::new("pkill").args(["-KILL", "-P", &child.id().to_string()]).status();
            #[cfg(windows)]
            kill_children(child.id());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let wall = start.elapsed().as_secs_f64();
    let output = [out, err].map(|t| String::from_utf8_lossy(&t.join().unwrap_or_default()).trim().to_owned()).join("\n");
    let text = std::fs::read(&file).map_err(|_| format!("samply could not watch the program:\n{}", output.trim()))?;
    let p: Profile = serde_json::from_slice(&text).map_err(|e| format!("samply wrote something that can't be read: {e}"))?;
    let (seen, work, elapsed) = read(&p, base);
    Ok(Ran {
        seen,
        elapsed: if elapsed.is_finite() { elapsed } else { wall },
        user: work,
        system: None,
        memory: None,
        status: (!stopped).then_some(status),
        output,
    })
}

#[test]
fn a_recording_is_read() {
    let p = serde_json::json!({
        "libs": [{"path": "/a/rg"}, {"path": "/usr/lib/libc"}],
        "threads": [{
            "registerTime": 1000.0, "unregisterTime": 3500.0,
            // main -> f -> a call of the library; one sample of it waits, one frame lies in no library.
            "samples": {"stack": [2, 2, 1, 2, null, 3], "threadCPUDelta": [900, 1000, 1100, 0, 5, 1000]},
            "stackTable": {"prefix": [null, 0, 1, 1], "frame": [0, 1, 2, 3]},
            "frameTable": {"address": [16, 32, 48, -1], "func": [0, 1, 2, 3]},
            "funcTable": {"resource": [0, 0, 1, -1]},
            "resourceTable": {"lib": [0, 1]}
        }]
    });
    let (seen, work, elapsed) = read(&serde_json::from_value(p).unwrap(), |m| if m.ends_with("rg") { 1 << 32 } else { 0 });
    let mut all: Vec<_> = seen.stacks.iter().map(|(s, n)| (s.iter().map(|p| seen.places[*p as usize].1).collect::<Vec<_>>(), *n)).collect();
    all.sort();
    let (main, f) = ((1 << 32) + 16, (1 << 32) + 32);
    assert_eq!(all, [(vec![48, f, main], 2), (vec![f, main], 2)]);
    assert_eq!((work, elapsed, seen.threads.len()), (0.004, 2.5, 1));
}

//! What engines need of the machine's memory, and what to do when it is too much.

use std::path::{Path, PathBuf};

/// Memory of a process and everything it started, in MB.
pub fn of_tree(pid: u32) -> u64 {
    let parents = system::parents();
    let mut tree = vec![pid];
    let mut i = 0;
    while i < tree.len() {
        let at = tree[i];
        for &(c, p) in &parents {
            if p == at && !tree.contains(&c) {
                tree.push(c);
            }
        }
        i += 1;
    }
    tree.iter().map(|p| of(*p)).sum()
}

/// Without the files a process has mapped: the system takes those back when it needs to.
pub fn of(pid: u32) -> u64 {
    system::of(pid).unwrap_or(0)
}

#[cfg(all(unix, not(target_os = "macos")))]
mod system {
    use std::path::{Path, PathBuf};

    fn read(path: impl AsRef<Path>) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    /// `1234 kB` after a label, in MB.
    fn field(text: &str, label: &str) -> Option<u64> {
        let kb: u64 = text.lines().find_map(|l| l.strip_prefix(label))?.trim().split(' ').next()?.parse().ok()?;
        Some(kb / 1024)
    }

    /// Every process, with the one that started it.
    pub fn parents() -> Vec<(u32, u32)> {
        std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let stat = read(e.path().join("stat"));
                // The name in the middle can hold spaces and parentheses.
                let parent = stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()?;
                Some((e.file_name().to_str()?.parse().ok()?, parent))
            })
            .collect()
    }

    pub fn of(pid: u32) -> Option<u64> {
        let status = read(format!("/proc/{pid}/status"));
        Some(field(&status, "RssAnon:")? + field(&status, "RssShmem:").unwrap_or(0))
    }

    /// Of the machine, or of the container where that has less.
    pub fn all() -> Option<u64> {
        let container = group(&read("/proc/self/cgroup"), read).unwrap_or(u64::MAX);
        Some(field(&read("/proc/meminfo"), "MemTotal:")?.min(container))
    }

    /// The least limit of the groups around this process, as containers and services have them, in MB.
    pub fn group(own: &str, read: impl Fn(PathBuf) -> String) -> Option<u64> {
        let mut limits = Vec::new();
        for l in own.lines() {
            let mut parts = l.splitn(3, ':').skip(1);
            let (Some(kind), Some(path)) = (parts.next(), parts.next()) else { continue };
            let (top, name) = match kind {
                "" => ("/sys/fs/cgroup", "memory.max"),
                k if k.split(',').any(|k| k == "memory") => ("/sys/fs/cgroup/memory", "memory.limit_in_bytes"),
                _ => continue,
            };
            // In a container the path can be that of the machine, and what is at the top belongs to the container.
            let at = Path::new(top).join(path.trim_start_matches('/'));
            let around = at.ancestors().take_while(|d| d.starts_with(top));
            limits.extend(around.filter_map(|d| read(d.join(name)).trim().parse::<u64>().ok()));
        }
        limits.into_iter().min().map(|b| b >> 20)
    }
}

#[cfg(target_os = "macos")]
mod system {
    use std::mem::{size_of, zeroed};

    pub fn parents() -> Vec<(u32, u32)> {
        // Some more than there are now, for those that start in between.
        // SAFETY: without a buffer it only counts.
        let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) }.max(0) as usize + 64;
        let mut pids = vec![0i32; n];
        // SAFETY: the buffer is as large as said.
        let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), (n * size_of::<i32>()) as i32) }.max(0) as usize;
        pids.truncate(n);
        let parent = |pid: i32| {
            // SAFETY: plain numbers, for which zeros are good, and a buffer as large as said.
            unsafe {
                let mut i: libc::proc_bsdinfo = zeroed();
                let size = size_of::<libc::proc_bsdinfo>() as i32;
                (libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut i).cast(), size) == size).then_some(i.pbi_ppid)
            }
        };
        pids.iter().filter_map(|p| Some((*p as u32, parent(*p)?))).collect()
    }

    /// What Activity Monitor shows as its memory.
    pub fn of(pid: u32) -> Option<u64> {
        // SAFETY: the structure is the one that this version of the call fills.
        unsafe {
            let mut i: libc::rusage_info_v2 = zeroed();
            (libc::proc_pid_rusage(pid as i32, libc::RUSAGE_INFO_V2, (&raw mut i).cast()) == 0).then_some(i.ri_phys_footprint >> 20)
        }
    }

    pub fn all() -> Option<u64> {
        let (mut bytes, mut size) = (0u64, size_of::<u64>());
        // SAFETY: the value has eight bytes, and there is room for them.
        let r = unsafe { libc::sysctlbyname(c"hw.memsize".as_ptr(), (&raw mut bytes).cast(), &mut size, std::ptr::null_mut(), 0) };
        (r == 0).then_some(bytes >> 20)
    }
}

#[cfg(target_os = "windows")]
mod system {
    use std::mem::{size_of, zeroed};
    use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    pub fn parents() -> Vec<(u32, u32)> {
        // SAFETY: snapshot handle is wrapped in OwnedHandle and PROCESSENTRY32W has dwSize initialized.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap.is_null() || snap == INVALID_HANDLE_VALUE {
                return Vec::new();
            }
            let _owned = OwnedHandle::from_raw_handle(snap as RawHandle);
            let mut entry: PROCESSENTRY32W = zeroed();
            entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
            let mut out = Vec::new();
            if Process32FirstW(snap, &mut entry) != 0 {
                loop {
                    out.push((entry.th32ProcessID, entry.th32ParentProcessID));
                    if Process32NextW(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }
            out
        }
    }

    pub fn of(pid: u32) -> Option<u64> {
        // SAFETY: process handle is wrapped in OwnedHandle and counters struct size is passed accurately.
        unsafe {
            let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if raw.is_null() {
                return None;
            }
            let _owned = OwnedHandle::from_raw_handle(raw as RawHandle);
            let mut info: PROCESS_MEMORY_COUNTERS_EX = zeroed();
            info.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            let ok = K32GetProcessMemoryInfo(raw, (&raw mut info).cast(), info.cb);
            (ok != 0).then_some((info.PrivateUsage as u64) >> 20)
        }
    }

    pub fn all() -> Option<u64> {
        // SAFETY: MEMORYSTATUSEX has dwLength initialized.
        unsafe {
            let mut status: MEMORYSTATUSEX = zeroed();
            status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
            (GlobalMemoryStatusEx(&mut status) != 0).then_some(status.ullTotalPhys >> 20)
        }
    }
}

/// What all engines may use together, in MB: `SEMADEX_MEMORY_MB`, else half of the
/// machine's or the container's memory.
pub fn limit() -> u64 {
    if let Some(mb) = std::env::var("SEMADEX_MEMORY_MB").ok().and_then(|v| v.parse().ok()) {
        return mb;
    }
    (system::all().unwrap_or(8192) / 2).max(1024)
}

/// An engine, for the choice of the one to stop.
#[derive(Debug, Clone, Copy)]
pub struct Use {
    pub mb: u64,
    /// What it needed after loading the project.
    pub loaded_mb: u64,
    pub idle_secs: u64,
    pub busy: bool,
}

/// Which engine to stop so that all stay under the limit. It starts again when it is needed.
///
/// First one that has grown a lot since it loaded, because it comes back smaller. Then the one
/// unused for longest, but not the last one: a project that is larger than the limit would load
/// again for every question.
pub fn to_stop(engines: &[Use], limit: u64) -> Option<usize> {
    if engines.iter().map(|e| e.mb).sum::<u64>() <= limit {
        return None;
    }
    let free = || engines.iter().enumerate().filter(|(_, e)| !e.busy);
    let grown = free().filter(|(_, e)| e.loaded_mb > 0 && e.mb > e.loaded_mb * 2).max_by_key(|(_, e)| e.mb - e.loaded_mb);
    let unused = || free().filter(|_| engines.len() > 1).max_by_key(|(_, e)| e.idle_secs);
    grown.or_else(unused).map(|(i, _)| i)
}

/// An engine that nobody asked for this long makes room for those of other projects.
const RESTED: u64 = 60;

/// Which of a project's own engines to stop because those of all projects together use more than the limit: the one
/// unused for longest, if it is one of these. The other background processes see to theirs in the same way.
pub fn to_yield(own: &[Use], others: &[Use], limit: u64) -> Option<usize> {
    if others.is_empty() || own.iter().chain(others).map(|e| e.mb).sum::<u64>() <= limit {
        return None;
    }
    let longest = |all: &[Use]| all.iter().enumerate().filter(|(_, e)| !e.busy).max_by_key(|(_, e)| e.idle_secs).map(|(i, e)| (i, e.idle_secs));
    let (i, idle) = longest(own)?;
    (idle >= RESTED && longest(others).is_none_or(|(_, theirs)| theirs <= idle)).then_some(i)
}

/// A background process writes down what its engines use, beside its socket.
pub fn write_note(at: &Path, engines: &[Use]) {
    let lines: String = engines.iter().map(|e| format!("{} {} {}\n", e.mb, e.idle_secs, u8::from(e.busy))).collect();
    let _ = std::fs::write(at, lines);
}

/// What the other background processes wrote in the last minute. An older note is of one that was killed.
pub fn other_notes(own: &Path) -> Vec<Use> {
    let Some(files) = own.parent().and_then(|d| std::fs::read_dir(d).ok()) else { return Vec::new() };
    let notes = files.flatten().map(|f| f.path()).filter(|p| p.extension() == own.extension() && p != own);
    let read = |p: PathBuf| {
        let age = p.metadata().ok()?.modified().ok()?.elapsed().unwrap_or_default().as_secs();
        if age > 60 {
            let _ = std::fs::remove_file(&p);
            return None;
        }
        Some((age, std::fs::read_to_string(p).ok()?))
    };
    let parse = |line: &str, age: u64| {
        let n: Vec<u64> = line.split(' ').filter_map(|n| n.parse().ok()).collect();
        let [mb, idle, busy] = n[..] else { return None };
        Some(Use { mb, loaded_mb: 0, idle_secs: idle + age, busy: busy == 1 })
    };
    notes.filter_map(read).flat_map(|(age, t)| t.lines().filter_map(|l| parse(l, age)).collect::<Vec<_>>()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_make_room_for_each_other() {
        let e = |mb, idle_secs, busy| Use { mb, loaded_mb: mb, idle_secs, busy };
        assert_eq!(to_yield(&[e(900, 500, false)], &[e(100, 1, false)], 1000), None);
        assert_eq!(to_yield(&[e(900, 500, false)], &[], 500), None);
        assert_eq!(to_yield(&[e(200, 70, false), e(900, 500, false)], &[e(100, 1, false)], 1000), Some(1));
        // The other one has rested longer, this one is needed, this one is at work.
        assert_eq!(to_yield(&[e(900, 500, false)], &[e(200, 501, false)], 1000), None);
        assert_eq!(to_yield(&[e(900, 20, false)], &[e(200, 1, false)], 1000), None);
        assert_eq!(to_yield(&[e(900, 500, true)], &[e(200, 1, false)], 1000), None);
    }

    #[test]
    fn notes_are_read_by_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.use"), dir.path().join("b.use"));
        write_note(&a, &[Use { mb: 300, loaded_mb: 0, idle_secs: 7, busy: false }, Use { mb: 5, loaded_mb: 0, idle_secs: 0, busy: true }]);
        std::fs::write(dir.path().join("b.log"), "1 1 1\n").unwrap();
        assert!(other_notes(&a).is_empty());
        let seen: Vec<_> = other_notes(&b).iter().map(|e| (e.mb, e.busy)).collect();
        assert_eq!(seen, [(300, false), (5, true)]);
    }

    #[test]
    fn a_process_counts_with_what_it_started() {
        let me = std::process::id();
        let mine = std::hint::black_box(vec![1u8; 8 << 20]);
        #[cfg(windows)]
        let mut child = std::process::Command::new("ping")
            .args(["-n", "6", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        assert!(of(me) >= 8);
        assert!(of_tree(me) >= of(me));
        assert!(system::parents().contains(&(child.id(), me)));
        assert!(system::all() > Some(256));
        drop(mine);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(limit() >= 1024);
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_container_has_less_than_the_machine() {
        let read = |p: std::path::PathBuf| match p.to_str().unwrap() {
            "/sys/fs/cgroup/a/memory.max" => (4u64 << 30).to_string(),
            "/sys/fs/cgroup/a/b/memory.max" => "max".into(),
            "/sys/fs/cgroup/memory/memory.limit_in_bytes" => (2u64 << 30).to_string(),
            _ => String::new(),
        };
        assert_eq!(system::group("0::/a/b\n", read), Some(4096));
        assert_eq!(system::group("0::/\n", read), None);
        assert_eq!(system::group("4:cpu,memory:/of/the/machine\n0::/\n", read), Some(2048));
    }

    #[test]
    fn the_engine_to_stop_has_grown_or_is_unused() {
        let e = |mb, loaded_mb, idle_secs| Use { mb, loaded_mb, idle_secs, busy: false };
        assert_eq!(to_stop(&[e(500, 500, 9), e(500, 500, 1)], 1000), None);
        assert_eq!(to_stop(&[e(900, 800, 1), e(200, 200, 9)], 1000), Some(1));
        assert_eq!(to_stop(&[e(900, 300, 1), e(200, 200, 9)], 1000), Some(0));
        // A project that needs this much from the start.
        assert_eq!(to_stop(&[e(2000, 1500, 1)], 1000), None);
        assert_eq!(to_stop(&[Use { busy: true, ..e(2000, 500, 1) }], 1000), None);
    }
}

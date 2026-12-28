//! Checks of projects that are too large to keep in memory at once.
//!
//! ty keeps all that it finds out about a project, some 300 KB for each file. Where that is more
//! than a third of the memory, a check goes through the files in parts and forgets between them.
//! Afterwards only the files that changed are read, and those that import them.

use crate::imports::{absolute, package_of};
use crate::{certain, check, moving, text};
use rayon::prelude::*;
use ruff_db::files::{File, system_path_to_file};
use ruff_db::system::{OsSystem, SystemPath, SystemPathBuf};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Value, json};
use std::hash::{Hash, Hasher};
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;
use ty_project::parallel::ParallelIteratorExt;
use ty_project::{Db as _, ProjectDatabase, SemanticDb as _};

const OF_A_FILE: u64 = 300_000;

/// What the last check of a large project found, by the folder of the project.
#[derive(Default)]
struct Last {
    /// Of settings and installed packages.
    setting: u64,
    files: FxHashMap<String, (u64, String)>,
}

static LAST: LazyLock<Mutex<FxHashMap<SystemPathBuf, Last>>> = LazyLock::new(Mutex::default);

/// The memory that a check may take.
fn budget() -> u64 {
    static BUDGET: LazyLock<u64> = LazyLock::new(|| {
        if let Some(mb) = std::env::var("SEMADEX_PYTHON_MB").ok().and_then(|v| v.parse::<u64>().ok()) {
            return mb << 20;
        }
        total_memory() / 3
    });
    *BUDGET
}

#[cfg(unix)]
fn total_memory() -> u64 {
    // SAFETY: they only read numbers of the system.
    let all = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES).max(0) as u64 * libc::sysconf(libc::_SC_PAGESIZE).max(0) as u64 };
    // Of a container.
    let limit = ["/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"].iter().find_map(|f| std::fs::read_to_string(f).ok()?.trim().parse::<u64>().ok());
    limit.map_or(all, |l| l.min(all))
}

#[cfg(windows)]
fn total_memory() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: MEMORYSTATUSEX is a plain C struct with dwLength initialized to its exact byte size.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&raw mut status) != 0 { status.ullTotalPhys } else { 0 }
    }
}

/// The memory that the program has now.
#[cfg(all(unix, not(target_os = "macos")))]
fn used() -> u64 {
    let pages = std::fs::read_to_string("/proc/self/statm").ok().and_then(|s| s.split(' ').nth(1)?.parse::<u64>().ok()).unwrap_or(0);
    // SAFETY: it only reads a number.
    pages * unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(0) as u64
}

#[cfg(target_os = "macos")]
fn used() -> u64 {
    // SAFETY: the system fills in at most the size it is given, and any bytes are such a structure.
    unsafe {
        let mut info: libc::proc_taskinfo = std::mem::zeroed();
        let size = size_of::<libc::proc_taskinfo>() as i32;
        let got = libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDTASKINFO, 0, (&raw mut info).cast(), size);
        if got == size { info.pti_resident_size } else { 0 }
    }
}

#[cfg(windows)]
fn used() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: PROCESS_MEMORY_COUNTERS is a plain C struct sized by cb; GetCurrentProcess returns a pseudo-handle.
    unsafe {
        let mut info: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        info.cb = size;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut info, size) != 0 { info.WorkingSetSize as u64 } else { 0 }
    }
}

pub fn is_large(files: usize) -> bool {
    files as u64 * OF_A_FILE > budget()
}

/// Whether what was found out so far takes so much that the next request had better start anew.
pub fn is_full() -> bool {
    used() > budget()
}

/// The report on a file, for one that knows what `previous` names.
pub fn report(uri: &str, items: &[Value], previous: Option<&String>) -> (String, Value) {
    let mut h = rustc_hash::FxHasher::default();
    json!(items).to_string().hash(&mut h);
    let id = format!("{:016x}", h.finish());
    let report = if previous == Some(&id) {
        json!({"kind": "unchanged", "uri": uri, "resultId": id, "version": null})
    } else {
        json!({"kind": "full", "uri": uri, "resultId": id, "version": null, "items": items})
    };
    (id, report)
}

/// The files that have to be checked. What the others have is told already.
pub fn pending<'u>(db: &ProjectDatabase, files: Vec<(&'u str, File)>, previous: &FxHashMap<String, String>, out: &Mutex<Vec<Value>>) -> Vec<(&'u str, File)> {
    let root = db.project().root(db).to_path_buf();
    let setting = settings_of(db, &root);
    let mut last = LAST.lock().unwrap();
    let last = last.entry(root).or_default();
    if last.setting != setting {
        *last = Last { setting, files: FxHashMap::default() };
        return files;
    }
    let is_same = |uri: &str, file: File| last.files.get(uri).is_some_and(|(s, _)| *s == stamp(db, file));
    let changed: FxHashSet<File> = files.iter().filter(|(u, f)| !is_same(u, *f)).map(|(_, f)| *f).collect();
    // A file that is gone, or that one asks for by itself, says nothing of the others.
    let reached = importers(db, &changed);
    files
        .into_iter()
        .filter(|(uri, file)| {
            let known = last.files.get(*uri).map(|(_, id)| id).filter(|id| previous.get(*uri) == Some(id));
            let Some(id) = known.filter(|_| !reached.contains(file)) else { return true };
            out.lock().unwrap().push(json!({"kind": "unchanged", "uri": uri, "resultId": id, "version": null}));
            false
        })
        .collect()
}

/// Keeps what was found, for the next check.
pub fn keep(db: &ProjectDatabase, uri: &str, stamp: u64, id: String) {
    if let Some(last) = LAST.lock().unwrap().get_mut(db.project().root(db)) {
        last.files.insert(uri.to_string(), (stamp, id));
    }
}

/// Checks files with databases of its own, one after the other.
pub fn check(db: &ProjectDatabase, mut files: Vec<(&str, File)>, previous: &FxHashMap<String, String>, out: &Mutex<Vec<Value>>) {
    // What is close together uses the same.
    files.sort_by_key(|(_, f)| text::disk_path(db, *f));
    let files: Vec<(&str, u64, &SystemPath)> = files.iter().filter_map(|(u, f)| Some((*u, stamp(db, *f), text::disk_path(db, *f)?))).collect();
    let before = used();
    let limit = budget().max(before + budget() / 2);
    let mut rest = files.as_slice();
    while !rest.is_empty() {
        let metadata = db.project().metadata(db).clone();
        let system = OsSystem::new(db.project().root(db));
        let part = ProjectDatabase::use_defaults(metadata, system);
        loop {
            let (now, later) = rest.split_at(rest.len().min(8 * rayon::current_num_threads()));
            now.par_iter().for_each_with_project_db(&part, |part, (uri, stamp, path)| {
                let Ok(file) = system_path_to_file(part, path) else { return };
                let items = check::file(part, file);
                ruff_db::parsed::parsed_module(part, part.program_file(file).python_file(part)).clear_if_closed(part);
                let (id, report) = report(uri, &items, previous.get(*uri));
                keep(part, uri, *stamp, id);
                out.lock().unwrap().push(report);
            });
            rest = later;
            if rest.is_empty() || used() > limit {
                break;
            }
        }
    }
}

pub fn stamp(db: &ProjectDatabase, file: File) -> u64 {
    text::disk_path(db, file).map_or(0, |p| stamp_of(p.as_std_path()))
}

fn stamp_of(path: &std::path::Path) -> u64 {
    let mut h = rustc_hash::FxHasher::default();
    if let Ok(m) = path.metadata() {
        m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).hash(&mut h);
        m.len().hash(&mut h);
    }
    h.finish()
}

fn settings_of(db: &ProjectDatabase, root: &SystemPath) -> u64 {
    let mut h = rustc_hash::FxHasher::default();
    for name in ["pyproject.toml", "ruff.toml", ".ruff.toml", "ty.toml", "requirements.txt", "setup.cfg", "setup.py"] {
        stamp_of(root.join(name).as_std_path()).hash(&mut h);
    }
    let environment = db.project().program(db).resolver_environment(db);
    for p in ty_module_resolver::search_paths(db, environment, ty_module_resolver::ModuleResolveMode::Typing).filter(|p| !p.is_first_party()) {
        p.as_system_path().map(|p| stamp_of(p.as_std_path())).hash(&mut h);
    }
    h.finish()
}

/// These files, and all that import them, directly or by way of others.
fn importers(db: &ProjectDatabase, changed: &FxHashSet<File>) -> FxHashSet<File> {
    let mut reached = changed.clone();
    let Some(any) = changed.iter().next() else { return reached };
    let roots = moving::roots(db, *any);
    let mut by_import: FxHashMap<String, Vec<File>> = FxHashMap::default();
    let mut tests: Vec<(&SystemPath, File)> = Vec::new();
    for file in &db.project().files(db) {
        let Some(path) = text::disk_path(db, file) else { continue };
        let module = moving::module_at(&roots, path).unwrap_or_default();
        let package = package_of(&module, moving::is_init(path)).to_string();
        for (level, name) in certain::imported(db, file) {
            let Some(name) = absolute(*level, Some(name.as_str()).filter(|n| !n.is_empty()), &package) else { continue };
            // `import a.b` runs `a` too.
            let ends = name.match_indices('.').map(|(at, _)| at).chain([name.len()]);
            for end in ends {
                by_import.entry(name[..end].to_string()).or_default().push(file);
            }
        }
        tests.push((path, file));
    }
    let mut next: Vec<File> = changed.iter().copied().collect();
    while let Some(file) = next.pop() {
        let Some(path) = text::disk_path(db, file) else { continue };
        let by_name = moving::module_at(&roots, path).and_then(|m| by_import.get(&m)).into_iter().flatten().copied();
        // Tests get fixtures without an import. What Python can't name is imported by its last part.
        let folder = path.parent().filter(|_| path.file_name() == Some("conftest.py"));
        let by_place = tests.iter().filter(|(p, _)| folder.is_some_and(|f| p.starts_with(f))).map(|(_, f)| *f);
        let by_stem = path.file_stem().and_then(|m| by_import.get(m)).into_iter().flatten().copied();
        for f in by_name.chain(by_place).chain(by_stem) {
            if reached.insert(f) {
                next.push(f);
            }
        }
    }
    reached
}

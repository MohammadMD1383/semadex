//! What engines need of the machine's memory, and what to do when it is too much.

use std::path::Path;

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// `1234 kB` after a label, in MB.
fn field(text: &str, label: &str) -> Option<u64> {
    let kb: u64 = text.lines().find_map(|l| l.strip_prefix(label))?.trim().split(' ').next()?.parse().ok()?;
    Some(kb / 1024)
}

/// Memory of a process and everything it started, in MB.
pub fn of_tree(pid: u32) -> u64 {
    let parents: Vec<(u32, u32)> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let stat = read(e.path().join("stat"));
            // The name in the middle can hold spaces and parentheses.
            let parent = stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()?;
            Some((e.file_name().to_str()?.parse().ok()?, parent))
        })
        .collect();
    let mut tree = vec![pid];
    let mut i = 0;
    while i < tree.len() {
        let at = tree[i];
        tree.extend(parents.iter().filter(|(_, p)| *p == at).map(|(c, _)| *c));
        i += 1;
    }
    tree.iter().map(|p| of(*p)).sum()
}

/// Without the files a process has mapped: the system takes those back when it needs to.
pub fn of(pid: u32) -> u64 {
    let status = read(format!("/proc/{pid}/status"));
    field(&status, "RssAnon:").unwrap_or(0) + field(&status, "RssShmem:").unwrap_or(0)
}

/// What the engines of one project may use together, in MB: `SEMADEX_MEMORY_MB`, else half of the
/// machine's or the container's memory.
pub fn limit() -> u64 {
    if let Some(mb) = std::env::var("SEMADEX_MEMORY_MB").ok().and_then(|v| v.parse().ok()) {
        return mb;
    }
    let machine = field(&read("/proc/meminfo"), "MemTotal:").unwrap_or(8192);
    let container = read("/sys/fs/cgroup/memory.max").trim().parse::<u64>().map_or(u64::MAX, |b| b >> 20);
    (machine.min(container) / 2).max(1024)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_counts_with_what_it_started() {
        let me = std::process::id();
        let mine = std::hint::black_box(vec![1u8; 8 << 20]);
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        assert!(of(me) >= 8);
        assert!(of_tree(me) >= of(me));
        drop(mine);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(limit() >= 1024);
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

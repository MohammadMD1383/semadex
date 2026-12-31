//! `semadex-php syntax`: checks every PHP file under the current folder (or given paths) with `php -l`,
//! pruning `vendor`, `node_modules`, and `.git`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub fn run(args: &[String]) -> ExitCode {
    let batch_size = match Command::new("php")
        .args(["-r", "exit(PHP_VERSION_ID < 80300 ? 1 : 0);"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(s) if s.success() => 50,
        Ok(_) => 1,
        Err(e) => {
            eprintln!("could not run php: {e}");
            return ExitCode::FAILURE;
        }
    };

    let roots: Vec<PathBuf> = if args.is_empty() { vec![PathBuf::from(".")] } else { args.iter().map(PathBuf::from).collect() };
    let mut files = Vec::new();
    for root in &roots {
        collect(root, &mut files);
    }
    files.sort();
    if files.is_empty() {
        return ExitCode::SUCCESS;
    }

    let chunks: Vec<Vec<PathBuf>> = files.chunks(batch_size).map(|c| c.to_vec()).collect();
    let chunks = Arc::new(chunks);
    let next = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let out_lock = Arc::new(Mutex::new(()));
    let workers = chunks.len().min(2);
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let (chunks, next, failed, out_lock) = (chunks.clone(), next.clone(), failed.clone(), out_lock.clone());
        handles.push(std::thread::spawn(move || {
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(batch) = chunks.get(i) else { break };
                match Command::new("php").arg("-l").args(batch).stdin(Stdio::null()).output() {
                    Ok(output) => {
                        let _guard = out_lock.lock().ok();
                        let _ = std::io::stdout().write_all(&output.stdout);
                        let _ = std::io::stderr().write_all(&output.stderr);
                        if !output.status.success() {
                            failed.store(true, Ordering::Relaxed);
                        }
                    }
                    Err(e) => {
                        let _guard = out_lock.lock().ok();
                        eprintln!("could not run php: {e}");
                        failed.store(true, Ordering::Relaxed);
                    }
                }
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
    if failed.load(Ordering::Relaxed) { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}

fn collect(path: &Path, out: &mut Vec<PathBuf>) {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return };
    if meta.is_file() {
        if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("php")) {
            out.push(path.to_path_buf());
        }
        return;
    }
    if !meta.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(path) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if matches!(name.to_str(), Some("vendor" | "node_modules" | ".git")) {
            continue;
        }
        let child = entry.path();
        if let Ok(kind) = entry.file_type() {
            if kind.is_dir() {
                collect(&child, out);
            } else if kind.is_file() && child.extension().is_some_and(|e| e.eq_ignore_ascii_case("php")) {
                out.push(child);
            }
        }
    }
}

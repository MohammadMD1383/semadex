//! Checking many files. Asked in messages, tsrs checks one after the other with a single type
//! checker, which then knows the types of the whole project and is never made smaller. Here several
//! threads have a checker each, as far as there is memory, and give it back now and then.

use crate::refactor::{self, File};
use crate::{Answer, Engine, failure};
use serde_json::Value;
use std::cell::Cell;
use std::sync::{Arc, OnceLock};
use tsrs_core::context::{Context, with_request_id};
use tsrs_lsproto::{ClientCapabilities, DocumentUri, ResolvedClientCapabilities};

/// The number of files after which what a checker knows takes more than it saves.
const MANY: usize = 2000;
/// tsrs makes no more for one project.
const CHECKERS: usize = 3;

static CLIENT: OnceLock<Arc<ResolvedClientCapabilities>> = OnceLock::new();

/// What the core understands of a problem, from its `initialize`.
pub fn client_can(capabilities: &Value) {
    if let Ok(c) = tsrs_lsproto::json::unmarshal::<ClientCapabilities>(capabilities.to_string().as_bytes()) {
        let _ = CLIENT.set(Arc::new(c.resolve()));
    }
}

/// How many files to check at a time. Each checker of a large project takes about a gigabyte.
pub fn threads() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let gigabytes = free_memory().map_or(CHECKERS, |m| (m >> 30) as usize);
    // The project itself is still to be read.
    cores.min(CHECKERS).min(gigabytes.saturating_sub(2) / 2).max(1)
}

/// Only Linux has it in a file.
fn free_memory() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let free = info.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?.trim().trim_end_matches(" kB").parse::<u64>().ok()? << 10;
    // A container can have less than the machine.
    let number = |f: &str| std::fs::read_to_string(f).ok()?.trim().parse::<u64>().ok();
    let own = number("/sys/fs/cgroup/memory.max").map(|m| m.saturating_sub(number("/sys/fs/cgroup/memory.current").unwrap_or(0)));
    Some(own.map_or(free, |o| o.min(free)))
}

/// One thread's checks.
pub struct Checks {
    context: Context,
    done: Cell<usize>,
}

impl Checks {
    pub fn new(thread: usize) -> Checks {
        let client = CLIENT.get().cloned().unwrap_or_default();
        let context = tsrs_lsproto::with_client_capabilities(&Context::background(), client);
        // With a name, and an end that could come, it gets the same checker again.
        let (context, _) = with_request_id(&context, &format!("checks-{thread}")).with_cancel();
        Checks { context, done: Cell::new(0) }
    }

    /// The answer to `textDocument/diagnostic`, and what `more` finds with the same types.
    pub fn check(&self, e: &Engine, uri: &str, more: impl FnOnce(&mut File) -> Vec<Value>) -> Answer {
        self.done.set(self.done.get() + 1);
        if self.done.get() > MANY {
            self.done.set(1);
            // A checker that was interrupted is thrown away, with all it has.
            let (over, end) = self.context.with_cancel();
            end.call();
            refactor::with_checker(e, uri, &over, |f| _ = f.checker.get_diagnostics_exported(&over, f.file))?;
        }
        e.ask("custom/projectInfo", serde_json::json!({"textDocument": {"uri": uri}}))?;
        let server = e.tsrs.get().ok_or_else(|| failure("not started"))?;
        let context = tsrs_project::checkerpool::with_checker_data_lease(&self.context);
        let name = DocumentUri::from(uri);
        let service = server.session().get_language_service(&context, &name).map_err(|e| failure(format!("{e:?}")))?;
        let found = service.provide_diagnostics(&context, &name).map_err(|e| failure(format!("{e:?}")))?;
        let text = tsrs_lsproto::json::marshal(&found).map_err(failure)?;
        drop((found, service));
        let mut out: Value = serde_json::from_str(&text).map_err(|e| failure(e.to_string()))?;
        let found = refactor::with_checker(e, uri, &context, more)?;
        if let Some(items) = out["items"].as_array_mut() {
            items.extend(found);
        }
        Ok(out)
    }
}

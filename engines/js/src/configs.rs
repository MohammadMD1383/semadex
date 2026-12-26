//! Mistakes in the `tsconfig.json` files themselves, which TypeScript reports before all others.

use crate::projects::{Host, disk};
use crate::refactor::{self, offset};
use crate::{Engine, compat, text};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use tsrs_ast::Diagnostic;
use tsrs_core::arena::Region;
use tsrs_core::{CompilerOptions, ModuleKind, ModuleResolutionKind, ScriptTarget};

/// The problems of some configs, by the file that has them.
#[derive(Default)]
pub struct Problems {
    by_file: BTreeMap<PathBuf, Vec<Value>>,
    seen: BTreeSet<PathBuf>,
}

impl Problems {
    /// Those of the config that a file is under.
    pub fn of(&mut self, e: &Engine, file: &Path) {
        let info = e.ask("custom/projectInfo", json!({"textDocument": {"uri": text::uri(file)}})).unwrap_or_default();
        let config = PathBuf::from(info["configFilePath"].as_str().unwrap_or(""));
        // One that semadex made up is on no disk.
        let own = config.is_file();
        let Some(config) = own.then_some(config).or_else(|| above(file, e.root())) else { return };
        if !config.starts_with(e.root()) || crate::uncovered::is_sample(e.root(), &config) || !self.seen.insert(config.clone()) {
            return;
        }
        let version = config.parent().and_then(compat::version);
        let found = e.projects.lock().unwrap().problems_of(&config, || written(&config, version));
        self.add(found);
        if own {
            let found = refactor::with_file(e, &text::uri(file), |f| {
                let all = f.program.get_options_diagnostics();
                all.iter().filter_map(|d| shown(d, &config, version)).collect()
            });
            self.add(found.unwrap_or_default());
        }
    }

    fn add(&mut self, found: Vec<(PathBuf, Value)>) {
        for (path, problem) in found {
            let of_file = self.by_file.entry(path).or_default();
            if !of_file.contains(&problem) {
                of_file.push(problem);
            }
        }
    }

    /// As `relatedDocuments` of an answer.
    pub fn related(mut self, e: &Engine) -> Value {
        self.by_file.iter_mut().for_each(|(path, items)| crate::absent::forgive(e, path, items));
        let reports = self.by_file.into_iter().filter(|(_, items)| !items.is_empty()).map(|(path, items)| (text::uri(&path), json!({"kind": "full", "items": items})));
        reports.collect::<serde_json::Map<_, _>>().into()
    }
}

/// The config that would include a file if it did not leave it out.
fn above(file: &Path, root: &Path) -> Option<PathBuf> {
    let dirs = file.ancestors().skip(1).take_while(|d| d.starts_with(root));
    dirs.map(|d| (d, d.join("tsconfig.json"))).find(|(d, c)| c.is_file() || crate::deno::config_in(d).is_some()).map(|(_, c)| c).filter(|c| c.is_file())
}

/// What is wrong with a config as it is written, by the file that has it, which can be one that it
/// extends.
fn written(config: &Path, version: Option<u32>) -> Vec<(PathBuf, Value)> {
    // Everything the parser allocates is freed with the region.
    let region = Region::new(64 << 10);
    let _scope = region.enter();
    // As the file is, not as `compat` has it.
    let host = Host { fs: disk(), dir: config.parent().unwrap_or(config).to_string_lossy().into_owned() };
    let (parsed, errors) = tsrs_tsoptions::get_parsed_command_line_of_config_file(&config.to_string_lossy(), None, None, &host, None);
    let of_syntax = parsed.iter().filter_map(|p| p.config_file).flat_map(|f| f.source_file.diagnostics());
    let all = errors.iter().chain(of_syntax).chain(parsed.iter().flat_map(|p| &p.errors));
    let mut out: Vec<_> = all.filter_map(|d| shown(d, config, version)).collect();
    if let (Some(options), Some(version @ 6..)) = (parsed.as_ref().and_then(|p| p.parsed_config.compiler_options), version) {
        let source = std::fs::read_to_string(config).unwrap_or_default();
        out.extend(given_up(&options, version).into_iter().map(|(name, value, message)| {
            let at = source.find(&format!("\"{name}\"")).map_or((0, 0), |i| (i, i + name.len() + 2));
            let code = if version == 6 { 5101 } else { 5102 } + if value.is_empty() { 0 } else { 6 };
            (config.to_owned(), json!({"range": text::range(&source, at.0, at.1), "severity": 1, "code": code, "source": "ts", "message": message}))
        }));
    }
    out
}

/// Options that TypeScript 6 warns of and TypeScript 7 no longer has. `compat` keeps their meaning,
/// so tsrs does not see them.
fn given_up(o: &CompilerOptions, version: u32) -> Vec<(&'static str, &'static str, String)> {
    if version == 6 && !o.ignore_deprecations.is_empty() {
        return Vec::new();
    }
    let all = [
        ("baseUrl", "", !o.base_url.is_empty()),
        ("outFile", "", !o.out_file.is_empty()),
        ("downlevelIteration", "", !o.downlevel_iteration.is_unknown()),
        ("target", "ES5", o.target == ScriptTarget::ES5),
        ("module", "AMD", o.module == ModuleKind::AMD),
        ("module", "UMD", o.module == ModuleKind::UMD),
        ("module", "System", o.module == ModuleKind::SYSTEM),
        ("moduleResolution", "classic", o.module_resolution == ModuleResolutionKind::CLASSIC),
        ("moduleResolution", "node10", o.module_resolution == ModuleResolutionKind::NODE10),
        ("alwaysStrict", "false", o.always_strict.is_false()),
        ("esModuleInterop", "false", o.es_module_interop.is_false()),
        ("allowSyntheticDefaultImports", "false", o.allow_synthetic_default_imports.is_false()),
    ];
    let said = |name: &str, value: &str| {
        let option = if value.is_empty() { name.to_owned() } else { format!("{name}={value}") };
        match version {
            6 => format!("Option '{option}' is deprecated and will stop functioning in TypeScript 7.0. Specify compilerOption '\"ignoreDeprecations\": \"6.0\"' to silence this error."),
            _ => format!("Option '{option}' has been removed. Please remove it from your configuration."),
        }
    };
    all.into_iter().filter(|a| a.2).map(|(name, value, _)| (name, value, said(name, value))).collect()
}

/// Options that were dropped before TypeScript 6.
const OLDER: [&str; 9] = [
    "charset", "importsNotUsedAsValues", "keyofStringsOnly", "noImplicitUseStrict", "noStrictGenericChecks",
    "out", "preserveValueImports", "suppressExcessPropertyErrors", "suppressImplicitAnyIndexErrors",
];

/// What only matters when files are written, or what `compat` takes care of.
fn is_left_out(d: &Diagnostic, version: Option<u32>) -> bool {
    match d.code() {
        // An output file that would replace a source or was not built, and where files end up.
        5011 | 5055 | 5056 | 5096 | 6059 | 6305 | 6307 => true,
        // About a config that semadex made up.
        6306 | 6310 => d.message_args().iter().any(|a| a.contains("/tsconfig.semadex.")),
        // An option or value that is gone in TypeScript 7. See `given_up`.
        5101 | 5102 | 5107 | 5108 => true,
        5095 => version.is_none_or(|v| v < 7),
        5023 | 5025 => version.is_none_or(|v| v < 6) && d.message_args().first().is_some_and(|a| OLDER.contains(&a.as_str())),
        _ => false,
    }
}

fn shown(d: &Diagnostic, config: &Path, version: Option<u32>) -> Option<(PathBuf, Value)> {
    if is_left_out(d, version) {
        return None;
    }
    let path = d.file().map_or_else(|| config.to_owned(), |f| PathBuf::from(f.file_name()));
    if path.extension().is_none_or(|x| x != "json") || path.components().any(|c| c.as_os_str() == "node_modules") {
        return None;
    }
    let source = std::fs::read_to_string(&path).ok()?;
    let range = match (d.file(), d.loc()) {
        (Some(f), Some(at)) => {
            // `compat` adds lines somewhere in the middle.
            let (start, end) = (offset(at.pos()), offset(at.end()));
            let read = f.text();
            let same = read.bytes().zip(source.bytes()).take_while(|(a, b)| a == b).count();
            let (start, end) = if end <= same || read.len() == source.len() {
                (start, end)
            } else {
                let more = read.len().checked_sub(source.len())?;
                (start.checked_sub(more).filter(|s| *s >= same)?, end - more)
            };
            let value = source.get(start..end)?.trim_matches(['"', '\'']).to_ascii_lowercase();
            let gone = matches!(value.as_str(), "es3" | "es5" | "amd" | "umd" | "system" | "none" | "classic" | "node" | "node10");
            if d.code() == 6046 && gone && version.is_none_or(|v| v < 7) {
                return None;
            }
            json!({"start": text::position(&source, start), "end": text::position(&source, end)})
        }
        // TypeScript says it of no place.
        _ if let Some(at) = d.message_args().first().map(|a| format!("\"{a}\"")).and_then(|a| Some((source.find(&a)?, a.len()))) => text::range(&source, at.0, at.0 + at.1),
        _ => json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}),
    };
    Some((path, json!({"range": range, "severity": 1, "code": d.code(), "source": "ts", "message": d.localize()})))
}

//! Ruff: its rules with the project's own configuration, its fixes, its formatter and import order.

use crate::text;
use ruff_db::diagnostic::Diagnostic;
use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_db::system::SystemPath;
use ruff_linter::Locator;
use ruff_linter::directives::{Flags, extract_directives};
use ruff_linter::line_width::LineLength;
use ruff_linter::linter::{check_path, lint_fix, parse_unchecked_source};
use ruff_linter::packaging::detect_package_root;
use ruff_linter::package::PackageRoot;
use ruff_linter::registry::Rule;
use ruff_linter::rule_selector::{PreviewOptions, RuleSelector};
use ruff_linter::settings::types::UnsafeFixes;
use ruff_linter::settings::{LinterSettings, flags};
use ruff_linter::settings::rule_table::RuleTable;
use ruff_linter::source_kind::SourceKind;
use ruff_linter::suppression::Suppressions;
use ruff_python_ast::{PySourceType, SourceType};
use ruff_python_codegen::Stylist;
use ruff_python_index::Indexer;
use ruff_text_size::TextRange;
use ruff_workspace::Settings;
use ruff_workspace::configuration::Configuration;
use ruff_workspace::pyproject::{find_fallback_target_version, find_settings_toml};
use ruff_workspace::resolver::{ConfigurationOrigin, ConfigurationTransformer, resolve_root_settings};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// The settings for a folder.
pub struct Rules {
    settings: Settings,
    /// When the files that can hold a configuration were written.
    written: Vec<Option<SystemTime>>,
}

struct AsIs;
impl ConfigurationTransformer for AsIs {
    fn transform(&self, config: Configuration) -> Configuration {
        config
    }
}

static FOLDERS: Mutex<Option<HashMap<PathBuf, Arc<Rules>>>> = Mutex::new(None);

/// Called before each request: leaves out what is no longer as it was read.
pub fn refresh() {
    if let Some(all) = FOLDERS.lock().unwrap().as_mut() {
        all.retain(|folder, rules| rules.written == written(folder));
    }
}

fn written(folder: &Path) -> Vec<Option<SystemTime>> {
    let names = ["ruff.toml", ".ruff.toml", "pyproject.toml"];
    folder.ancestors().flat_map(|f| names.map(|n| f.join(n).metadata().and_then(|m| m.modified()).ok())).collect()
}

/// What `check` looks for in a project without a Ruff configuration: mistakes, and no matters of taste.
/// ty finds undefined names itself, better.
const MISTAKES: &[&str] = &[
    "F", "PLE", "B002", "B003", "B005", "B006", "B008", "B012", "B014", "B015", "B016", "B017", "B018", "B020", "B021", "B022",
    "B023", "B025", "B029", "B030", "B031", "B032", "B033", "B035", "B039", "E713", "E714", "E721", "E722", "ASYNC100",
    "ASYNC105", "ASYNC115", "ASYNC210", "ASYNC220", "ASYNC221", "ASYNC222", "ASYNC230", "ASYNC251", "DTZ901", "LOG001", "LOG002", "LOG009",
    "LOG015", "G010", "PLW0127", "PLW0128", "PLW0129", "PLW0131", "PLW0133", "PLW0177", "PLW0211", "PLW0245", "PLW0406",
    "PLW0602", "PLW0604", "PLW0642", "PLW0711", "PLW1501", "PLW1507", "PLW1508", "PLW1509", "PLW2101", "PLR0124", "PLR0206", "PLR1704",
    "PIE794", "PIE796", "PT010", "PT014", "PT015", "PT020", "PT024", "PT025", "PT026", "PT031", "RUF006", "RUF008", "RUF009", 
    "RUF016", "RUF018", "RUF019", "RUF024", "RUF026", "RUF028", "RUF030", "RUF032", "RUF033", "RUF034", "RUF040", "RUF043",
    "W605", "S102", "S307", "S501", "S506", "S602", "TRY203", "YTT",
];

/// Rules whose fix is another way to write the same: offered where one asks, whether the project uses
/// the rule or not.
const REWRITES: &[&str] = &[
    "UP003", "UP004", "UP006", "UP007", "UP008", "UP010", "UP012", "UP015", "UP018", "UP024", "UP025", "UP028", "UP030", "UP031", "UP032", "UP034", "UP035",
    "UP037", "UP039", "UP040", "UP045", "UP046", "UP047", "SIM101", "SIM102", "SIM103", "SIM105", "SIM108", "SIM109", "SIM110", "SIM114", "SIM117", "SIM118",
    "SIM201", "SIM202", "SIM208", "SIM210", "SIM211", "SIM212", "SIM220", "SIM221", "SIM222", "SIM223", "SIM300", "SIM401", "SIM910", "C4", "PLR1714", "PLR1722",
    "PLR1730", "PLR2044", "PLR5501", "RET501", "RET502", "RET503", "RET504", "RET505", "RET506", "RET507", "RET508", "PERF401", "PERF402", "PERF403", "PTH", "FLY002",
    "FURB105", "FURB116", "FURB129", "FURB136", "FURB161", "FURB163", "FURB166", "FURB167", "FURB168", "FURB169", "FURB177", "FURB181", "FURB188", "PIE790",
    "PIE800", "PIE804", "PIE807", "PIE808", "PIE810", "PT006", "PT007", "PT009", "PT018", "PT027", "RUF005", "RUF010", "RUF015", "RUF017", "RUF057", "B007", "B009",
    "B010", "B011", "E703", "E711", "E712", "E731", "ISC003", "TRY201", "TRY400", "G004", "G201", "DTZ011",
];

/// Reported by ty with more knowledge, so not twice.
const TY_KNOWS: &[Rule] = &[Rule::UndefinedName, Rule::UndefinedLocal, Rule::UndefinedExport];

fn rules_for(path: &Path) -> Arc<Rules> {
    let folder = path.parent().unwrap_or(path).to_path_buf();
    let mut all = FOLDERS.lock().unwrap();
    let all = all.get_or_insert_default();
    if let Some(r) = all.get(&folder) {
        return r.clone();
    }
    let own = find_settings_toml(&folder)
        .ok()
        .flatten()
        .and_then(|file| resolve_root_settings(&file, &AsIs, ConfigurationOrigin::Ancestor).ok());
    let settings = match own {
        Some(project) => project.settings,
        None => {
            let mut settings = Configuration { target_version: find_fallback_target_version(&folder).map(Into::into), ..Configuration::default() }
                .into_settings(&folder)
                .unwrap_or_else(|_| Configuration::default().into_settings(&folder).expect("the defaults are valid"));
            let mut table = RuleTable::empty();
            for rule in MISTAKES.iter().filter_map(|s| RuleSelector::from_str(s).ok()).flat_map(|s| s.rules(&PreviewOptions::default()).collect::<Vec<_>>()) {
                table.enable(rule, true);
            }
            settings.linter.rules = table;
            follow_black(&folder, &mut settings);
            settings
        }
    };
    let rules = Arc::new(Rules { settings, written: written(&folder) });
    all.insert(folder, rules.clone());
    rules
}

/// Ruff formats as Black does, so a project that uses Black only has other options to follow.
fn follow_black(folder: &Path, settings: &mut Settings) {
    let Some(text) = folder.ancestors().find_map(|f| std::fs::read_to_string(f.join("pyproject.toml")).ok()) else { return };
    let Ok(config) = text.parse::<toml::Table>() else { return };
    let Some(black) = config.get("tool").and_then(|t| t.get("black")) else { return };
    let width = black.get("line-length").and_then(toml::Value::as_integer).and_then(|n| LineLength::try_from(u16::try_from(n).ok()?).ok());
    if let Some(width) = width {
        settings.formatter.line_width = std::num::NonZeroU16::from(width).into();
        settings.linter.line_length = width;
    }
    if black.get("skip-string-normalization").and_then(toml::Value::as_bool) == Some(true) {
        settings.formatter.quote_style = ruff_python_formatter::QuoteStyle::Preserve;
    }
    if black.get("skip-magic-trailing-comma").and_then(toml::Value::as_bool) == Some(true) {
        settings.formatter.magic_trailing_comma = ruff_python_formatter::MagicTrailingComma::Ignore;
    }
}

fn source_type(path: &Path) -> PySourceType {
    match SourceType::from(path) {
        SourceType::Python(t) => t,
        _ => PySourceType::Python,
    }
}

/// What Ruff finds in a file, with the project's rules.
pub fn check(db: &dyn ruff_db::Db, file: File) -> Vec<Diagnostic> {
    match text::disk_path(db, file) {
        Some(path) => check_source(path.as_std_path(), &source_kind(db, file), None),
        None => vec![],
    }
}

/// Why Ruff can't use a file with settings that can be read.
pub fn refused(path: &Path) -> Option<String> {
    let folder = path.parent()?;
    if find_settings_toml(folder).ok().flatten()? != path {
        return None;
    }
    resolve_root_settings(path, &AsIs, ConfigurationOrigin::Ancestor).err().map(|e| if e.root_cause().is::<std::io::Error>() { format!("{e:#}") } else { e.root_cause().to_string() })
}

/// What is wrong with `pyproject.toml` by the rules for packages.
pub fn check_settings(path: &Path, code: &str) -> Vec<Diagnostic> {
    let mut linter = rules_for(path).settings.linter.clone();
    linter.rules = RuleTable::empty();
    linter.rules.enable(Rule::InvalidPyprojectToml, true);
    ruff_linter::toml::lint_toml(path, code, &linter, ruff_python_ast::TomlSourceType::Pyproject)
}

fn source_kind(db: &dyn ruff_db::Db, file: File) -> SourceKind {
    let source = source_text(db, file);
    match source.as_notebook() {
        Some(n) => SourceKind::ipy_notebook(n.clone()),
        None => SourceKind::Python { code: source.as_str().to_string(), is_stub: file.is_stub(db) },
    }
}

/// `only` stands in for the project's rules.
fn check_source(path: &Path, kind: &SourceKind, only: Option<&[Rule]>) -> Vec<Diagnostic> {
    let rules = rules_for(path);
    let mut linter = std::borrow::Cow::Borrowed(&rules.settings.linter);
    if let Some(only) = only {
        let mut table = RuleTable::empty();
        only.iter().for_each(|r| table.enable(*r, true));
        linter.to_mut().rules = table;
    } else if TY_KNOWS.iter().any(|r| linter.rules.enabled(*r)) {
        TY_KNOWS.iter().for_each(|r| linter.to_mut().rules.disable(*r));
    }
    let excluded = ruff_workspace::resolver::match_any_exclusion(
        path,
        &rules.settings.file_resolver,
        Some(&linter.exclude),
        None,
    );
    if excluded.is_some() && only.is_none() {
        return vec![];
    }
    let ty = source_type(path);
    let version = linter.resolve_target_version(path);
    let parsed = parse_unchecked_source(kind, ty, version.parser_version());
    let locator = Locator::new(kind.source_code());
    let stylist = Stylist::from_tokens(parsed.tokens(), locator.contents());
    let indexer = Indexer::from_tokens(parsed.tokens(), locator.contents());
    let directives = extract_directives(parsed.tokens(), Flags::all(), &locator, &indexer);
    let suppressions = Suppressions::from_tokens(locator.contents(), parsed.tokens(), &indexer, &linter);
    let package = package_of(path, &linter);
    let mut found = check_path(
        path, package, &locator, &stylist, &indexer, &directives, &linter, flags::Noqa::Enabled, kind, ty, &parsed, version, &suppressions,
    );
    // ty tells these too.
    found.retain(|d| !d.is_invalid_syntax());
    found
}

/// Other ways to write the code of these lines that Ruff knows. Those of rules that the project uses
/// are not among them: they come with what `check` reports.
pub fn rewrites(db: &dyn ruff_db::Db, file: File, range: TextRange) -> Vec<Diagnostic> {
    let Some(path) = text::disk_path(db, file).map(SystemPath::as_std_path) else { return vec![] };
    let source = source_text(db, file);
    let code = source.as_str();
    let start = code[..range.start().to_usize()].rfind('\n').map_or(0, |i| i + 1);
    let end = code[range.end().to_usize()..].find('\n').map_or(code.len(), |i| range.end().to_usize() + i);
    let lines = TextRange::new(text::size(start), text::size(end));
    let used = &rules_for(path).settings.linter.rules;
    let all = REWRITES.iter().filter_map(|s| RuleSelector::from_str(s).ok()).flat_map(|s| s.rules(&PreviewOptions::default()).collect::<Vec<_>>());
    let rules: Vec<Rule> = all.filter(|r| !used.enabled(*r)).collect();
    let mut found = check_source(path, &source_kind(db, file), Some(&rules));
    // What begins here, or is selected as a whole.
    found.retain(|d| d.fix().is_some() && d.range().is_some_and(|r| lines.contains(r.start()) || r.contains_range(lines) && r.start() == lines.start()));
    found
}

/// Edits that remove unused imports and put the others in order.
pub fn organize_imports(db: &dyn ruff_db::Db, file: File) -> Option<serde_json::Value> {
    let path = text::disk_path(db, file)?.as_std_path();
    let mut linter = rules_for(path).settings.linter.clone();
    linter.rules = RuleTable::empty();
    // What a package imports is what it offers.
    if !path.ends_with("__init__.py") {
        linter.rules.enable(Rule::UnusedImport, true);
    }
    linter.rules.enable(Rule::UnsortedImports, true);
    let kind = source_kind(db, file);
    let package = package_of(path, &linter);
    let fixed = lint_fix(path, package, flags::Noqa::Enabled, UnsafeFixes::Disabled, &linter, &kind, source_type(path)).ok()?;
    match fixed.transformed.as_ref() {
        SourceKind::Python { code, .. } => Some(text::replace_all(db, file, code)),
        SourceKind::IpyNotebook(n) => {
            let old: Vec<TextRange> = source_text(db, file).as_notebook()?.cell_offsets().ranges().collect();
            let new = n.cell_offsets().ranges().map(|c| n.source_code()[c].to_string());
            Some(text::replace_cells(db, file, &old.into_iter().zip(new).collect::<Vec<_>>()))
        }
        _ => None,
    }
}

/// The text with its imports in the project's order.
pub fn sort_imports(path: &Path, code: String) -> String {
    // The imports of a notebook stand in more than one cell.
    if source_type(path).is_ipynb() {
        return code;
    }
    let mut linter = rules_for(path).settings.linter.clone();
    linter.rules = RuleTable::empty();
    linter.rules.enable(Rule::UnsortedImports, true);
    let package = package_of(path, &linter);
    let kind = SourceKind::Python { code, is_stub: false };
    match lint_fix(path, package, flags::Noqa::Enabled, UnsafeFixes::Disabled, &linter, &kind, source_type(path)).map(|f| f.transformed.into_owned()) {
        Ok(SourceKind::Python { code, .. }) => code,
        _ => kind.source_code().to_string(),
    }
}

fn package_of<'a>(path: &'a Path, linter: &LinterSettings) -> Option<PackageRoot<'a>> {
    path.parent().and_then(|p| detect_package_root(p, &linter.namespace_packages)).map(PackageRoot::root)
}

/// Edits that give the file the project's style. An error where it can't be read.
pub fn format(db: &dyn ruff_db::Db, file: File) -> Result<serde_json::Value, String> {
    let path = text::disk_path(db, file).ok_or("not a file on the disk")?.as_std_path();
    let source = source_text(db, file);
    let options = rules_for(path).settings.formatter.to_format_options(source_type(path), source.as_str(), Some(path));
    let formatted = |code: &str| ruff_python_formatter::format_module_source(code, options.clone()).map(|p| p.into_code()).map_err(|e| e.to_string());
    match source.as_notebook() {
        Some(n) => {
            let cells: Vec<TextRange> = n.cell_offsets().ranges().collect();
            let new: Vec<(TextRange, String)> = cells.into_iter().map(|c| Ok((c, formatted(&source.as_str()[c])?))).collect::<Result<_, String>>()?;
            Ok(text::replace_cells(db, file, &new))
        }
        None => Ok(text::replace_all(db, file, &formatted(source.as_str())?)),
    }
}

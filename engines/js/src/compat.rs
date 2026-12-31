//! Projects written for an older TypeScript than the engine's. TypeScript 7 no longer reads
//! `baseUrl`, and 6 changed what holds for options a project leaves out. A tsconfig.json is handed
//! to tsrs as the project's own TypeScript understands it, with every old position unchanged.

use crate::uncovered::Added;
use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, ObjectExpression, ObjectPropertyKind};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::SystemTime;
use tsrs_core::arena::Region;
use tsrs_core::{CompilerOptions, JsxEmit, ModuleKind, ModuleResolutionKind, ScriptTarget};
use tsrs_tsoptions::ParseConfigHost;
use tsrs_vfs::{Entries, FS, FileInfo};

macro_rules! forward_changes {
    () => {
        fn use_case_sensitive_file_names(&self) -> bool {
            self.0.use_case_sensitive_file_names()
        }
        fn write_file(&self, path: &str, data: &str) -> Result<(), String> {
            self.0.write_file(path, data)
        }
        fn append_file(&self, path: &str, data: &str) -> Result<(), String> {
            self.0.append_file(path, data)
        }
        fn remove(&self, path: &str) -> Result<(), String> {
            self.0.remove(path)
        }
        fn chtimes(&self, path: &str, accessed: SystemTime, modified: SystemTime) -> Result<(), String> {
            self.0.chtimes(path, accessed, modified)
        }
    };
}

/// Everything but the two methods that differ.
macro_rules! forward {
    () => {
        forward_changes!();
        fn file_exists(&self, path: &str) -> bool {
            self.0.file_exists(path)
        }
        fn directory_exists(&self, path: &str) -> bool {
            self.0.directory_exists(path)
        }
        fn stat(&self, path: &str) -> Option<FileInfo> {
            self.0.stat(path)
        }
        fn realpath(&self, path: &str) -> String {
            self.0.realpath(path)
        }
    };
}

pub(crate) use forward_changes;

pub struct Configs(pub Arc<dyn FS>);

impl FS for Configs {
    forward!();

    fn read_file(&self, path: &str) -> Option<String> {
        let text = self.0.read_file(path)?;
        Some(if is_config(path) { translated(&self.0, path, &text).unwrap_or(text) } else { text })
    }

    fn get_accessible_entries(&self, path: &str) -> Entries {
        self.0.get_accessible_entries(path)
    }
}

/// For reading options alone, which needs no list of the project's files.
struct WithoutFolders(Arc<dyn FS>);

impl FS for WithoutFolders {
    forward!();

    fn read_file(&self, path: &str) -> Option<String> {
        self.0.read_file(path)
    }

    fn get_accessible_entries(&self, _: &str) -> Entries {
        Entries::default()
    }
}

struct Host {
    fs: WithoutFolders,
    dir: String,
}

impl ParseConfigHost for Host {
    fn fs(&self) -> &dyn FS {
        &self.fs
    }

    fn get_current_directory(&self) -> &str {
        &self.dir
    }
}

static ADDED: RwLock<Added> = RwLock::new(Added { texts: BTreeMap::new(), references: BTreeMap::new() });

/// Changes the configs that are on no disk, and gives those of before.
pub fn replace(added: Added) -> Added {
    std::mem::replace(&mut *ADDED.write().unwrap(), added)
}

/// With the configs that are on no disk.
pub struct WithAdded(pub Arc<dyn FS>);

impl FS for WithAdded {
    forward_changes!();

    fn directory_exists(&self, path: &str) -> bool {
        self.0.directory_exists(path)
    }
    fn stat(&self, path: &str) -> Option<FileInfo> {
        self.0.stat(path)
    }
    fn realpath(&self, path: &str) -> String {
        self.0.realpath(path)
    }
    fn get_accessible_entries(&self, path: &str) -> Entries {
        self.0.get_accessible_entries(path)
    }

    fn file_exists(&self, path: &str) -> bool {
        let key = path.replace('\\', "/");
        self.0.file_exists(path) || is_config(&key) && ADDED.read().unwrap().texts.contains_key(&key)
    }

    fn read_file(&self, path: &str) -> Option<String> {
        let key = path.replace('\\', "/");
        if !is_config(&key) {
            return self.0.read_file(path);
        }
        let added = ADDED.read().unwrap();
        if let Some(t) = added.texts.get(&key) {
            return Some(t.clone());
        }
        let text = self.0.read_file(path)?;
        Some(added.references.get(&key).and_then(|r| with_references(&text, r)).unwrap_or(text))
    }
}

fn is_config(path: &str) -> bool {
    let norm = path.replace('\\', "/");
    let name = norm.rsplit('/').next().unwrap_or(&norm);
    name.ends_with(".json") && (name.starts_with("tsconfig") || name.starts_with("jsconfig")) && !norm.contains("/node_modules/")
}

fn translated(fs: &Arc<dyn FS>, path: &str, text: &str) -> Option<String> {
    let dir = Path::new(path).parent()?;
    let dir_slash = crate::platform::slash(dir);
    let path_slash = path.replace('\\', "/");
    // Everything the parser allocates is freed with the region.
    let region = Region::new(64 << 10);
    let _scope = region.enter();
    let host = Host { fs: WithoutFolders(fs.clone()), dir: dir_slash.clone() };
    let (parsed, errors) = tsrs_tsoptions::get_parsed_command_line_of_config_file(&path_slash, None, None, &host, None);
    let parsed = parsed?;
    let lost = text.contains("\"extends\"") && errors.iter().chain(&parsed.errors).any(|d| BASE_IS_MISSING.contains(&d.code()));
    let options = parsed.parsed_config.compiler_options?;
    let mut set = if lost { unknown_base(dir, &options) } else { settings(dir, &options, version(dir)) };
    let extra_paths = crate::pnp::deno_paths(dir).or_else(|| {
        crate::flow::config::for_path(dir, &crate::flow::root()).map(|c| c.ts_paths()).filter(|m| !m.is_empty())
    });
    if let Some(more) = extra_paths {
        let own = options.paths.iter().flat_map(|p| p.iter());
        let base = options.get_paths_base_path(&dir_slash);
        let absolute = |t: &String| if t.starts_with('/') || crate::platform::has_drive_prefix(t) { t.clone() } else { format!("{}/{t}", base.trim_end_matches('/')) };
        let own = own.map(|(k, to)| (k.clone(), to.iter().flatten().map(absolute).collect()));
        let mut paths: Map<String, Value> = more.into_iter().chain(own).collect();
        if let Some(Value::Object(new)) = set.remove("paths") {
            paths.extend(new);
        }
        set.insert("paths".into(), paths.into());
    }
    if text.contains("\"extends\"") && !set.contains_key("resolvePackageJsonExports") && options.resolve_package_json_exports.is_unknown() {
        // The one it extends may have got `false` here.
        set.insert("resolvePackageJsonExports".into(), true.into());
    }
    if set.is_empty() { None } else { with_settings(text, &set) }
}

static NODE10: AtomicBool = AtomicBool::new(false);

/// Whether a config of the project has the old way to find modules.
pub fn has_node10() -> bool {
    NODE10.load(Ordering::Relaxed)
}

/// "File not found", as said of what a config extends.
pub const BASE_IS_MISSING: [i32; 2] = [5083, 6053];

/// The options to write into a config that extends one which isn't there, mostly in a package that
/// isn't installed. What the config does not say itself is as it causes the fewest errors.
fn unknown_base(dir: &Path, options: &CompilerOptions) -> Map<String, Value> {
    let mut set = Map::new();
    let mut unless = |known: bool, name: &str, value: Value| {
        if !known {
            set.insert(name.to_owned(), value);
        }
    };
    unless(!options.strict.is_unknown(), "strict", false.into());
    unless(!options.strict.is_unknown() || !options.strict_null_checks.is_unknown(), "strictNullChecks", true.into());
    unless(options.types.is_some(), "types", json!(["*"]));
    unless(options.jsx != JsxEmit::NONE, "jsx", "preserve".into());
    unless(!options.allow_importing_ts_extensions.is_unknown(), "allowImportingTsExtensions", true.into());
    unless(!options.root_dir.is_empty() || options.composite.is_true(), "rootDir", crate::platform::root_dir(dir).into());
    set
}

/// The options to write into a config whose own and inherited ones are `options`.
fn settings(dir: &Path, options: &CompilerOptions, typescript: Option<u32>) -> Map<String, Value> {
    let mut set = Map::new();
    if !options.base_url.is_empty() {
        let absolute = |t: &String| if t.starts_with('/') || crate::platform::has_drive_prefix(t) { t.clone() } else { format!("{}/{t}", options.base_url.trim_end_matches('/')) };
        let own = options.paths.iter().flat_map(|p| p.iter());
        let mut paths: Map<String, Value> = own.map(|(k, to)| (k.clone(), to.iter().flatten().map(absolute).collect())).collect();
        paths.entry("*").or_insert_with(|| json!([absolute(&"*".to_owned())]));
        set.insert("baseUrl".into(), Value::Null);
        set.insert("paths".into(), paths.into());
    }
    let old = typescript.is_some_and(|v| v < 6);
    let commonjs = options.module == ModuleKind::COMMON_JS
        || old && options.module == ModuleKind::NONE && matches!(options.target, ScriptTarget::NONE | ScriptTarget::ES5);
    // What `"moduleResolution": "node"` meant: package.json's `exports` is not read.
    let node10 = options.module_resolution == ModuleResolutionKind::NODE10
        || old && commonjs && options.module_resolution == ModuleResolutionKind::UNKNOWN;
    if node10 && options.resolve_package_json_exports.is_unknown() {
        set.insert("resolvePackageJsonExports".into(), false.into());
        NODE10.store(true, Ordering::Relaxed);
    }
    if old {
        // Also what is already so: a config that extends two others gets it from the right one.
        set.insert("strict".into(), options.strict.is_true().into());
        set.insert("noUncheckedSideEffectImports".into(), options.no_unchecked_side_effect_imports.is_true().into());
        set.insert("types".into(), options.types.as_ref().map_or_else(|| json!(["*"]), |t| json!(t)));
        if options.root_dir.is_empty() && !options.composite.is_true() {
            // It was the folder that all files have in common.
            set.insert("rootDir".into(), crate::platform::root_dir(dir).into());
        }
        if commonjs {
            set.insert("module".into(), "commonjs".into());
        }
        if options.target == ScriptTarget::NONE && options.use_define_for_class_fields.is_unknown() {
            set.insert("useDefineForClassFields".into(), false.into());
        }
    }
    set
}

/// The major version of the TypeScript that a project in `dir` uses.
pub fn version(dir: &Path) -> Option<u32> {
    release(dir).map(|(major, _)| major)
}

/// The version with its second number. That is the highest where only a range is known.
pub fn release(dir: &Path) -> Option<(u32, u32)> {
    let read = |p: &Path| serde_json::from_str::<Value>(&std::fs::read_to_string(p).ok()?).ok();
    let numbers = |v: &Value| {
        let mut all = v.as_str()?.trim_start_matches(|c: char| !c.is_ascii_digit()).split(|c: char| !c.is_ascii_digit()).map(str::parse::<u32>);
        Some((all.next()?.ok()?, all.next().and_then(Result::ok).unwrap_or(u32::MAX)))
    };
    dir.ancestors().find_map(|d| {
        let installed = crate::pnp::read(&d.join("node_modules/typescript/package.json")).and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|p| numbers(&p["version"]));
        installed.or_else(|| {
            let package = read(&d.join("package.json"))?;
            ["devDependencies", "dependencies", "peerDependencies"].iter().find_map(|k| numbers(&package[k]["typescript"])).map(|(major, _)| (major, u32::MAX))
        })
    })
}

/// Whether a problem is about types that the project's TypeScript did not have in its library.
/// `Map.keys()` gave an `IterableIterator` before 5.6, and `Uint8Array` had no type argument before 5.7.
pub fn is_of_a_newer_library(problem: &Value, file: &Path) -> bool {
    let message = problem["message"].as_str().unwrap_or("");
    let since = |names: &[&str], at: (u32, u32)| names.iter().any(|n| message.contains(n)) && release(file).is_some_and(|v| v < at);
    problem["severity"] == 1
        && (since(&["MapIterator<", "SetIterator<", "ArrayIterator<", "StringIterator<", "IteratorObject<", "BuiltinIteratorReturn"], (5, 6)) || since(&["ArrayBufferLike", "Array<ArrayBuffer>"], (5, 9)))
}

/// `text` with `set` at the end of its `compilerOptions`, where it wins over what is before it.
fn with_settings(text: &str, set: &Map<String, Value>) -> Option<String> {
    let set = Value::Object(set.clone()).to_string();
    edited(text, |config, _| match property(config, "compilerOptions") {
        Some(Expression::ObjectExpression(o)) => (o, set[1..set.len() - 1].to_owned()),
        _ => (config, format!("\"compilerOptions\":{set}")),
    })
}

/// `text` that references more configs.
fn with_references(text: &str, more: &[String]) -> Option<String> {
    let more: Vec<String> = more.iter().map(|path| json!({"path": path}).to_string()).collect();
    edited(text, |config, source| {
        let own = match property(config, "references") {
            Some(Expression::ArrayExpression(a)) if !a.elements.is_empty() => &source[a.span.start as usize + 1..a.span.end as usize - 1],
            _ => "",
        };
        (config, format!("\"references\":[{},{own}\n]", more.join(",")))
    })
}

fn property<'a, 'b>(object: &'b ObjectExpression<'a>, name: &str) -> Option<&'b Expression<'a>> {
    object.properties.iter().find_map(|p| match p {
        ObjectPropertyKind::ObjectProperty(p) if p.key.is_specific_static_name(name) => Some(&p.value),
        _ => None,
    })
}

/// `text` with new properties at the end of one of its objects, which `edit` chooses.
fn edited(text: &str, edit: impl for<'a, 'b> Fn(&'b ObjectExpression<'a>, &str) -> (&'b ObjectExpression<'a>, String)) -> Option<String> {
    let allocator = Allocator::default();
    let bom = if text.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    let source = &text[bom..];
    let config = Parser::new(&allocator, source, SourceType::mjs()).parse_expression().ok()?;
    let Expression::ObjectExpression(config) = &config else { return None };
    let (object, new) = edit(config, source);
    let end = bom + object.span.end as usize - 1;
    // On a line of its own, since the last one can be a comment.
    let comma = if needs_comma(source, object) { "," } else { "" };
    Some(format!("{}\n{comma}{new}{}", &text[..end], &text[end..]))
}

fn needs_comma(source: &str, object: &ObjectExpression) -> bool {
    let Some(last) = object.properties.last() else { return false };
    let mut rest = &source[last.span().end as usize..object.span.end as usize - 1];
    loop {
        rest = rest.trim_start();
        let after = |mark: &str| rest.find(mark).map_or("", |i| &rest[i + mark.len()..]);
        rest = match rest {
            r if r.starts_with("//") => after("\n"),
            r if r.starts_with("/*") => after("*/"),
            r => return !r.starts_with(','),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_go_to_the_end_of_the_options() {
        let set = Map::from_iter([("strict".to_owned(), json!(false))]);
        let with = |t: &str| with_settings(t, &set).unwrap();
        assert_eq!(with(r#"{"compilerOptions": {}, "a": 1}"#), "{\"compilerOptions\": {\n\"strict\":false}, \"a\": 1}");
        assert_eq!(with(r#"{"compilerOptions": {"b": 1}}"#), "{\"compilerOptions\": {\"b\": 1\n,\"strict\":false}}");
        assert_eq!(with("{\"compilerOptions\": {\"b\": 1, // c,\n}}"), "{\"compilerOptions\": {\"b\": 1, // c,\n\n\"strict\":false}}");
        assert_eq!(with("{\"compilerOptions\": {\"b\": 1 // c,\n}}"), "{\"compilerOptions\": {\"b\": 1 // c,\n\n,\"strict\":false}}");
        assert_eq!(with("// a\n{\"include\": [\"b\"]}"), "// a\n{\"include\": [\"b\"]\n,\"compilerOptions\":{\"strict\":false}}");
        assert!(with_settings("{", &set).is_none());
        let more = ["/a.json".to_owned()];
        assert_eq!(with_references(r#"{"references": [{"path": "b"},]}"#, &more).unwrap(), "{\"references\": [{\"path\": \"b\"},]\n,\"references\":[{\"path\":\"/a.json\"},{\"path\": \"b\"},\n]}");
    }
}

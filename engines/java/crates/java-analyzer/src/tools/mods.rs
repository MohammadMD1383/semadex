//! semadex: errors in the metadata of Minecraft mods, which nothing reports before the game starts:
//! Fabric's, Quilt's, Forge's and NeoForge's, and the mixin configurations they name.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::versions::{Range, Version};
use super::{Answer, Archive, Args, Tools};

const USAGE: &str = "check-mods [--libraries] [--jar JAR]... [--in LIBRARY]...; without options the project's own files";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Fabric,
    Quilt,
    Forge,
    NeoForge,
    Mixins,
}

const PLACES: [(&str, Kind); 4] = [
    ("fabric.mod.json", Kind::Fabric),
    ("quilt.mod.json", Kind::Quilt),
    ("META-INF/mods.toml", Kind::Forge),
    ("META-INF/neoforge.mods.toml", Kind::NeoForge),
];

/// What the game and the loaders bring themselves.
const BUILT_IN: [&str; 9] = [
    "minecraft",
    "java",
    "fabricloader",
    "fabric-loader",
    "quilt_loader",
    "quilt-loader",
    "forge",
    "neoforge",
    "fml",
];

/// Something with metadata: a jar, a jar inside a jar, or the resources of a source set.
#[derive(Default)]
struct Mod {
    /// For the answer: the archive, or the folder in the project.
    name: String,
    folder: Option<PathBuf>,
    files: HashSet<String>,
    texts: Vec<(Kind, String, Vec<u8>)>,
    version: Option<String>,
}

/// Everything that is there.
#[derive(Default)]
struct World {
    classes: HashSet<String>,
    /// The ids of mods, with the versions that say one.
    mods: BTreeMap<String, BTreeSet<String>>,
    /// The files in every folder of resources of the project: the build can bring those of a
    /// client source set, or of a common module, into one jar.
    resources: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Finding {
    error: bool,
    message: String,
}

fn error(message: String) -> Finding {
    Finding {
        error: true,
        message,
    }
}

fn warning(message: String) -> Finding {
    Finding {
        error: false,
        message,
    }
}

pub fn run(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let mut args = Args::new(args, USAGE);
    let libraries = args.flag("--libraries");
    let named = !args.values_left("--jar").is_empty();
    let archives = cx.archives(&mut args);
    args.done(0, 0)?;
    let archives = match archives {
        Err(e) if named || libraries => return Err(e),
        // A project can have a mod and no library at all.
        other => other.unwrap_or_default(),
    };
    let mut world = World::default();
    let mut checked: Vec<Mod> = Vec::new();
    for a in &archives {
        let all = open(a, &mut world);
        if named || libraries {
            checked.extend(all.into_iter().filter(|m| !m.texts.is_empty()));
        }
    }
    let own = own_mods(cx.cwd, &mut world);
    if !named && !libraries {
        checked = own;
    }
    let mut lines = Vec::new();
    let mut items = Vec::new();
    let (mut errors, mut warnings) = (0, 0);
    for m in &checked {
        for (kind, file, bytes) in &m.texts {
            let found = check(*kind, bytes, m, &world);
            let place = match &m.folder {
                Some(folder) => folder.join(file).display().to_string(),
                None => format!("{}!/{file}", m.name),
            };
            if found.is_empty() {
                lines.push(format!("{place}: ok"));
            }
            for f in found {
                let severity = if f.error { "error" } else { "warning" };
                *(if f.error { &mut errors } else { &mut warnings }) += 1;
                lines.push(format!("{place}: {severity}: {}", f.message));
                items.push(json!({ "file": place, "severity": severity, "message": f.message }));
            }
        }
    }
    let ok = errors == 0 && !checked.is_empty();
    let text = match checked.is_empty() {
        true => {
            "no mod metadata: no fabric.mod.json, quilt.mod.json, mods.toml or neoforge.mods.toml"
                .to_owned()
        }
        false => format!("{}\n{errors} errors, {warnings} warnings", lines.join("\n")),
    };
    let data = json!({ "items": items, "errors": errors, "warnings": warnings });
    Ok(Answer { ok, text, data })
}

/// A root-level `*.json` with `mixin` in its name that isn't a table of names.
fn is_mixins(file: &str) -> bool {
    let lower = file.to_lowercase();
    !file.contains('/')
        && lower.ends_with(".json")
        && lower.contains("mixin")
        && !lower.ends_with("refmap.json")
}

/// A jar and the jars inside of it.
fn open(archive: &Archive, world: &mut World) -> Vec<Mod> {
    let mut out = Vec::new();
    let Ok(file) = std::fs::File::open(&archive.path) else {
        return out;
    };
    if archive.path.is_file() {
        read_jar(
            archive.name(),
            std::io::BufReader::new(file),
            world,
            &mut out,
        );
    }
    out
}

fn read_jar(name: String, from: impl Read + std::io::Seek, world: &mut World, out: &mut Vec<Mod>) {
    let Ok(mut zip) = zip::ZipArchive::new(from) else {
        return;
    };
    let mut m = Mod {
        name,
        ..Mod::default()
    };
    let mut nested = Vec::new();
    for file in zip.file_names() {
        if let Some(class) = file.strip_suffix(".class") {
            world.classes.insert(class.replace('/', "."));
        } else {
            m.files.insert(file.to_owned());
            if file.ends_with(".jar") {
                nested.push(file.to_owned());
            }
        }
    }
    let mut read = |file: &str| {
        let mut bytes = Vec::new();
        zip.by_name(file).ok()?.read_to_end(&mut bytes).ok()?;
        Some(bytes)
    };
    let manifest = read("META-INF/MANIFEST.MF").unwrap_or_default();
    let manifest = String::from_utf8_lossy(&manifest);
    let version = manifest
        .lines()
        .find_map(|l| l.strip_prefix("Implementation-Version: "));
    m.version = version.map(|v| v.trim().to_owned());
    m.load(&mut read);
    m.declare(world);
    let inner: Vec<_> = nested.iter().filter_map(|n| Some((n, read(n)?))).collect();
    let name = m.name.clone();
    out.push(m);
    for (file, bytes) in inner {
        read_jar(
            format!("{name}!/{file}"),
            std::io::Cursor::new(bytes),
            world,
            out,
        );
    }
}

impl Mod {
    fn load(&mut self, read: &mut dyn FnMut(&str) -> Option<Vec<u8>>) {
        for (file, kind) in PLACES {
            if self.files.contains(file) {
                let bytes = read(file).unwrap_or_default();
                self.texts.push((kind, file.to_owned(), bytes));
            }
        }
        // A client source set has mixins and leaves the metadata to the main one.
        if self.texts.is_empty() && self.folder.is_none() {
            return;
        }
        let mut configs: BTreeSet<String> = self
            .files
            .iter()
            .filter(|f| is_mixins(f))
            .cloned()
            .collect();
        for (kind, _, bytes) in &self.texts {
            let named = parse(*kind, bytes)
                .map(|v| mixin_configs(*kind, &v))
                .unwrap_or_default();
            configs.extend(named.into_iter().filter(|c| self.files.contains(c)));
        }
        for file in configs {
            let bytes = read(&file).unwrap_or_default();
            self.texts.push((Kind::Mixins, file, bytes));
        }
    }

    /// Tells the others its ids and versions.
    fn declare(&self, world: &mut World) {
        let mut add = |id: Option<&Value>, version: Option<&Value>| {
            let Some(id) = id.and_then(Value::as_str) else {
                return;
            };
            let known = world.mods.entry(id.to_owned()).or_default();
            let version = version.and_then(Value::as_str).unwrap_or("");
            // Filled in by the build.
            if version.contains("${file.jarVersion}") {
                known.extend(self.version.clone());
            } else if !version.is_empty() && !version.contains("${") {
                known.insert(version.to_owned());
            }
        };
        for (kind, _, bytes) in &self.texts {
            let Ok(v) = parse(*kind, bytes) else { continue };
            let head = match kind {
                Kind::Fabric => &v,
                Kind::Quilt => &v["quilt_loader"],
                Kind::Mixins => continue,
                Kind::Forge | Kind::NeoForge => {
                    for m in list(&v["mods"]) {
                        add(m.get("modId"), m.get("version"));
                    }
                    continue;
                }
            };
            add(head.get("id"), head.get("version"));
            for p in list(&head["provides"]) {
                match p {
                    Value::String(_) => add(Some(p), head.get("version")),
                    _ => add(p.get("id"), p.get("version").or(head.get("version"))),
                }
            }
        }
    }
}

/// The folders of resources in the project, and the names of the classes in its sources.
fn own_mods(root: &Path, world: &mut World) -> Vec<Mod> {
    let mut out = Vec::new();
    let mut folders = vec![root.to_owned()];
    let mut metadata = Vec::new();
    while let Some(folder) = folders.pop() {
        for e in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let (path, name) = (e.path(), e.file_name());
            let name = name.to_string_lossy();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                let skip = ["build", "target", "out", "run", "node_modules"];
                if !name.starts_with('.') && !skip.contains(&&*name) {
                    if name == "resources" {
                        metadata.push(path.clone());
                    }
                    folders.push(path);
                }
            } else if name.ends_with(".java") || name.ends_with(".kt") {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                world.classes.extend(classes_in(&text));
            } else if let Some((place, _)) = PLACES.iter().find(|(p, _)| path.ends_with(p)) {
                let up = place.matches('/').count() + 1;
                metadata.extend(path.ancestors().nth(up).map(Path::to_owned));
            }
        }
    }
    metadata.sort();
    metadata.dedup();
    for folder in metadata {
        let mut m = Mod {
            name: folder.display().to_string(),
            folder: Some(folder.strip_prefix(root).unwrap_or(&folder).to_owned()),
            ..Mod::default()
        };
        let mut below = vec![folder.clone()];
        while let Some(d) = below.pop() {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                let path = e.path();
                match e.file_type().is_ok_and(|t| t.is_dir()) {
                    true => below.push(path),
                    false => {
                        let inner = path.strip_prefix(&folder).unwrap_or(&path);
                        m.files.insert(inner.to_string_lossy().replace('\\', "/"));
                    }
                }
            }
        }
        m.load(&mut |file| std::fs::read(folder.join(file)).ok());
        m.declare(world);
        world.resources.extend(m.files.iter().cloned());
        if !m.texts.is_empty() {
            out.push(m);
        }
    }
    out
}

/// The classes that a source file declares, nested ones as if they stood alone too.
fn classes_in(text: &str) -> Vec<String> {
    let package = text.lines().find_map(|l| l.trim().strip_prefix("package "));
    let package = package.map(|p| p.split(';').next().unwrap_or(p).trim());
    let words: Vec<&str> = text
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    let declares = |w: &str| matches!(w, "class" | "interface" | "object" | "enum" | "record");
    let names = words
        .windows(2)
        .filter(|w| declares(w[0]) && !declares(w[1]))
        .map(|w| w[1]);
    let qualified = |n: &str| package.map_or(n.to_owned(), |p| format!("{p}.{n}"));
    names.map(qualified).collect()
}

fn parse(kind: Kind, bytes: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "is not text".to_owned())?;
    match kind {
        Kind::Forge | Kind::NeoForge => {
            let table: toml::Table = text
                .parse()
                .map_err(|e: toml::de::Error| e.message().to_owned())?;
            serde_json::to_value(table).map_err(|e| e.to_string())
        }
        _ => serde_json::from_str(text).map_err(|e| e.to_string()),
    }
}

fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

/// A name, or an object that has it.
fn text_or<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.as_str().or_else(|| v.get(key)?.as_str())
}

fn mixin_configs(kind: Kind, v: &Value) -> Vec<String> {
    let found: Vec<&str> = match kind {
        Kind::Fabric => list(&v["mixins"])
            .filter_map(|m| text_or(m, "config"))
            .collect(),
        Kind::Quilt => match &v["mixin"] {
            Value::String(s) => vec![s],
            other => list(other).filter_map(Value::as_str).collect(),
        },
        Kind::Forge | Kind::NeoForge => list(&v["mixins"])
            .filter_map(|m| m.get("config")?.as_str())
            .collect(),
        Kind::Mixins => Vec::new(),
    };
    found.into_iter().map(str::to_owned).collect()
}

struct Checker<'a> {
    this: &'a Mod,
    world: &'a World,
    out: Vec<Finding>,
}

fn check(kind: Kind, bytes: &[u8], this: &Mod, world: &World) -> Vec<Finding> {
    let v = match parse(kind, bytes) {
        Ok(v) if v.is_object() => v,
        Ok(_) => return vec![error("the file has to be an object".to_owned())],
        Err(e) => return vec![error(format!("cannot be read: {e}"))],
    };
    let out = Vec::new();
    let mut c = Checker { this, world, out };
    match kind {
        Kind::Fabric => c.fabric(&v),
        Kind::Quilt => c.quilt(&v),
        Kind::Forge | Kind::NeoForge => c.forge(&v, kind == Kind::NeoForge),
        Kind::Mixins => c.mixins(&v),
    }
    for config in mixin_configs(kind, &v) {
        c.file("mixin configuration", &config);
    }
    c.out
}

impl Checker<'_> {
    fn text<'v>(&mut self, v: &'v Value, field: &str, shown: &str) -> Option<&'v str> {
        match &v[field] {
            Value::Null => self.out.push(error(format!("`{shown}` is missing"))),
            Value::String(s) if s.trim().is_empty() => {
                self.out.push(error(format!("`{shown}` is empty")))
            }
            Value::String(s) => return Some(s),
            _ => self.out.push(error(format!("`{shown}` has to be text"))),
        }
        None
    }

    fn id(&mut self, id: Option<&str>, dashes: bool) {
        let Some(id) = id.filter(|id| !id.contains("${")) else {
            return;
        };
        let part = |c: char| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || (dashes && c == '-')
        };
        let good = (2..=64).contains(&id.len())
            && id.starts_with(|c: char| c.is_ascii_lowercase())
            && id.chars().all(part);
        if !good {
            let more = if dashes { ", - or _" } else { " or _" };
            self.out.push(error(format!(
                "the id `{id}` has to be 2 to 64 of a-z, 0-9{more}, a letter first"
            )));
        }
    }

    fn version_field(&mut self, v: &Value, field: &str) {
        match &v[field] {
            Value::Null => self.out.push(error(format!("`{field}` is missing"))),
            Value::Number(n) if n.as_u64() == Some(1) => {}
            Value::Number(n) => self.out.push(warning(format!("`{field}` is {n}, not 1"))),
            _ => self
                .out
                .push(error(format!("`{field}` has to be a number"))),
        }
    }

    /// `pkg.Main` or `pkg.Main::init`.
    fn class(&mut self, what: &str, name: &str) {
        let class = name.split("::").next().unwrap_or(name).trim();
        let known = &self.world.classes;
        // Sources are known by the simple names of nested classes.
        let nested = || {
            let (package, last) = class.rsplit_once('.')?;
            Some(format!("{package}.{}", last.rsplit('$').next()?))
        };
        if !known.contains(class) && !nested().is_some_and(|n| known.contains(&n)) {
            self.out.push(error(format!("{what}: no class `{class}`")));
        }
    }

    fn file(&mut self, what: &str, name: &str) {
        // The build can put these in: nested jars, and names of the version.
        if self.this.files.contains(name) || name.contains("${") {
            return;
        }
        if self.this.folder.is_some() && self.world.resources.contains(name) {
            return;
        }
        let missing = format!("{what} `{name}` is not there");
        let own = self.this.folder.is_some() && name.ends_with(".jar");
        self.out.push(if own {
            warning(missing)
        } else {
            error(missing)
        });
    }

    fn entrypoints(&mut self, v: &Value) {
        let Some(all) = v.as_object() else {
            if !v.is_null() {
                self.out
                    .push(error("`entrypoints` has to be an object".to_owned()));
            }
            return;
        };
        for (key, entries) in all {
            let one = std::slice::from_ref(entries);
            for e in entries.as_array().map_or(one, Vec::as_slice) {
                match text_or(e, "value") {
                    Some(class) => self.class(&format!("entry point `{key}`"), class),
                    None => self
                        .out
                        .push(error(format!("entry point `{key}` names no class"))),
                }
            }
        }
    }

    fn fabric(&mut self, v: &Value) {
        self.version_field(v, "schemaVersion");
        let id = self.text(v, "id", "id");
        self.id(id, true);
        self.text(v, "version", "version");
        self.entrypoints(&v["entrypoints"]);
        for jar in list(&v["jars"]) {
            match jar["file"].as_str() {
                Some(file) => self.file("nested jar", file),
                None => self
                    .out
                    .push(error("an entry of `jars` has no `file`".to_owned())),
            }
        }
        for (field, verb) in [
            ("depends", ""),
            ("breaks", "breaks"),
            ("conflicts", "conflicts with"),
        ] {
            let Some(all) = v[field].as_object() else {
                if !v[field].is_null() {
                    self.out
                        .push(error(format!("`{field}` has to be an object")));
                }
                continue;
            };
            for (id, range) in all {
                match verb {
                    "" => self.needs(id, range, Range::of_fabric(range)),
                    _ => self.excludes(id, range, Range::of_fabric(range), field == "breaks", verb),
                }
            }
        }
    }

    fn quilt(&mut self, v: &Value) {
        self.version_field(v, "schema_version");
        let loader = &v["quilt_loader"];
        if !loader.is_object() {
            self.out.push(error("`quilt_loader` is missing".to_owned()));
            return;
        }
        self.text(loader, "group", "quilt_loader.group");
        let id = self.text(loader, "id", "quilt_loader.id");
        self.id(id, true);
        self.text(loader, "version", "quilt_loader.version");
        self.entrypoints(&loader["entrypoints"]);
        for jar in list(&loader["jars"]).filter_map(Value::as_str) {
            self.file("nested jar", jar);
        }
        let any = json!("*");
        for (field, wanted) in [("depends", true), ("breaks", false)] {
            for d in list(&loader[field]) {
                // A list has alternatives, `unless` lifts the entry; neither is guessed at.
                if d.is_array() || !d["unless"].is_null() {
                    continue;
                }
                let Some(id) = text_or(d, "id") else {
                    self.out.push(error(format!(
                        "an entry of `quilt_loader.{field}` has no `id`"
                    )));
                    continue;
                };
                let id = id.rsplit(':').next().unwrap_or(id);
                let range = d.get("versions").unwrap_or(&any);
                match wanted {
                    true if d["optional"] == json!(true) => {}
                    true => self.needs(id, range, Range::of_fabric(range)),
                    false => self.excludes(id, range, Range::of_fabric(range), true, "breaks"),
                }
            }
        }
    }

    fn forge(&mut self, v: &Value, neo: bool) {
        for field in ["modLoader", "loaderVersion", "license"] {
            // NeoForge knows its own loader.
            if !(neo && field != "license" && v[field].is_null()) {
                self.text(v, field, field);
            }
        }
        if list(&v["mods"]).next().is_none() {
            self.out.push(error("`[[mods]]` is missing".to_owned()));
        }
        for m in list(&v["mods"]) {
            let id = self.text(m, "modId", "mods.modId");
            self.id(id, false);
        }
        for m in list(&v["mixins"]).filter(|m| m["config"].is_null()) {
            self.out
                .push(error(format!("a `[[mixins]]` entry has no `config`: {m}")));
        }
        for (owner, all) in v["dependencies"].as_object().into_iter().flatten() {
            for d in list(all) {
                let Some(id) = d["modId"].as_str() else {
                    self.out
                        .push(error(format!("a dependency of `{owner}` has no `modId`")));
                    continue;
                };
                let range = d.get("versionRange").cloned().unwrap_or(json!(""));
                let parsed = match range.as_str() {
                    Some(r) if r.contains("${") => continue,
                    Some(r) => Range::of_maven(r),
                    None => Err("it is not text".to_owned()),
                };
                let kind = d["type"].as_str().filter(|_| neo);
                match kind {
                    Some("incompatible") => {
                        self.excludes(id, &range, parsed, true, "is incompatible with")
                    }
                    Some("discouraged") => {
                        self.excludes(id, &range, parsed, false, "advises against")
                    }
                    Some("required") => self.needs(id, &range, parsed),
                    None if d["mandatory"] == json!(true)
                        || neo && d["mandatory"] != json!(false) =>
                    {
                        self.needs(id, &range, parsed)
                    }
                    _ => {}
                }
            }
        }
    }

    fn mixins(&mut self, v: &Value) {
        let package = self.text(v, "package", "package");
        for side in ["mixins", "client", "server"] {
            for name in list(&v[side]).filter_map(Value::as_str) {
                if let Some(package) = package {
                    self.class(&format!("`{side}`"), &format!("{package}.{name}"));
                }
            }
        }
        if let Some(plugin) = v["plugin"].as_str().filter(|p| !p.is_empty()) {
            self.class("`plugin`", plugin);
        }
        // The build writes this one.
        if let (Some(names), None) = (v["refmap"].as_str(), &self.this.folder) {
            if !self.this.files.contains(names) {
                self.out
                    .push(warning(format!("the refmap `{names}` is not there")));
            }
        }
    }

    fn needs(&mut self, id: &str, range: &Value, parsed: Result<Range, String>) {
        let shown = shown(range);
        let range = match parsed {
            Ok(range) => range,
            Err(_) if shown.contains("${") => return,
            Err(why) => {
                self.out
                    .push(warning(format!("the version `{shown}` of `{id}`: {why}")));
                return;
            }
        };
        let Some(there) = self.world.mods.get(id) else {
            if !BUILT_IN.contains(&id) {
                self.out
                    .push(warning(format!("needs `{id}`, which no library brings")));
            }
            return;
        };
        let versions: Vec<_> = there.iter().map(|v| Version::parse(v)).collect();
        if versions.iter().any(Option::is_none) || versions.iter().flatten().any(|v| range.has(v)) {
            return;
        }
        if !versions.is_empty() {
            let there: Vec<&str> = there.iter().map(String::as_str).collect();
            let there = there.join(", ");
            self.out.push(error(format!(
                "needs `{id}` {shown}, and the libraries bring {there}"
            )));
        }
    }

    fn excludes(
        &mut self,
        id: &str,
        range: &Value,
        parsed: Result<Range, String>,
        hard: bool,
        verb: &str,
    ) {
        let Some(there) = self.world.mods.get(id) else {
            return;
        };
        let shown = shown(range);
        match parsed {
            Ok(range) => {
                let hit = |v: &&String| Version::parse(v).is_some_and(|v| range.has(&v));
                for v in there.iter().filter(hit) {
                    let message = format!("{verb} `{id}` {shown}, and the libraries bring {v}");
                    self.out.push(Finding {
                        error: hard,
                        message,
                    });
                }
            }
            Err(why) => self
                .out
                .push(warning(format!("the version `{shown}` of `{id}`: {why}"))),
        }
    }
}

fn shown(range: &Value) -> String {
    match range {
        Value::String(s) if s.is_empty() => "*".to_owned(),
        Value::String(s) => s.clone(),
        Value::Array(all) => all.iter().map(shown).collect::<Vec<_>>().join(" || "),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages(kind: Kind, text: &str, files: &[&str]) -> Vec<String> {
        let mut world = World::default();
        world.classes.extend(classes_in(
            "package a.b;\npublic class Main { static class Inner {} }",
        ));
        world
            .mods
            .insert("lib".into(), BTreeSet::from(["1.5.0".to_owned()]));
        let this = Mod {
            files: files.iter().map(|f| f.to_string()).collect(),
            ..Mod::default()
        };
        let found = check(kind, text.as_bytes(), &this, &world);
        found.into_iter().map(|f| f.message).collect()
    }

    #[test]
    fn resources_of_a_client_source_set_belong_to_the_mod() {
        let root = std::env::temp_dir().join(format!("mods-of-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "src/main/resources/fabric.mod.json",
            r#"{"schemaVersion": 1, "id": "mine", "version": "1", "mixins": ["mine.client.mixins.json", "gone.json"]}"#,
        );
        write(
            "src/client/resources/mine.client.mixins.json",
            r#"{"package": "a", "client": ["Gone"]}"#,
        );
        write("src/test/resources/other.json", "{}");
        let mut world = World::default();
        let mods = own_mods(&root, &mut world);
        std::fs::remove_dir_all(&root).unwrap();
        let mut found = Vec::new();
        for m in &mods {
            for (kind, file, bytes) in &m.texts {
                let messages = check(*kind, bytes, m, &world);
                found.extend(
                    messages
                        .into_iter()
                        .map(|f| format!("{file}: {}", f.message)),
                );
            }
        }
        assert_eq!(
            found,
            [
                "mine.client.mixins.json: `client`: no class `a.Gone`",
                "fabric.mod.json: mixin configuration `gone.json` is not there",
            ]
        );
    }

    #[test]
    fn what_a_loader_refuses_is_found() {
        let good = r#"{"schemaVersion": 1, "id": "my-mod", "version": "1",
            "entrypoints": {"main": ["a.b.Main::init", {"value": "a.b.Main$Inner"}]},
            "mixins": ["m.json"], "depends": {"lib": ">=1.2", "minecraft": "~1.20"}}"#;
        assert!(messages(Kind::Fabric, good, &["m.json"]).is_empty());
        let bad = r#"{"schemaVersion": 1, "id": "My", "entrypoints": {"main": ["a.Gone"]},
            "mixins": ["m.json"], "depends": {"lib": ">=2", "other": "*"}, "breaks": {"lib": "1.x"}}"#;
        let expected = [
            "the id `My` has to be 2 to 64 of a-z, 0-9, - or _, a letter first",
            "`version` is missing",
            "entry point `main`: no class `a.Gone`",
            "needs `lib` >=2, and the libraries bring 1.5.0",
            "needs `other`, which no library brings",
            "breaks `lib` 1.x, and the libraries bring 1.5.0",
            "mixin configuration `m.json` is not there",
        ];
        assert_eq!(messages(Kind::Fabric, bad, &[]), expected);

        let forge = "modLoader = \"javafml\"\nloaderVersion = \"[47,)\"\nlicense = \"MIT\"\n[[mods]]\nmodId = \"mine\"\n[[dependencies.mine]]\nmodId = \"lib\"\nmandatory = true\nversionRange = \"[2,)\"\n";
        assert_eq!(
            messages(Kind::Forge, forge, &[]),
            ["needs `lib` [2,), and the libraries bring 1.5.0"]
        );
        assert!(messages(Kind::Forge, "a = ", &[])[0].starts_with("cannot be read"));

        let mixins = r#"{"package": "a.b", "mixins": ["Main", "Gone"], "refmap": "r.json"}"#;
        assert_eq!(
            messages(Kind::Mixins, mixins, &[]),
            [
                "`mixins`: no class `a.b.Gone`",
                "the refmap `r.json` is not there"
            ]
        );
        let quilt = r#"{"schema_version": 1, "quilt_loader": {"group": "g", "id": "qq", "version": "1",
            "depends": [{"id": "x:lib", "versions": {"any": ["3", "4"]}}]}}"#;
        assert_eq!(
            messages(Kind::Quilt, quilt, &[]),
            [r#"needs `lib` {"any":["3","4"]}, and the libraries bring 1.5.0"#]
        );
    }
}

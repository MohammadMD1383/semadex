//! What a library offers, read from the JSON that rustdoc writes. So names that macros make and names that come from
//! another crate are there, as they are for who uses it.

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

/// File, line and column where an item begins, from 1.
pub type Place = (PathBuf, u32, u32);
/// The crate and the number that rustdoc gave.
pub type Id = (String, u64);

/// A type as it is written, and one to compare by: generics by their number, without lifetimes and modules.
#[derive(Debug, Clone, Default)]
pub struct Type {
    pub shown: String,
    pub key: String,
}

impl PartialEq for Type {
    fn eq(&self, o: &Type) -> bool {
        self.key == o.key
    }
}

impl Type {
    /// Takes whatever fits.
    pub fn is_open(&self) -> bool {
        let t = self.key.trim_start_matches('&').trim_start_matches("mut ");
        t.starts_with("impl ") || t.starts_with('#')
    }
}

#[derive(Debug, Clone)]
pub struct Item {
    pub what: What,
    pub place: Option<Place>,
    pub deprecated: bool,
    /// The same for all paths that lead to one item.
    pub id: Id,
}

#[derive(Debug, Clone)]
pub enum What {
    Function(Function),
    Data(Data),
    Trait(Trait),
    /// `const`, `static`, `type`: which, its type and its value.
    Value(&'static str, Type, String),
    /// Of a trait: the bounds, and whether it has a default.
    Associated(&'static str, BTreeMap<String, String>, bool),
    Macro(&'static str),
    Module,
    /// Of a crate that isn't looked at.
    Passed,
    Other(String),
}

impl What {
    pub fn title(&self) -> &str {
        match self {
            What::Function(f) if f.receiver.is_some() => "method",
            What::Function(_) => "function",
            What::Data(d) => d.kind,
            What::Trait(_) => "trait",
            What::Value(k, ..) | What::Associated(k, ..) | What::Macro(k) => k,
            What::Module => "module",
            What::Passed => "item of another crate",
            What::Other(k) => k,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Function {
    /// `self`, `&self`
    pub receiver: Option<String>,
    pub parameters: Vec<(String, Type)>,
    pub gives: Type,
    /// Types and constants that a call can name.
    pub generics: Vec<String>,
    /// By what they are compared with, and how they are shown.
    pub bounds: BTreeMap<String, String>,
    pub is_const: bool,
    pub is_unsafe: bool,
    pub is_async: bool,
    /// In a trait: whether implementors can leave it out.
    pub has_body: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Shape {
    Unit,
    Tuple,
    #[default]
    Plain,
}

/// A struct, a union, an enum or one of its variants.
#[derive(Debug, Clone, Default)]
pub struct Data {
    pub kind: &'static str,
    pub shape: Shape,
    pub fields: Vec<(String, Type)>,
    /// It has fields that can't be seen from outside.
    pub hides: bool,
    pub non_exhaustive: bool,
    pub variants: Vec<(String, Data)>,
    /// Those a user has to name.
    pub generics: usize,
    pub bounds: BTreeMap<String, String>,
    /// Traits that it has, by what they are compared with.
    pub traits: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct Trait {
    pub is_unsafe: bool,
    pub for_objects: bool,
    pub above: BTreeMap<String, String>,
    /// Nobody outside can implement it, by the usual trick.
    pub sealed: bool,
}

/// By path, such as `regex::Regex::new`.
pub type Api = BTreeMap<String, Item>;

/// What rustdoc wrote about some crates, by the names their code has for them.
pub struct Docs {
    crates: HashMap<String, Value>,
    ids: HashMap<String, HashMap<String, u64>>,
}

impl Docs {
    pub fn new(all: Vec<(String, Value)>) -> Docs {
        let mut ids = HashMap::new();
        for (name, d) in &all {
            let own = d["paths"].as_object().into_iter().flatten().filter(|(_, p)| p["crate_id"] == 0);
            let path = |p: &Value| p["path"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("::");
            ids.insert(name.clone(), own.filter_map(|(id, p)| Some((path(p), id.parse().ok()?))).collect());
        }
        Docs { crates: all.into_iter().collect(), ids }
    }

    pub fn into_all(self) -> Vec<(String, Value)> {
        self.crates.into_iter().collect()
    }

    /// Everything that the crate offers, and the crates it passes something on from that are missing here.
    pub fn api(&self, name: &str) -> (Api, BTreeSet<String>) {
        let mut w = Walk { docs: self, out: Api::new(), missing: BTreeSet::new(), seen: HashSet::new() };
        if let Some(root) = self.crates.get(name).and_then(|d| d["root"].as_u64()) {
            w.module(name, root, name, 0);
        }
        (w.out, w.missing)
    }

    fn item(&self, krate: &str, id: u64) -> Option<&Value> {
        self.crates.get(krate)?["index"].get(id.to_string())
    }
}

struct Walk<'a> {
    docs: &'a Docs,
    out: Api,
    missing: BTreeSet<String>,
    seen: HashSet<(String, u64, String)>,
}

fn ids(v: &Value) -> impl Iterator<Item = u64> + '_ {
    v.as_array().into_iter().flatten().filter_map(Value::as_u64)
}

/// The only key of an object and what it holds.
fn only(v: &Value) -> (&str, &Value) {
    match v {
        Value::Object(o) => o.iter().next().map_or(("", &Value::Null), |(k, v)| (k, v)),
        Value::String(s) => (s, &Value::Null),
        _ => ("", &Value::Null),
    }
}

impl Walk<'_> {
    fn module(&mut self, krate: &str, id: u64, path: &str, deep: usize) {
        if deep > 16 || !self.seen.insert((krate.to_owned(), id, path.to_owned())) {
            return;
        }
        let docs = self.docs;
        let Some(m) = docs.item(krate, id) else { return };
        let (mut globs, mut named) = (Vec::new(), Vec::new());
        for i in ids(&m["inner"]["module"]["items"]) {
            let Some(x) = docs.item(krate, i) else { continue };
            if x["inner"]["use"]["is_glob"] == true { globs.push(x) } else { named.push((i, x)) }
        }
        for (i, x) in named {
            let u = &x["inner"]["use"];
            let name = u["name"].as_str().or(x["name"].as_str()).unwrap_or("");
            let full = format!("{path}::{name}");
            if u.is_null() {
                self.add(krate, i, &full, deep);
                continue;
            }
            match self.target(krate, &u["id"]) {
                Some((k, i)) => self.add(&k, i, &full, deep),
                None => {
                    let what = What::Passed;
                    self.out.entry(full.clone()).or_insert(Item { what, place: None, deprecated: false, id: (full, 0) });
                }
            }
        }
        // What has a name of its own wins over what `*` brings.
        for x in globs {
            let Some((k, i)) = self.target(krate, &x["inner"]["use"]["id"]) else { continue };
            if docs.item(&k, i).is_some_and(|t| t["inner"].get("module").is_some()) {
                self.module(&k, i, path, deep + 1);
            }
        }
    }

    /// The item that a `use` means, in the crate where it stands.
    fn target(&mut self, krate: &str, id: &Value) -> Option<(String, u64)> {
        let id = id.as_u64()?;
        if self.docs.item(krate, id).is_some() {
            return Some((krate.to_owned(), id));
        }
        let d = &self.docs.crates[krate];
        let p = &d["paths"][id.to_string()];
        let of = d["external_crates"][p["crate_id"].to_string()]["name"].as_str()?;
        let path = p["path"].as_array()?.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("::");
        match self.docs.ids.get(of) {
            Some(known) => known.get(&path).filter(|i| self.docs.item(of, **i).is_some()).map(|i| (of.to_owned(), *i)),
            None => {
                if !matches!(of, "std" | "core" | "alloc" | "proc_macro") {
                    self.missing.insert(of.to_owned());
                }
                None
            }
        }
    }

    fn put(&mut self, krate: &str, id: u64, path: &str, x: &Value, what: What) {
        let s = &x["span"];
        let at = |i: usize| s["begin"][i].as_u64().unwrap_or(1) as u32;
        let place = s["filename"].as_str().map(|f| (f.into(), at(0), at(1)));
        let deprecated = !x["deprecation"].is_null();
        self.out.entry(path.to_owned()).or_insert(Item { what, place, deprecated, id: (krate.to_owned(), id) });
    }

    fn add(&mut self, krate: &str, id: u64, path: &str, deep: usize) {
        let docs = self.docs;
        let Some(x) = docs.item(krate, id) else { return };
        if self.out.contains_key(path) && !matches!(self.out[path].what, What::Macro(_)) {
            return;
        }
        let (kind, i) = only(&x["inner"]);
        let what = match kind {
            "module" => {
                self.put(krate, id, path, x, What::Module);
                self.module(krate, id, path, deep + 1);
                return;
            }
            "function" => What::Function(function(i, &Names::default())),
            "struct" | "enum" | "union" => {
                let names = Names::default().with(&i["generics"]);
                let mut d = self.data(krate, x, &names);
                for m in ids(&i["impls"]) {
                    let Some(m) = docs.item(krate, m) else { continue };
                    let m = &m["inner"]["impl"];
                    if !m["blanket_impl"].is_null() || m["is_negative"] == true {
                        continue;
                    }
                    if !m["trait"].is_null() {
                        let t = names.path(&m["trait"]);
                        d.traits.insert(t.key, t.shown);
                        continue;
                    }
                    let mut names = Names::default().with(&m["generics"]);
                    // `Self` and the type's name are the same here.
                    let of = names.ty(&m["for"]).key;
                    names.0.insert("Self".into(), of);
                    for f in ids(&m["items"]) {
                        let Some(y) = docs.item(krate, f) else { continue };
                        let full = format!("{path}::{}", y["name"].as_str().unwrap_or(""));
                        let (kind, j) = only(&y["inner"]);
                        let what = match kind {
                            "function" => What::Function(function(j, &names)),
                            "assoc_const" => What::Value("constant", names.ty(&j["type"]), j["value"].as_str().unwrap_or("").to_owned()),
                            _ => continue,
                        };
                        self.put(krate, f, &full, y, what);
                    }
                }
                What::Data(d)
            }
            "trait" => {
                let names = Names::default().with(&i["generics"]);
                for f in ids(&i["items"]) {
                    let Some(y) = docs.item(krate, f) else { continue };
                    let full = format!("{path}::{}", y["name"].as_str().unwrap_or(""));
                    let (kind, j) = only(&y["inner"]);
                    let what = match kind {
                        "function" => What::Function(function(j, &names)),
                        "assoc_const" => What::Associated("constant", BTreeMap::new(), !j["value"].is_null()),
                        "assoc_type" => {
                            What::Associated("type", names.bounds(&Type::default(), &j["bounds"]).collect(), !j["type"].is_null())
                        }
                        _ => continue,
                    };
                    self.put(krate, f, &full, y, what);
                }
                let above: BTreeMap<String, String> = names.bounds(&Type::default(), &i["bounds"]).collect();
                let hidden = |b: &Value| {
                    let id = b["trait_bound"]["trait"]["id"].as_u64();
                    id.is_some_and(|id| docs.crates[krate]["paths"][id.to_string()]["crate_id"] == 0 && docs.item(krate, id).is_none())
                };
                let sealed = above.values().any(|b| b.contains("Sealed")) || i["bounds"].as_array().into_iter().flatten().any(hidden);
                What::Trait(Trait { is_unsafe: i["is_unsafe"] == true, for_objects: i["is_dyn_compatible"] == true, above, sealed })
            }
            "constant" => What::Value("constant", Names::default().ty(&i["type"]), i["const"]["value"].as_str().unwrap_or("").to_owned()),
            "static" => What::Value(
                if i["is_mutable"] == true { "mutable static" } else { "static" },
                Names::default().ty(&i["type"]),
                String::new(),
            ),
            "type_alias" => What::Value("type", Names::default().with(&i["generics"]).ty(&i["type"]), String::new()),
            "macro" => What::Macro("macro"),
            "proc_macro" => What::Macro(match i["kind"].as_str() {
                Some("derive") => "derive macro",
                Some("attr") => "attribute macro",
                _ => "macro",
            }),
            k => What::Other(k.replace('_', " ")),
        };
        // `derive(Serialize)` and the trait of that name are both there.
        let path = if matches!(what, What::Macro(_)) { format!("{path}!") } else { path.to_owned() };
        self.put(krate, id, &path, x, what);
    }

    fn data(&self, krate: &str, x: &Value, names: &Names) -> Data {
        let (kind, i) = only(&x["inner"]);
        let shape = if kind == "union" { i } else { &i["kind"] };
        let (shape, list) = match only(shape) {
            _ if kind == "enum" => (Shape::Unit, Vec::new()),
            _ if kind == "union" => (Shape::Plain, i["fields"].as_array().cloned().unwrap_or_default()),
            ("plain", v) => (Shape::Plain, v["fields"].as_array().cloned().unwrap_or_default()),
            ("struct", v) => (Shape::Plain, v["fields"].as_array().cloned().unwrap_or_default()),
            ("tuple", v) => (Shape::Tuple, v.as_array().cloned().unwrap_or_default()),
            _ => (Shape::Unit, Vec::new()),
        };
        let field = |f: &Value| {
            let y = self.docs.item(krate, f.as_u64()?)?;
            Some((y["name"].as_str().unwrap_or("").to_owned(), names.ty(&y["inner"]["struct_field"])))
        };
        let fields: Vec<_> = list.iter().filter_map(field).collect();
        let stripped = |v: &Value| {
            v["has_stripped_fields"] == true || v["plain"]["has_stripped_fields"] == true || v["struct"]["has_stripped_fields"] == true
        };
        let attributes = x["attrs"].to_string();
        let g = &i["generics"];
        Data {
            kind: match kind {
                "enum" => "enum",
                "union" => "union",
                "variant" => "variant",
                _ => "struct",
            },
            shape,
            hides: fields.len() < list.len() || stripped(&i["kind"]) || stripped(i),
            fields,
            non_exhaustive: attributes.contains("non_exhaustive"),
            variants: ids(&i["variants"])
                .filter_map(|v| self.docs.item(krate, v))
                .map(|v| (v["name"].as_str().unwrap_or("").to_owned(), self.data(krate, v, names)))
                .collect(),
            generics: explicit(g).filter(|p| only(&p["kind"]).1["default"].is_null()).count(),
            bounds: names.all_bounds(g),
            traits: BTreeMap::new(),
        }
    }
}

/// Types and constants among the generics, those of `impl Trait` left out.
fn explicit(generics: &Value) -> impl Iterator<Item = &Value> {
    let of = generics["params"].as_array().into_iter().flatten();
    of.filter(|p| p["kind"].get("lifetime").is_none() && p["kind"]["type"]["is_synthetic"] != true)
}

fn function(f: &Value, outer: &Names) -> Function {
    let names = outer.with(&f["generics"]);
    let s = &f["sig"];
    let mut parameters: Vec<(String, Type)> = Vec::new();
    let mut receiver = None;
    for p in s["inputs"].as_array().into_iter().flatten() {
        let (name, t) = (p[0].as_str().unwrap_or("_").to_owned(), names.ty(&p[1]));
        if name == "self" && receiver.is_none() && parameters.is_empty() {
            let own = outer.0.get("Self").map_or("Self", String::as_str);
            receiver = Some(match t.key.strip_suffix(own) {
                Some("") => "self".to_owned(),
                Some("&") => "&self".to_owned(),
                Some("&mut ") => "&mut self".to_owned(),
                _ => format!("self: {}", t.shown),
            });
        } else {
            parameters.push((name, t));
        }
    }
    let h = &f["header"];
    Function {
        receiver,
        parameters,
        gives: if s["output"].is_null() { Type { shown: "()".into(), key: "()".into() } } else { names.ty(&s["output"]) },
        generics: explicit(&f["generics"]).filter_map(|p| p["name"].as_str().map(str::to_owned)).collect(),
        bounds: names.all_bounds(&f["generics"]),
        is_const: h["is_const"] == true,
        is_unsafe: h["is_unsafe"] == true,
        is_async: h["is_async"] == true,
        has_body: f["has_body"] == true,
    }
}

/// What the generics around are called when types are compared.
#[derive(Default, Clone)]
struct Names(HashMap<String, String>);

impl Names {
    fn with(&self, generics: &Value) -> Names {
        let mut all = self.clone();
        for p in explicit(generics) {
            let n = all.0.keys().filter(|k| *k != "Self").count();
            all.0.insert(p["name"].as_str().unwrap_or("").to_owned(), format!("#{n}"));
        }
        all
    }

    fn all_bounds(&self, generics: &Value) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for p in explicit(generics) {
            let name = p["name"].as_str().unwrap_or("");
            out.extend(self.bounds(&Type { shown: name.to_owned(), key: self.0[name].clone() }, &p["kind"]["type"]["bounds"]));
        }
        for w in generics["where_predicates"].as_array().into_iter().flatten() {
            let b = &w["bound_predicate"];
            if b.is_object() {
                out.extend(self.bounds(&self.ty(&b["type"]), &b["bounds"]));
            }
        }
        out
    }

    /// Each bound, by what it is compared with, and as `T: Clone`.
    fn bounds<'a>(&'a self, of: &Type, list: &'a Value) -> impl Iterator<Item = (String, String)> + 'a {
        let key = of.key.clone();
        let head = if of.shown.is_empty() { String::new() } else { format!("{}: ", of.shown) };
        list.as_array().into_iter().flatten().filter(|b| b.get("trait_bound").is_some()).map(move |b| {
            let t = self.bound(b);
            (format!("{key}: {}", t.key), format!("{head}{}", t.shown))
        })
    }

    fn bound(&self, b: &Value) -> Type {
        let b = &b["trait_bound"];
        let t = self.path(&b["trait"]);
        if b["modifier"] == "maybe" { Type { shown: format!("?{}", t.shown), key: format!("?{}", t.key) } } else { t }
    }

    fn join(&self, all: &Value, by: &str, one: impl Fn(&Value) -> Type) -> Type {
        let all: Vec<Type> = all.as_array().into_iter().flatten().map(one).filter(|t| !t.shown.is_empty()).collect();
        let of = |f: fn(&Type) -> &str| all.iter().map(f).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(by);
        Type { shown: of(|t| &t.shown), key: of(|t| &t.key) }
    }

    /// `Vec<u8>` or `Fn(u8) -> u8`.
    fn path(&self, p: &Value) -> Type {
        let name = p["path"].as_str().or(p["name"].as_str()).unwrap_or("").rsplit("::").next().unwrap_or("").to_owned();
        let a = self.arguments(&p["args"]);
        Type { shown: format!("{name}{}", a.shown), key: format!("{name}{}", a.key) }
    }

    fn arguments(&self, a: &Value) -> Type {
        let p = &a["parenthesized"];
        if p.is_object() {
            let i = self.join(&p["inputs"], ", ", |t| self.ty(t));
            let o = self.gives(&p["output"]);
            return Type { shown: format!("({}){}", i.shown, o.shown), key: format!("({}){}", i.key, o.key) };
        }
        let list = self.join(&a["angle_bracketed"]["args"], ", ", |a| match only(a) {
            ("type", t) => self.ty(t),
            ("lifetime", l) => Type { shown: l.as_str().unwrap_or("").to_owned(), key: String::new() },
            ("const", c) => same(c["expr"].as_str().unwrap_or("_")),
            _ => same("_"),
        });
        let set = self.join(&a["angle_bracketed"]["constraints"], ", ", |c| {
            let name = c["name"].as_str().unwrap_or("");
            match only(&c["binding"]) {
                ("equality", t) => {
                    let t = if t.get("type").is_some() { self.ty(&t["type"]) } else { same(t["constant"]["expr"].as_str().unwrap_or("_")) };
                    Type { shown: format!("{name} = {}", t.shown), key: format!("{name} = {}", t.key) }
                }
                (_, b) => {
                    let t = self.join(b, " + ", |b| self.bound(b));
                    Type { shown: format!("{name}: {}", t.shown), key: format!("{name}: {}", t.key) }
                }
            }
        });
        let all = |a: &str, b: &str| {
            let one: Vec<&str> = [a, b].into_iter().filter(|x| !x.is_empty()).collect();
            if one.is_empty() { String::new() } else { format!("<{}>", one.join(", ")) }
        };
        Type { shown: all(&list.shown, &set.shown), key: all(&list.key, &set.key) }
    }

    fn gives(&self, o: &Value) -> Type {
        if o.is_null() {
            return Type::default();
        }
        around(" -> ", self.ty(o), "")
    }

    fn ty(&self, t: &Value) -> Type {
        let (kind, v) = only(t);
        let text = |k: &str| v[k].as_str().unwrap_or("").to_owned();
        match kind {
            "resolved_path" => self.path(v),
            "generic" => {
                let n = v.as_str().unwrap_or("");
                Type { shown: n.to_owned(), key: self.0.get(n).cloned().unwrap_or_else(|| n.to_owned()) }
            }
            "primitive" => match v.as_str() {
                Some("never") => same("!"),
                Some(p) => same(p),
                None => same("_"),
            },
            "tuple" => around("(", self.join(v, ", ", |t| self.ty(t)), if v.as_array().is_some_and(|v| v.len() == 1) { ",)" } else { ")" }),
            "slice" => around("[", self.ty(v), "]"),
            "array" => around("[", self.ty(&v["type"]), &format!("; {}]", text("len"))),
            "pat" => self.ty(&v["type"]),
            "borrowed_ref" => {
                let (t, m) = (self.ty(&v["type"]), if v["is_mutable"] == true { "mut " } else { "" });
                let l = v["lifetime"].as_str().map_or(String::new(), |l| format!("{l} "));
                Type { shown: format!("&{l}{m}{}", t.shown), key: format!("&{}{m}{}", if l == "'static " { &l } else { "" }, t.key) }
            }
            "raw_pointer" => around(if v["is_mutable"] == true { "*mut " } else { "*const " }, self.ty(&v["type"]), ""),
            "impl_trait" => around("impl ", self.join(v, " + ", |b| self.bound_or_life(b)), ""),
            "dyn_trait" => {
                let all = self.join(&v["traits"], " + ", |t| self.path(&t["trait"]));
                let life = v["lifetime"].as_str().map_or(String::new(), |l| format!(" + {l}"));
                Type { shown: format!("dyn {}{life}", all.shown), key: format!("dyn {}", all.key) }
            }
            "qualified_path" => {
                let of = self.ty(&v["self_type"]);
                let name = text("name");
                Type { shown: format!("{}::{name}", of.shown), key: format!("{}::{name}", of.key) }
            }
            "function_pointer" => {
                let i = self.join(&v["sig"]["inputs"], ", ", |p| self.ty(&p[1]));
                let o = self.gives(&v["sig"]["output"]);
                let word = if v["header"]["is_unsafe"] == true { "unsafe fn" } else { "fn" };
                Type { shown: format!("{word}({}){}", i.shown, o.shown), key: format!("{word}({}){}", i.key, o.key) }
            }
            "infer" => same("_"),
            k => same(k),
        }
    }

    fn bound_or_life(&self, b: &Value) -> Type {
        if b.get("trait_bound").is_some() {
            return self.bound(b);
        }
        Type { shown: b["outlives"].as_str().unwrap_or("").to_owned(), key: String::new() }
    }
}

fn same(t: &str) -> Type {
    Type { shown: t.to_owned(), key: t.to_owned() }
}

fn around(a: &str, t: Type, b: &str) -> Type {
    Type { shown: format!("{a}{}{b}", t.shown), key: format!("{a}{}{b}", t.key) }
}

//! Rust expressions over what a debugger can read. Debuggers know no closures, macros, tuples or variants of enums, and
//! generic functions of the standard library are in a program only if it calls them. So those parts are worked out here
//! from the values, and what is the program's own (variables, fields, its functions) is asked of the debugger.

use serde_json::{Value, json};
use std::cell::RefCell;
use std::cmp::Ordering;
use syn::spanned::Spanned;

/// The stopped program.
pub trait Program {
    /// The value of a variable, a way into one, or a call. `path` in it is how to name the result from now on.
    fn ask(&self, code: &str) -> Result<Value, String>;
    /// A value as Rust writes it.
    fn text(&self, v: &Value) -> String;
    /// The same with up to [`MOST`] entries.
    fn whole(&self, path: &str) -> Result<String, String>;
}

/// Entries of a collection that are looked at.
pub const MOST: usize = 2000;

#[derive(Clone)]
struct Val {
    /// How the debugger reaches it.
    path: Option<String>,
    k: K,
    /// Shown as `&…`.
    lent: bool,
}

#[derive(Clone)]
enum K {
    /// As the debugger gave it, not yet looked into.
    Raw(Value),
    /// Not shown any deeper.
    Cut,
    /// With its type if it is known.
    Int(i128, &'static str),
    Float(f64),
    Bool(bool),
    Char(char),
    Str(String),
    /// `()` is an empty one.
    Tuple(Vec<Val>),
    List(Vec<Val>),
    Set(Vec<Val>),
    Map(Vec<(Val, Val)>),
    /// A struct or the variant of an enum. The type is known for what is written out as `Kind::A`.
    Made(Option<String>, String, Vec<(String, Val)>),
    Range(Option<i128>, Option<i128>),
    Closure(Box<syn::ExprClosure>, Vec<(String, Val)>),
    /// `String::len`, given to `map`.
    Function(String),
}

type Res = Result<Val, String>;

const INTS: [(&str, i128, i128); 12] = [
    ("u8", 0, u8::MAX as i128),
    ("u16", 0, u16::MAX as i128),
    ("u32", 0, u32::MAX as i128),
    ("u64", 0, u64::MAX as i128),
    ("usize", 0, u64::MAX as i128),
    ("i8", i8::MIN as i128, i8::MAX as i128),
    ("i16", i16::MIN as i128, i16::MAX as i128),
    ("i32", i32::MIN as i128, i32::MAX as i128),
    ("i64", i64::MIN as i128, i64::MAX as i128),
    ("isize", i64::MIN as i128, i64::MAX as i128),
    ("i128", i128::MIN, i128::MAX),
    ("u128", 0, i128::MAX),
];

fn int_type(name: &str) -> Option<&'static str> {
    INTS.iter().find(|(n, ..)| *n == name).map(|(n, ..)| *n)
}

fn fits(n: i128, kind: &str) -> bool {
    INTS.iter().find(|(k, ..)| *k == kind).is_none_or(|(_, from, to)| (*from..=*to).contains(&n))
}

fn wrapped(n: i128, kind: &str) -> i128 {
    match INTS.iter().find(|(k, ..)| *k == kind) {
        Some((_, from, to)) if kind != "i128" && kind != "u128" => (n - from).rem_euclid(to - from + 1) + from,
        _ => n,
    }
}

impl From<K> for Val {
    fn from(k: K) -> Val {
        Val { path: None, k, lent: false }
    }
}

fn some(v: Val) -> Val {
    K::Made(None, "Some".into(), vec![("0".into(), v)]).into()
}

/// The `Null` of JSON.
fn null() -> Val {
    K::Made(Some("Value".into()), "Null".into(), Vec::new()).into()
}

fn none() -> Val {
    K::Made(None, "None".into(), Vec::new()).into()
}

fn option(v: Option<Val>) -> Val {
    v.map_or_else(none, some)
}

fn len(n: usize) -> Val {
    K::Int(n as i128, "usize").into()
}

fn truth(b: bool) -> Val {
    K::Bool(b).into()
}

fn string(s: impl Into<String>) -> Val {
    K::Str(s.into()).into()
}

fn list(l: Vec<Val>) -> Val {
    K::List(l).into()
}

/// Reads what [`super::value::render`] writes. `None` for what has another form, such as an address.
struct Reader<'a> {
    rest: &'a str,
}

/// They hold something and say nothing themselves.
const OF_JSON: [&str; 19] = [
    "get",
    "pointer",
    "is_null",
    "is_array",
    "is_object",
    "is_string",
    "is_number",
    "is_boolean",
    "is_i64",
    "is_u64",
    "is_f64",
    "as_null",
    "as_array",
    "as_object",
    "as_str",
    "as_i64",
    "as_u64",
    "as_f64",
    "as_bool",
];
const AROUND: [&str; 12] =
    ["Box", "Rc", "Arc", "Cell", "RefCell", "Mutex", "RwLock", "Ref", "RefMut", "MutexGuard", "RwLockReadGuard", "RwLockWriteGuard"];

impl Reader<'_> {
    fn read(text: &str) -> Option<Val> {
        let mut r = Reader { rest: text };
        let v = r.value()?;
        r.rest.trim().is_empty().then_some(v)
    }

    fn take(&mut self, s: &str) -> bool {
        self.rest = self.rest.trim_start();
        match self.rest.strip_prefix(s) {
            Some(r) => {
                self.rest = r;
                true
            }
            None => false,
        }
    }

    /// Values up to a closing bracket, and whether that is all of them.
    fn values(&mut self, close: &str) -> Option<Vec<Val>> {
        let mut all = Vec::new();
        while !self.take(close) {
            if self.take("…") {
                // `… 30 more`.
                self.rest = &self.rest[self.rest.find(close)?..];
                all.push(K::Cut.into());
                continue;
            }
            all.push(self.value()?);
            self.take(",");
        }
        Some(all)
    }

    fn value(&mut self) -> Option<Val> {
        self.rest = self.rest.trim_start();
        if self.take("&mut ") || self.take("&") {
            let v = self.value()?;
            return Some(Val { lent: true, ..v });
        }
        if self.take("…") {
            return Some(K::Cut.into());
        }
        if self.take("(") {
            return Some(K::Tuple(self.values(")")?).into());
        }
        if self.take("[") {
            return Some(K::List(self.values("]")?).into());
        }
        if self.take("{") {
            return self.entries();
        }
        if self.rest.starts_with('"') {
            let mut all = serde_json::Deserializer::from_str(self.rest).into_iter::<String>();
            let (s, end) = match all.next()? {
                Ok(s) => (s, all.byte_offset()),
                // `\u{1}` and `\'` are Rust's own.
                Err(_) => {
                    let end = closing(self.rest)?;
                    (syn::parse_str::<syn::LitStr>(&self.rest[..end]).ok()?.value(), end)
                }
            };
            self.rest = &self.rest[end..];
            return Some(string(s));
        }
        if self.rest.starts_with('\'') {
            // The one after the letter, which may itself be a quote: `'\''`.
            let end = self.rest.char_indices().skip(2).find(|(i, c)| *c == '\'' && !(*i == 2 && self.rest.starts_with("'\\")))?.0 + 1;
            let c = syn::parse_str::<syn::LitChar>(&self.rest[..end]).ok()?;
            self.rest = &self.rest[end..];
            return Some(K::Char(c.value()).into());
        }
        let end = self.rest.find(|c: char| !(c.is_alphanumeric() || "_:.-+#".contains(c))).unwrap_or(self.rest.len());
        let (word, rest) = self.rest.split_at(end);
        // `name: value` has the colon behind it.
        let (word, rest) = if word.ends_with(':') { self.rest.split_at(end - 1) } else { (word, rest) };
        if word.is_empty() || word.starts_with("0x") {
            return None;
        }
        self.rest = rest;
        if word.starts_with(|c: char| c.is_ascii_digit() || c == '-') || matches!(word, "NaN" | "nan" | "inf") {
            return Some(match word.parse::<i128>() {
                Ok(n) => K::Int(n, "").into(),
                Err(_) => K::Float(word.parse().ok()?).into(),
            });
        }
        if matches!(word, "true" | "false") {
            return Some(truth(word == "true"));
        }
        if self.take("(") {
            let mut all = self.values(")")?;
            if all.len() == 1 && AROUND.contains(&word) {
                return all.pop();
            }
            let fields = all.into_iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect();
            return Some(K::Made(None, word.into(), fields).into());
        }
        if self.take("{") {
            let mut fields = Vec::new();
            while !self.take("}") {
                if self.take("…") {
                    if self.take("}") {
                        break;
                    }
                    return Some(K::Cut.into());
                }
                self.rest = self.rest.trim_start();
                let (name, rest) = self.rest.split_once(':')?;
                self.rest = rest;
                fields.push((name.to_owned(), self.value()?));
                self.take(",");
            }
            // Without its fields nothing is known of it.
            let cut = fields.is_empty();
            return Some(if cut { K::Cut.into() } else { K::Made(None, word.into(), fields).into() });
        }
        Some(K::Made(None, word.into(), Vec::new()).into())
    }

    fn entries(&mut self) -> Option<Val> {
        if self.take("}") {
            return Some(K::Map(Vec::new()).into());
        }
        let (mut set, mut map) = (Vec::new(), Vec::new());
        while !self.take("}") {
            if self.take("…") {
                self.rest = &self.rest[self.rest.find('}')?..];
                set.push(K::Cut.into());
                map.push((K::Cut.into(), K::Cut.into()));
                continue;
            }
            let k = self.value()?;
            if self.take(":") {
                map.push((k, self.value()?));
            } else {
                set.push(k);
            }
            self.take(",");
        }
        Some(if map.iter().any(|(k, _)| !matches!(k.k, K::Cut)) { K::Map(map).into() } else { K::Set(set).into() })
    }
}

/// The end of the string that a text begins with.
fn closing(text: &str) -> Option<usize> {
    let mut escaped = false;
    text.char_indices().skip(1).find_map(|(i, c)| {
        let ends = c == '"' && !escaped;
        escaped = c == '\\' && !escaped;
        ends.then_some(i + 1)
    })
}

/// Gives the parts of a value their own ways.
fn settle(v: &mut Val, path: Option<&str>) {
    v.path = path.map(str::to_owned);
    let below = |p: String| path.is_some().then_some(p);
    let path = path.unwrap_or("");
    match &mut v.k {
        K::List(l) => l.iter_mut().enumerate().for_each(|(i, v)| settle(v, below(format!("{path}[{i}]")).as_deref())),
        K::Tuple(l) => l.iter_mut().enumerate().for_each(|(i, v)| settle(v, below(format!("{path}.{i}")).as_deref())),
        K::Made(_, name, fields) => {
            let held = matches!(name.as_str(), "Some" | "Ok");
            for (n, v) in fields {
                settle(v, below(if held { format!("{path}.unwrap()") } else { format!("{path}.{n}") }).as_deref());
            }
        }
        // No Rust, but ways that lead there in both debuggers.
        K::Map(m) => m.iter_mut().enumerate().for_each(|(i, (k, v))| {
            settle(k, below(format!("{path}.semadex_key{i}")).as_deref());
            settle(v, below(format!("{path}.semadex_value{i}")).as_deref());
        }),
        K::Set(l) => l.iter_mut().enumerate().for_each(|(i, v)| settle(v, below(format!("{path}.semadex_key{i}")).as_deref())),
        _ => {}
    }
}

/// A result for the debugger's client.
pub fn evaluate(code: &str, program: &dyn Program) -> Result<Value, String> {
    let Ok(e) = syn::parse_str::<syn::Expr>(code) else { return program.ask(code) };
    // Those change something, which is the debugger's to do.
    if matches!(&e, syn::Expr::Assign(_)) || matches!(&e, syn::Expr::Binary(b) if is_assigning(&b.op)) {
        return program.ask(code);
    }
    let run = Run { program, code, names: RefCell::new(Vec::new()), copied: Default::default() };
    let v = run.eval(&e)?;
    if let K::Raw(v) = v.k {
        return Ok(v);
    }
    let kind = match &v.k {
        K::Int(_, "") => "i32",
        K::Int(_, k) => k,
        K::Float(_) => "f64",
        K::Bool(_) => "bool",
        K::Str(_) => "&str",
        _ => "",
    };
    let text = run.shown(&v)?;
    let text = if text.chars().count() > 1000 { text.chars().take(1000).chain(['…']).collect() } else { text };
    Ok(json!({"value": text, "type": kind, "variablesReference": 0}))
}

fn is_assigning(op: &syn::BinOp) -> bool {
    let op = op.to_token_text();
    op.len() > 1 && op.ends_with('=') && !matches!(op.as_str(), "==" | "!=" | "<=" | ">=")
}

trait TokenText {
    fn to_token_text(&self) -> String;
}

impl TokenText for syn::BinOp {
    fn to_token_text(&self) -> String {
        quote::ToTokens::to_token_stream(self).to_string().replace(' ', "")
    }
}

struct Run<'a> {
    program: &'a dyn Program,
    code: &'a str,
    /// Of closures and patterns.
    names: RefCell<Vec<(String, Val)>>,
    /// How many of them a closure only has a copy of.
    copied: std::cell::Cell<usize>,
}

impl Run<'_> {
    fn source(&self, e: &impl Spanned) -> String {
        self.code.get(e.span().byte_range()).unwrap_or("").to_owned()
    }

    fn known(&self, name: &str) -> Option<Val> {
        self.names.borrow().iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.clone())
    }

    fn ask(&self, code: &str) -> Res {
        let v = self.program.ask(code)?;
        let path = v["path"].as_str().unwrap_or(code).to_owned();
        Ok(Val { path: Some(path), k: K::Raw(v), lent: false })
    }

    /// Looks into a value.
    fn open(&self, v: Val) -> Res {
        match v.k {
            K::Raw(raw) => {
                let kind = raw["type"].as_str().unwrap_or("").trim_start_matches(['&', '*']).trim_start_matches("mut ").to_owned();
                let mut text = self.program.text(&raw);
                // `…` for us, `...` for GDB.
                if (text.contains('…') || text.contains("\"..."))
                    && let Some(p) = &v.path
                {
                    text = self.program.whole(p)?;
                }
                let plain = text.trim_start_matches('&').trim_start_matches("mut ");
                let mut read = Reader::read(plain).ok_or_else(|| format!("`{plain}` can't be looked into"))?;
                match &mut read.k {
                    K::Int(n, _) if matches!(kind.as_str(), "f32" | "f64") => read.k = K::Float(*n as f64),
                    K::Int(_, t) => *t = int_type(&kind).unwrap_or(""),
                    K::Map(m) if m.is_empty() && kind.split('<').next().unwrap_or("").ends_with("Set") => read.k = K::Set(Vec::new()),
                    _ => {}
                }
                settle(&mut read, v.path.as_deref());
                // Both variants of a `Cow` are used as what they hold.
                if kind.starts_with("alloc::borrow::Cow<")
                    && let K::Made(_, _, fields) = &mut read.k
                    && fields.len() == 1
                {
                    return Ok(fields.remove(0).1);
                }
                Ok(read)
            }
            K::Cut => {
                let path = v.path.ok_or("this lies too deep to be read")?;
                let again = self.ask(&path)?;
                self.open(again)
            }
            _ => Ok(v),
        }
    }

    fn all(&self, l: Vec<Val>) -> Result<Vec<Val>, String> {
        if l.iter().any(|v| matches!(v.k, K::Cut) && v.path.is_none()) || l.len() > MOST && matches!(l.last(), Some(Val { k: K::Cut, .. }))
        {
            return Err(format!("this has more than {MOST} entries, which are too many to go through"));
        }
        Ok(l)
    }

    /// The entries of what can be gone through.
    fn entries(&self, v: Val) -> Result<Vec<Val>, String> {
        let v = self.open(v)?;
        match v.k {
            K::List(l) | K::Set(l) => self.all(l),
            K::Map(m) => {
                self.all(m.into_iter().map(|(a, b)| if matches!(a.k, K::Cut) { a } else { K::Tuple(vec![a, b]).into() }).collect())
            }
            K::Range(Some(a), Some(b)) if b - a <= 1_000_000 => Ok((a..b).map(|n| K::Int(n, "").into()).collect()),
            K::Made(_, n, mut f) if n == "Some" => Ok(f.pop().map(|f| f.1).into_iter().collect()),
            K::Made(_, n, _) if n == "None" => Ok(Vec::new()),
            _ => Err(format!("`{}` is nothing to go through", self.brief(&v)?)),
        }
    }

    fn shown(&self, v: &Val) -> Result<String, String> {
        let each = |l: &[Val]| l.iter().map(|v| self.shown(v)).collect::<Result<Vec<_>, _>>().map(|l| l.join(", "));
        let by = if v.lent { "&" } else { "" };
        let text = match &v.k {
            K::Raw(raw) => self.program.text(raw),
            K::Cut => match &v.path {
                Some(p) => self.program.text(&self.program.ask(p)?),
                None => "…".into(),
            },
            K::Int(n, _) => n.to_string(),
            K::Float(f) => format!("{f:?}"),
            K::Bool(b) => b.to_string(),
            K::Char(c) => format!("{c:?}"),
            K::Str(s) => format!("{s:?}"),
            K::Tuple(l) if l.len() == 1 => format!("({},)", each(l)?),
            K::Tuple(l) => format!("({})", each(l)?),
            K::List(l) => match l.len() {
                n if n > 100 => format!("[{}, … {} more]", each(&l[..100])?, n - 100),
                _ => format!("[{}]", each(l)?),
            },
            K::Set(l) => format!("{{{}}}", each(l)?),
            K::Map(m) => {
                let all: Result<Vec<_>, String> = m.iter().map(|(k, v)| Ok(format!("{}: {}", self.shown(k)?, self.shown(v)?))).collect();
                format!("{{{}}}", all?.join(", "))
            }
            K::Made(_, name, fields) if fields.is_empty() => name.clone(),
            K::Made(_, name, fields) if fields[0].0 == "0" => {
                let all: Result<Vec<_>, String> = fields.iter().map(|(_, v)| self.shown(v)).collect();
                format!("{name}({})", all?.join(", "))
            }
            K::Made(_, name, fields) => {
                let all: Result<Vec<_>, String> = fields.iter().map(|(n, v)| Ok(format!("{n}: {}", self.shown(v)?))).collect();
                format!("{name} {{ {} }}", all?.join(", "))
            }
            K::Range(a, b) => {
                let n = |n: &Option<i128>| n.map_or(String::new(), |n| n.to_string());
                format!("{}..{}", n(a), n(b))
            }
            K::Closure(..) => "closure".into(),
            K::Function(f) => f.clone(),
        };
        Ok(format!("{by}{text}"))
    }

    /// For messages.
    fn brief(&self, v: &Val) -> Result<String, String> {
        let s = self.shown(v)?;
        Ok(if s.chars().count() > 80 { s.chars().take(80).chain(['…']).collect() } else { s })
    }

    /// As `{}` writes it.
    fn displayed(&self, v: Val) -> Result<String, String> {
        let v = self.open(v)?;
        Ok(match &v.k {
            K::Str(s) => s.clone(),
            K::Char(c) => c.to_string(),
            K::Float(f) => f.to_string(),
            K::Int(..) | K::Bool(_) => self.shown(&Val { lent: false, ..v.clone() })?,
            _ => return Err(format!("how `{}` is displayed is up to the program; `{{:?}}` shows its fields", self.shown(&v)?)),
        })
    }

    /// How the debugger can be told a value.
    fn written(&self, v: &Val) -> Result<String, String> {
        if let Some(p) = &v.path {
            return Ok(p.clone());
        }
        match &v.k {
            K::Int(n, _) => Ok(n.to_string()),
            K::Str(_) | K::Char(_) | K::Bool(_) | K::Float(_) => self.shown(v),
            K::Made(_, n, f) if n == "None" && f.is_empty() => Ok(n.clone()),
            K::Made(_, n, f) if n == "Some" && f.len() == 1 => Ok(format!("Some({})", self.written(&f[0].1)?)),
            K::Closure(..) | K::Function(_) => Err("a closure can't be given to a function of the program".into()),
            _ => Err(format!("`{}` is not in the program, so it can't be given to its functions", self.brief(v)?)),
        }
    }

    fn truth(&self, e: &syn::Expr) -> Result<bool, String> {
        let v = self.eval(e)?;
        self.is_true(v)
    }

    fn is_true(&self, v: Val) -> Result<bool, String> {
        match self.open(v)?.k {
            K::Bool(b) => Ok(b),
            k => Err(format!("`{}` is no `bool`", self.brief(&k.into())?)),
        }
    }

    fn number(&self, v: Val) -> Result<i128, String> {
        match self.open(v)?.k {
            K::Int(n, _) => Ok(n),
            k => Err(format!("`{}` is no whole number", self.brief(&k.into())?)),
        }
    }

    fn eval(&self, e: &syn::Expr) -> Res {
        match e {
            syn::Expr::Paren(p) => self.eval(&p.expr),
            syn::Expr::Group(p) => self.eval(&p.expr),
            syn::Expr::Lit(l) => literal(&l.lit),
            syn::Expr::Path(p) => self.path(p),
            syn::Expr::Field(f) => self.field(e, f),
            syn::Expr::Index(i) => self.index(i),
            syn::Expr::MethodCall(m) => self.method(m),
            syn::Expr::Call(c) => self.call(c),
            syn::Expr::Reference(r) => match self.eval(&r.expr)? {
                Val { path: Some(p), k: K::Raw(v), .. } => {
                    // The debugger shows more of it if it takes the reference itself.
                    Ok(self.ask(&format!("&{p}")).unwrap_or(Val { path: Some(p), k: K::Raw(v), lent: false }))
                }
                v => Ok(v),
            },
            syn::Expr::Unary(u) => self.unary(u),
            syn::Expr::Binary(b) => self.binary(b),
            syn::Expr::Cast(c) => self.cast(c),
            syn::Expr::Tuple(t) => Ok(K::Tuple(t.elems.iter().map(|e| self.eval(e)).collect::<Result<_, _>>()?).into()),
            syn::Expr::Array(a) => Ok(list(a.elems.iter().map(|e| self.eval(e)).collect::<Result<_, _>>()?)),
            syn::Expr::Range(r) => {
                let end = |e: &Option<Box<syn::Expr>>| e.as_ref().map(|e| self.eval(e).and_then(|v| self.number(v))).transpose();
                let closed = matches!(r.limits, syn::RangeLimits::Closed(_));
                Ok(K::Range(end(&r.start)?, end(&r.end)?.map(|n| n + i128::from(closed))).into())
            }
            syn::Expr::Struct(s) => {
                let mut fields = Vec::new();
                for f in &s.fields {
                    let syn::Member::Named(n) = &f.member else { return self.ask(&self.source(e)) };
                    fields.push((n.to_string(), self.eval(&f.expr)?));
                }
                let (kind, name) = made_of(&s.path);
                // The debugger can make one too, which then can be given to functions.
                let own = if self.is_plain(e) { self.ask(&self.source(e)).ok() } else { None };
                Ok(own.unwrap_or_else(|| K::Made(kind, name, fields).into()))
            }
            syn::Expr::Closure(c) => Ok(K::Closure(Box::new(c.clone()), self.names.borrow().clone()).into()),
            syn::Expr::Let(l) => {
                let v = self.eval(&l.expr)?;
                Ok(truth(self.binds(&l.pat, v)?))
            }
            syn::Expr::If(i) => self.scoped(|| {
                if self.truth(&i.cond)? {
                    return self.block(&i.then_branch);
                }
                i.else_branch.as_ref().map_or(Ok(K::Tuple(Vec::new()).into()), |(_, e)| self.eval(e))
            }),
            syn::Expr::Match(m) => {
                let v = self.eval(&m.expr)?;
                for arm in &m.arms {
                    let done = self.scoped(|| {
                        let fits = self.binds(&arm.pat, v.clone())?;
                        if fits { self.eval(&arm.body).map(Some) } else { Ok(None) }
                    })?;
                    if let Some(v) = done {
                        return Ok(v);
                    }
                }
                Err("no arm of the `match` fits".into())
            }
            syn::Expr::Assign(a) => self.assign(&a.left, self.eval(&a.right)?),
            syn::Expr::ForLoop(f) => {
                for v in self.entries(self.eval(&f.expr)?)? {
                    self.scoped(|| {
                        self.binds(&f.pat, v)?;
                        self.block(&f.body)
                    })?;
                }
                Ok(K::Tuple(Vec::new()).into())
            }
            syn::Expr::While(_) | syn::Expr::Loop(_) | syn::Expr::Break(_) | syn::Expr::Continue(_) | syn::Expr::Return(_) => {
                Err(format!("`{}` can't be worked out here; `for` can", self.source(e).split([' ', '{']).next().unwrap_or("")))
            }
            syn::Expr::Block(b) => self.scoped(|| self.block(&b.block)),
            syn::Expr::Macro(m) => self.macro_(&m.mac),
            _ => self.ask(&self.source(e)),
        }
    }

    /// Runs with names that are gone afterwards.
    fn scoped<T>(&self, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let before = self.names.borrow().len();
        let r = f();
        self.names.borrow_mut().truncate(before);
        r
    }

    fn block(&self, b: &syn::Block) -> Res {
        let mut last = K::Tuple(Vec::new()).into();
        for s in &b.stmts {
            last = match s {
                syn::Stmt::Expr(e, None) => self.eval(e)?,
                syn::Stmt::Expr(e, Some(_)) => {
                    self.eval(e)?;
                    K::Tuple(Vec::new()).into()
                }
                syn::Stmt::Local(l) if l.init.as_ref().is_some_and(|i| i.diverge.is_none()) => {
                    let v = self.eval(&l.init.as_ref().expect("looked at").expr)?;
                    self.binds(&l.pat, v)?;
                    K::Tuple(Vec::new()).into()
                }
                s => return Err(format!("`{}` can't be worked out here", self.source(s))),
            };
        }
        Ok(last)
    }

    /// Whether the debugger can be asked for all of it: no names of ours, and nothing in it that runs.
    fn is_plain(&self, e: &syn::Expr) -> bool {
        match e {
            syn::Expr::Path(p) => p.path.get_ident().is_none_or(|i| self.known(&i.to_string()).is_none()),
            syn::Expr::Field(f) => self.is_plain(&f.base),
            syn::Expr::Paren(p) => self.is_plain(&p.expr),
            syn::Expr::Struct(s) => s.fields.iter().all(|f| self.is_plain(&f.expr)),
            syn::Expr::Lit(_) => true,
            _ => false,
        }
    }

    fn path(&self, p: &syn::ExprPath) -> Res {
        if let Some(v) = p.path.get_ident().and_then(|i| self.known(&i.to_string())) {
            return Ok(v);
        }
        let (kind, name) = made_of(&p.path);
        if name == "None" && kind.as_deref().is_none_or(|k| k == "Option") {
            return Ok(none());
        }
        let why = match self.ask(&self.source(p)) {
            // GDB takes the type of a variant for a value in some versions.
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        if kind.is_some() && int_type(kind.as_deref().unwrap_or("")).is_some() && matches!(name.as_str(), "MAX" | "MIN") {
            let (k, from, to) = INTS.iter().find(|(k, ..)| Some(*k) == kind.as_deref()).expect("looked at");
            return Ok(K::Int(if name == "MAX" { *to } else { *from }, k).into());
        }
        match (kind.as_deref(), name.as_str()) {
            (Some("f64"), "MAX") => return Ok(K::Float(f64::MAX).into()),
            (Some("f64"), "MIN") => return Ok(K::Float(f64::MIN).into()),
            (Some("f64"), "EPSILON") => return Ok(K::Float(f64::EPSILON).into()),
            (Some("f32"), "MAX") => return Ok(K::Float(f32::MAX.into()).into()),
            (Some("f32"), "MIN") => return Ok(K::Float(f32::MIN.into()).into()),
            (Some("f32"), "EPSILON") => return Ok(K::Float(f32::EPSILON.into()).into()),
            (Some("f32" | "f64"), "INFINITY") => return Ok(K::Float(f64::INFINITY).into()),
            (Some("f32" | "f64"), "NAN") => return Ok(K::Float(f64::NAN).into()),
            _ => {}
        }
        let is_variant = kind.as_ref().is_some_and(|k| k.starts_with(char::is_uppercase)) && name.starts_with(char::is_uppercase);
        // `MAX_SIZE` is a constant.
        if is_variant && (name.len() == 1 || name.chars().any(char::is_lowercase)) {
            return Ok(K::Made(kind, name, Vec::new()).into());
        }
        Err(why)
    }

    fn field(&self, e: &syn::Expr, f: &syn::ExprField) -> Res {
        if self.is_plain(e) {
            return self.ask(&self.source(e));
        }
        let name = match &f.member {
            syn::Member::Named(n) => n.to_string(),
            syn::Member::Unnamed(n) => n.index.to_string(),
        };
        let v = self.eval(&f.base)?;
        if let (Some(p), K::Raw(_)) = (&v.path, &v.k)
            && let Ok(v) = self.ask(&format!("{p}.{name}"))
        {
            return Ok(v);
        }
        self.part(v, &name)
    }

    fn part(&self, v: Val, name: &str) -> Res {
        let v = self.open(v)?;
        let shown = self.brief(&v)?;
        let found = match v.k {
            K::Tuple(l) => name.parse::<usize>().ok().and_then(|i| l.into_iter().nth(i)),
            K::Made(_, _, f) => f.into_iter().find(|(n, _)| n == name).map(|(_, v)| v),
            _ => None,
        };
        found.ok_or_else(|| format!("`{shown}` has no field `{name}`"))
    }

    fn index(&self, i: &syn::ExprIndex) -> Res {
        let v = self.eval(&i.expr)?;
        let at = self.eval(&i.index)?;
        let at = self.open(at)?;
        let outside = |n: i128, len: usize| {
            format!("index {n} is outside: there {}", if len == 1 { "is 1 entry".into() } else { format!("are {len} entries") })
        };
        if let (Some(p), K::Raw(raw), K::Int(n, _)) = (&v.path, &v.k, &at.k)
            && !raw["type"].as_str().is_some_and(|t| t.contains("Map<"))
        {
            // Debuggers read behind the end of a slice too.
            let len = self.ask(&format!("{p}.len()")).and_then(|v| self.number(v)).ok().and_then(|n| usize::try_from(n).ok());
            if let Some(len) = len.filter(|len| usize::try_from(*n).is_ok_and(|n| n >= *len)) {
                return Err(outside(*n, len));
            }
            if let Ok(v) = self.ask(&format!("{p}[{n}]")) {
                return Ok(v);
            }
        }
        let v = match self.json(&v) {
            Some(j) => {
                let key = at.k;
                return Ok(match (j.k, key) {
                    (K::Map(m), k @ K::Str(_)) => self.found(m, &k.into())?.unwrap_or_else(null),
                    (K::List(l), K::Int(n, _)) => usize::try_from(n).ok().and_then(|n| l.into_iter().nth(n)).unwrap_or_else(null),
                    _ => null(),
                });
            }
            None => self.open(v)?,
        };
        // One that only wraps a list or a map mostly gives the entries of that.
        let v = match v.k {
            K::Made(_, _, mut fields) if fields.len() == 1 && !fields[0].0.starts_with('_') => self.open(fields.remove(0).1)?,
            _ => v,
        };
        match (v.k, at.k) {
            (K::List(l), K::Int(n, _)) => {
                let len = l.len();
                usize::try_from(n).ok().and_then(|n| l.into_iter().nth(n)).ok_or_else(|| outside(n, len))
            }
            (K::List(l), K::Range(a, b)) => {
                let (from, to) = (a.unwrap_or(0), b.unwrap_or(l.len() as i128));
                let part = (0..=to).contains(&from).then(|| l.get(from as usize..to as usize)).flatten();
                Ok(list(part.ok_or_else(|| outside(to, l.len()))?.to_vec()))
            }
            (K::Str(s), K::Range(a, b)) => {
                let (from, to) = (a.unwrap_or(0), b.unwrap_or(s.len() as i128));
                let part = (0..=to).contains(&from).then(|| s.get(from as usize..to as usize)).flatten();
                Ok(string(part.ok_or("the ends are outside of the string or inside of a letter")?))
            }
            (K::Map(m), k) => self.found(m, &k.into())?.ok_or_else(|| "the map has no such key".into()),
            (k, _) => Err(format!("`{}` has no entries by number", self.brief(&k.into())?)),
        }
    }

    /// What a `serde_json::Value` holds.
    fn json(&self, v: &Val) -> Option<Val> {
        let is = |v: &Val| match &v.k {
            K::Raw(raw) => raw["type"].as_str().is_some_and(|t| t.ends_with("serde_json::value::Value")),
            K::Made(kind, ..) => kind.as_deref().is_none_or(|k| k == "Value"),
            _ => false,
        };
        let read = self.open(v.clone()).ok()?;
        let K::Made(_, name, fields) = &read.k else { return None };
        let held = match (name.as_str(), &fields[..]) {
            ("Null", []) => K::Tuple(Vec::new()).into(),
            ("Array" | "Object" | "String" | "Number" | "Bool", [(_, v)]) => v.clone(),
            _ => return None,
        };
        // Other types can have such variants; the debugger knows which one it is.
        let whole = if let (K::Made(..), Some(p)) = (&v.k, &v.path) { self.ask(p).ok() } else { None };
        if !is(whole.as_ref().unwrap_or(v)) {
            return None;
        }
        self.open(held).ok().filter(|v| !matches!(v.k, K::Made(..) | K::Raw(_)))
    }

    /// The methods of a `serde_json::Value`.
    fn of_json(&self, v: &Val, name: &str, args: &[Val]) -> Result<Option<Val>, String> {
        let Some(j) = self.json(v) else { return Ok(None) };
        let whole = |low: i128, high: i128| matches!(j.k, K::Int(n, _) if (low..=high).contains(&n));
        let (i64s, u64s) = (whole(i64::MIN.into(), i64::MAX.into()), whole(0, u64::MAX.into()));
        let when = |is: bool| if is { some(j.clone()) } else { none() };
        Ok(Some(match name {
            "is_null" => truth(matches!(&j.k, K::Tuple(t) if t.is_empty())),
            "is_array" => truth(matches!(j.k, K::List(_))),
            "is_object" => truth(matches!(j.k, K::Map(_))),
            "is_string" => truth(matches!(j.k, K::Str(_))),
            "is_number" => truth(matches!(j.k, K::Int(..) | K::Float(_))),
            "is_boolean" => truth(matches!(j.k, K::Bool(_))),
            "is_i64" => truth(i64s),
            "is_u64" => truth(u64s),
            "is_f64" => truth(matches!(j.k, K::Float(_))),
            "as_null" => when(matches!(&j.k, K::Tuple(t) if t.is_empty())),
            "as_array" => when(matches!(j.k, K::List(_))),
            "as_object" => when(matches!(j.k, K::Map(_))),
            "as_str" => when(matches!(j.k, K::Str(_))),
            "as_bool" => when(matches!(j.k, K::Bool(_))),
            "as_i64" => when(i64s),
            "as_u64" => when(u64s),
            "as_f64" => match j.k {
                K::Int(n, _) => some(K::Float(n as f64).into()),
                K::Float(_) => some(j),
                _ => none(),
            },
            "get" => {
                let key = self.open(args.first().cloned().ok_or("`get` wants a key or a number")?)?;
                match (j.k, &key.k) {
                    (K::Map(m), K::Str(_)) => self.found(m, &key)?.map_or_else(none, some),
                    (K::List(l), K::Int(n, _)) => usize::try_from(*n).ok().and_then(|n| l.into_iter().nth(n)).map_or_else(none, some),
                    _ => none(),
                }
            }
            _ => {
                let K::Str(path) = self.open(args.first().cloned().ok_or("`pointer` wants a path")?)?.k else { return Ok(None) };
                let mut at = v.clone();
                for step in path.split('/').skip(1).map(|s| s.replace("~1", "/").replace("~0", "~")) {
                    let next = match self.json(&at).map(|j| j.k) {
                        Some(K::Map(m)) => self.found(m, &string(&step))?,
                        Some(K::List(l)) => step.parse().ok().and_then(|n: usize| l.into_iter().nth(n)),
                        _ => None,
                    };
                    let Some(next) = next else { return Ok(Some(none())) };
                    at = next;
                }
                some(at)
            }
        }))
    }

    fn found(&self, m: Vec<(Val, Val)>, key: &Val) -> Result<Option<Val>, String> {
        let mut cut = false;
        for (k, v) in m {
            if matches!(k.k, K::Cut) {
                cut = true;
            } else if self.same(&k, key)? {
                return Ok(Some(v));
            }
        }
        if cut { Err(format!("it is not among the first {MOST} entries of the map, and there are more")) } else { Ok(None) }
    }

    fn unary(&self, u: &syn::ExprUnary) -> Res {
        if let syn::UnOp::Deref(_) = u.op {
            let v = self.eval(&u.expr)?;
            return Ok(match (&v.path, &v.k) {
                (Some(p), K::Raw(raw)) => {
                    let guard = raw["type"].as_str().is_some_and(|t| t.starts_with("std::") && t.contains("Guard<"));
                    if guard { self.open(v)? } else { self.ask(&format!("*{p}")).unwrap_or(v) }
                }
                _ => Val { lent: false, ..v },
            });
        }
        let v = self.eval(&u.expr)?;
        let v = self.open(v)?;
        match (&u.op, v.k) {
            (syn::UnOp::Not(_), K::Bool(b)) => Ok(truth(!b)),
            (syn::UnOp::Not(_), K::Int(n, t)) => Ok(K::Int(if t.starts_with('u') { wrapped(!n, t) } else { !n }, t).into()),
            (syn::UnOp::Neg(_), K::Int(_, t)) if t.starts_with('u') => Err(format!("`{t}` has no negative values")),
            (syn::UnOp::Neg(_), K::Int(n, t)) => Ok(K::Int(-n, t).into()),
            (syn::UnOp::Neg(_), K::Float(f)) => Ok(K::Float(-f).into()),
            (_, k) => Err(format!("`{}` takes no such sign", self.brief(&k.into())?)),
        }
    }

    /// Gives one of our own names another value.
    fn assign(&self, to: &syn::Expr, v: Val) -> Res {
        let name = if let syn::Expr::Path(p) = to { p.path.get_ident().map(ToString::to_string) } else { None };
        let mut names = self.names.borrow_mut();
        let Some(i) = name.and_then(|n| names.iter().rposition(|(m, _)| *m == n)) else {
            return Err("only names declared in the expression can be changed inside of it".into());
        };
        if i < self.copied.get() {
            return Err("a closure can't change what is outside of it here".into());
        }
        names[i].1 = v;
        Ok(K::Tuple(Vec::new()).into())
    }

    fn binary(&self, b: &syn::ExprBinary) -> Res {
        use syn::BinOp::*;
        match b.op {
            And(_) => return Ok(truth(self.truth(&b.left)? && self.truth(&b.right)?)),
            Or(_) => return Ok(truth(self.truth(&b.left)? || self.truth(&b.right)?)),
            _ => {}
        }
        let (l, r) = (self.eval(&b.left)?, self.eval(&b.right)?);
        if is_assigning(&b.op) {
            let op = b.op.to_token_text();
            return self.assign(&b.left, self.calculate(op.trim_end_matches('='), l, r)?);
        }
        match b.op {
            Eq(_) => return self.same(&l, &r).map(truth),
            Ne(_) => return self.same(&l, &r).map(|s| truth(!s)),
            Lt(_) | Le(_) | Gt(_) | Ge(_) => {
                let o = self.order(&l, &r)?;
                return Ok(truth(match b.op {
                    Lt(_) => o == Some(Ordering::Less),
                    Le(_) => o.is_some_and(Ordering::is_le),
                    Gt(_) => o == Some(Ordering::Greater),
                    _ => o.is_some_and(Ordering::is_ge),
                }));
            }
            _ => {}
        }
        self.calculate(&b.op.to_token_text(), l, r)
    }

    fn calculate(&self, op: &str, l: Val, r: Val) -> Res {
        let (l, r) = (self.open(l)?, self.open(r)?);
        match (l.k, r.k) {
            (K::Int(a, t), K::Int(b, u)) => {
                let shift = matches!(op, "<<" | ">>");
                if !shift && !t.is_empty() && !u.is_empty() && t != u {
                    return Err(format!("`{t}` and `{u}` don't mix; one needs `as`"));
                }
                let t = if t.is_empty() && !shift { u } else { t };
                let n = calculated(op, a, b).ok_or_else(|| {
                    if b == 0 { "division by zero".to_owned() } else { format!("`{a} {op} {b}` goes beyond the largest number") }
                })?;
                let n = if op == "<<" { wrapped(n, t) } else { n };
                if !fits(n, t) {
                    return Err(format!("`{a} {op} {b}` is {n}, which is outside of `{t}`: the program would panic or wrap around"));
                }
                Ok(K::Int(n, t).into())
            }
            (K::Bool(a), K::Bool(b)) => match op {
                "&" => Ok(truth(a & b)),
                "|" => Ok(truth(a | b)),
                "^" => Ok(truth(a ^ b)),
                _ => Err(format!("`bool` knows no `{op}`")),
            },
            (K::Str(a), K::Str(b)) if op == "+" => Ok(string(a + &b)),
            (a, b) => {
                let (Some(x), Some(y)) = (float(&a), float(&b)) else {
                    return Err(format!("`{}` {op} `{}` can't be worked out here", self.brief(&a.into())?, self.shown(&b.into())?));
                };
                Ok(K::Float(match op {
                    "+" => x + y,
                    "-" => x - y,
                    "*" => x * y,
                    "/" => x / y,
                    "%" => x % y,
                    _ => return Err(format!("`{op}` is not for floating numbers")),
                })
                .into())
            }
        }
    }

    fn same(&self, a: &Val, b: &Val) -> Result<bool, String> {
        // One type can have a variant called like that of another.
        for (a, b) in [(a, b), (b, a)] {
            if let (K::Made(Some(kind), ..), K::Raw(v)) = (&a.k, &b.k)
                && let Some(other) = v["type"].as_str()
            {
                let other = super::value::bare(other.trim_start_matches(['&', '*']).trim_start_matches("mut "));
                if kind != "Self" && !other.is_empty() && other != kind && !AROUND.contains(&other) {
                    return Err(format!("`{kind}` and `{other}` are different types"));
                }
            }
        }
        let plain = |k: &K| matches!(k, K::Int(..) | K::Float(_) | K::Str(_) | K::Bool(_));
        let (mut a, mut b) = (self.open(a.clone())?, self.open(b.clone())?);
        // `v["name"] == "x"` holds for JSON.
        if plain(&a.k) && matches!(b.k, K::Made(..)) {
            b = self.json(&b).filter(|j| plain(&j.k)).unwrap_or(b);
        } else if plain(&b.k) && matches!(a.k, K::Made(..)) {
            a = self.json(&a).filter(|j| plain(&j.k)).unwrap_or(a);
        }
        let each = |a: &[Val], b: &[Val]| -> Result<bool, String> {
            for (a, b) in a.iter().zip(b) {
                if !self.same(a, b)? {
                    return Ok(false);
                }
            }
            Ok(a.len() == b.len())
        };
        Ok(match (&a.k, &b.k) {
            (K::Int(a, _), K::Int(b, _)) => a == b,
            (K::Bool(a), K::Bool(b)) => a == b,
            (K::Char(a), K::Char(b)) => a == b,
            (K::Str(a), K::Str(b)) => a == b,
            (K::Tuple(a), K::Tuple(b)) | (K::List(a), K::List(b)) => {
                self.all(a.clone())?;
                each(a, b)?
            }
            (K::Set(a), K::Set(b)) => {
                for x in self.all(a.clone())? {
                    if !self.has(b, &x)? {
                        return Ok(false);
                    }
                }
                a.len() == b.len()
            }
            (K::Map(a), K::Map(b)) => {
                for (k, v) in a {
                    match self.found(b.clone(), k)? {
                        Some(w) if self.same(v, &w)? => {}
                        _ => return Ok(false),
                    }
                }
                a.len() == b.len()
            }
            (K::Made(_, n, a), K::Made(_, m, b)) => {
                if n != m || a.len() != b.len() {
                    return Ok(false);
                }
                for (name, v) in a {
                    let Some((_, w)) = b.iter().find(|(n, _)| n == name) else { return Ok(false) };
                    if !self.same(v, w)? {
                        return Ok(false);
                    }
                }
                true
            }
            (x, y) => match (float(x), float(y)) {
                (Some(x), Some(y)) => x == y,
                _ => return Err(format!("`{}` and `{}` can't be compared", self.brief(&a)?, self.shown(&b)?)),
            },
        })
    }

    fn has(&self, l: &[Val], v: &Val) -> Result<bool, String> {
        for x in l {
            if self.same(x, v)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn order(&self, a: &Val, b: &Val) -> Result<Option<Ordering>, String> {
        let (a, b) = (self.open(a.clone())?, self.open(b.clone())?);
        Ok(match (&a.k, &b.k) {
            (K::Int(a, _), K::Int(b, _)) => Some(a.cmp(b)),
            (K::Bool(a), K::Bool(b)) => Some(a.cmp(b)),
            (K::Char(a), K::Char(b)) => Some(a.cmp(b)),
            (K::Str(a), K::Str(b)) => Some(a.cmp(b)),
            (K::Tuple(a), K::Tuple(b)) | (K::List(a), K::List(b)) => {
                for (a, b) in self.all(a.clone())?.iter().zip(b) {
                    match self.order(a, b)? {
                        Some(Ordering::Equal) => {}
                        o => return Ok(o),
                    }
                }
                Some(a.len().cmp(&b.len()))
            }
            (K::Made(_, n, a), K::Made(_, m, b)) if matches!(n.as_str(), "Some" | "None") => match (a.first(), b.first()) {
                (Some((_, a)), Some((_, b))) => self.order(a, b)?,
                _ if matches!(m.as_str(), "Some" | "None") => Some(a.len().cmp(&b.len())),
                _ => None,
            },
            (x, y) => match (float(x), float(y)) {
                (Some(x), Some(y)) => x.partial_cmp(&y),
                _ => {
                    return Err(format!("which of `{}` and `{}` is larger is up to the program", self.brief(&a)?, self.shown(&b)?));
                }
            },
        })
    }

    fn cast(&self, c: &syn::ExprCast) -> Res {
        let to = self.source(&*c.ty);
        let v = self.eval(&c.expr)?;
        let v = self.open(v)?;
        let int = int_type(&to);
        Ok(match (v.k, int) {
            (K::Int(n, _), Some(t)) => K::Int(wrapped(n, t), t).into(),
            (K::Int(n, _), _) if matches!(to.as_str(), "f32" | "f64") => K::Float(n as f64).into(),
            (K::Int(n, _), _) if to == "char" => K::Char(u8::try_from(n).map_err(|_| "only `u8` can become a `char`")? as char).into(),
            (K::Float(f), Some(t)) => {
                let (_, from, to) = INTS.iter().find(|(k, ..)| *k == t).expect("looked at");
                K::Int((f as i128).clamp(*from, *to), t).into()
            }
            (K::Float(f), _) if to == "f32" => K::Float(f64::from(f as f32)).into(),
            (K::Float(f), _) if to == "f64" => K::Float(f).into(),
            (K::Bool(b), Some(t)) => K::Int(i128::from(b), t).into(),
            (K::Char(c), Some(t)) => K::Int(wrapped(c as i128, t), t).into(),
            _ => return self.ask(&self.source(c)),
        })
    }

    /// Whether a value has the form of a pattern. Names in it stand for its parts from then on.
    fn binds(&self, p: &syn::Pat, v: Val) -> Result<bool, String> {
        let parts = |pats: Vec<&syn::Pat>, vals: Vec<Val>| -> Result<bool, String> {
            let rest = pats.iter().position(|p| matches!(p, syn::Pat::Rest(_)));
            if rest.is_none() && pats.len() != vals.len() || vals.len() + 1 < pats.len() {
                return Ok(false);
            }
            let skip = vals.len() + 1 - pats.len().min(vals.len() + 1);
            for (i, p) in pats.iter().enumerate().filter(|(i, _)| Some(*i) != rest) {
                let at = if rest.is_some_and(|r| i > r) { i + skip - 1 } else { i };
                if !self.binds(p, vals[at].clone())? {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        Ok(match p {
            syn::Pat::Wild(_) | syn::Pat::Rest(_) => true,
            syn::Pat::Guard(g) => self.binds(&g.pat, v)? && self.truth(&g.guard)?,
            syn::Pat::Paren(p) => self.binds(&p.pat, v)?,
            syn::Pat::Type(t) => self.binds(&t.pat, v)?,
            syn::Pat::Reference(r) => self.binds(&r.pat, v)?,
            syn::Pat::Ident(i) if i.subpat.is_none() && i.ident == "None" => self.same(&v, &none())?,
            syn::Pat::Ident(i) => {
                let name = i.ident.to_string();
                if i.subpat.is_none() && name.starts_with(char::is_uppercase) {
                    let other = self.ask(&name).unwrap_or_else(|_| K::Made(None, name, Vec::new()).into());
                    return self.same(&v, &other);
                }
                self.names.borrow_mut().push((name, v.clone()));
                i.subpat.as_ref().map_or(Ok(true), |(_, p)| self.binds(p, v))?
            }
            syn::Pat::Lit(l) => self.same(&v, &literal(&l.lit)?)?,
            syn::Pat::Range(r) => {
                let end = |e: &Option<Box<syn::Expr>>| e.as_ref().map(|e| self.eval(e)).transpose();
                let from = end(&r.start)?.map_or(Ok(true), |a| self.order(&a, &v).map(|o| o.is_some_and(Ordering::is_le)))?;
                let closed = matches!(r.limits, syn::RangeLimits::Closed(_));
                let below = |o: Option<Ordering>| o == Some(Ordering::Less) || closed && o == Some(Ordering::Equal);
                from && end(&r.end)?.map_or(Ok(true), |b| self.order(&v, &b).map(below))?
            }
            syn::Pat::Or(o) => {
                for p in &o.cases {
                    if self.binds(p, v.clone())? {
                        return Ok(true);
                    }
                }
                false
            }
            syn::Pat::Tuple(t) => match self.open(v)?.k {
                K::Tuple(l) => parts(t.elems.iter().collect(), l)?,
                _ => false,
            },
            syn::Pat::Slice(t) => match self.open(v)?.k {
                K::List(l) => parts(t.elems.iter().collect(), self.all(l)?)?,
                _ => false,
            },
            syn::Pat::TupleStruct(t) => {
                let (_, name) = made_of(&t.path);
                match self.open(v)?.k {
                    K::Made(_, n, f) if n == name => parts(t.elems.iter().collect(), f.into_iter().map(|f| f.1).collect())?,
                    _ => false,
                }
            }
            syn::Pat::Struct(s) => {
                let (_, name) = made_of(&s.path);
                let K::Made(_, n, fields) = self.open(v)?.k else { return Ok(false) };
                if n != name {
                    return Ok(false);
                }
                for f in &s.fields {
                    let called = match &f.member {
                        syn::Member::Named(n) => n.to_string(),
                        syn::Member::Unnamed(n) => n.index.to_string(),
                    };
                    let (_, v) = fields.iter().find(|(n, _)| *n == called).ok_or_else(|| format!("`{n}` has no field `{called}`"))?;
                    if !self.binds(&f.pat, v.clone())? {
                        return Ok(false);
                    }
                }
                true
            }
            syn::Pat::Path(p) => {
                let other = self.path(p)?;
                self.same(&v, &other)?
            }
            p => return Err(format!("the pattern `{}` can't be worked out here", self.source(p))),
        })
    }

    fn macro_(&self, m: &syn::Macro) -> Res {
        let name = m.path.segments.last().map(|s| s.ident.to_string()).unwrap_or_default();
        let list_of = syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated;
        match name.as_str() {
            "matches" => {
                let (e, p, guard) = m
                    .parse_body_with(|i: syn::parse::ParseStream| {
                        let e: syn::Expr = i.parse()?;
                        i.parse::<syn::Token![,]>()?;
                        let p = syn::Pat::parse_multi_with_leading_vert(i)?;
                        let guard = if i.peek(syn::Token![if]) {
                            i.parse::<syn::Token![if]>()?;
                            Some(i.parse::<syn::Expr>()?)
                        } else {
                            None
                        };
                        i.parse::<Option<syn::Token![,]>>()?;
                        Ok((e, p, guard))
                    })
                    .map_err(|e| e.to_string())?;
                let v = self.eval(&e)?;
                self.scoped(|| Ok(truth(self.binds(&p, v)? && guard.map_or(Ok(true), |g| self.truth(&g))?)))
            }
            "vec" => {
                let all = m.parse_body_with(list_of).map_err(|e| e.to_string())?;
                Ok(list(all.iter().map(|e| self.eval(e)).collect::<Result<_, _>>()?))
            }
            "format" => {
                let all = m.parse_body_with(list_of).map_err(|e| e.to_string())?;
                let mut all = all.iter();
                let Some(syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. })) = all.next() else {
                    return Err("`format!` begins with a text".into());
                };
                self.format(&s.value(), all.map(|e| self.eval(e)).collect::<Result<_, _>>()?).map(string)
            }
            _ => Err(format!("the macro `{name}!` can't be worked out here")),
        }
    }

    fn format(&self, text: &str, given: Vec<Val>) -> Result<String, String> {
        let (mut out, mut rest, mut next) = (String::new(), text, given.into_iter());
        while let Some(i) = rest.find(['{', '}']) {
            out.push_str(&rest[..i]);
            let double = &rest[i..i + 1];
            if rest[i + 1..].starts_with(double) {
                out.push_str(double);
                rest = &rest[i + 2..];
                continue;
            }
            let (inside, after) = rest[i + 1..].split_once('}').ok_or("a bracket in the text is not closed")?;
            rest = after;
            let (name, how) = inside.split_once(':').unwrap_or((inside, ""));
            let v = if name.is_empty() {
                next.next().ok_or("the text has more places than there are values")?
            } else {
                self.known(name).map_or_else(|| self.ask(name), Ok)?
            };
            out.push_str(&match how {
                "" => self.displayed(v)?,
                "?" | "#?" => self.shown(&v)?,
                _ => return Err(format!("only `{{}}` and `{{:?}}` can be worked out here, not `{{{inside}}}`")),
            });
        }
        Ok(out + rest)
    }

    fn call(&self, c: &syn::ExprCall) -> Res {
        if let syn::Expr::Path(p) = &*c.func {
            let (kind, name) = made_of(&p.path);
            if let Some(f) = p.path.get_ident().and_then(|i| self.known(&i.to_string())) {
                return self.apply(&f, c.args.iter().map(|a| self.eval(a)).collect::<Result<_, _>>()?);
            }
            if name.starts_with(char::is_uppercase) {
                let args: Vec<Val> = c.args.iter().map(|a| self.eval(a)).collect::<Result<_, _>>()?;
                let fields = args.into_iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect();
                let kind = if matches!(name.as_str(), "Some" | "Ok" | "Err") { None } else { kind };
                return Ok(K::Made(kind, name, fields).into());
            }
            if name == "new" && c.args.is_empty() {
                match kind.as_deref() {
                    Some("String") => return Ok(string("")),
                    Some("Vec" | "VecDeque") => return Ok(list(Vec::new())),
                    _ => {}
                }
            }
            if name == "from" && kind.as_deref() == Some("String") && c.args.len() == 1 {
                let v = self.eval(&c.args[0])?;
                return self.open(v);
            }
        }
        let args = self.arguments(&c.args)?;
        self.ask(&format!("{}({args})", self.source(&*c.func)))
    }

    /// Arguments for a function of the program.
    fn arguments(&self, args: &syn::punctuated::Punctuated<syn::Expr, syn::Token![,]>) -> Result<String, String> {
        let one = |a: &syn::Expr| {
            // What stands there can be read as it is.
            if self.is_plain(a) || matches!(a, syn::Expr::Reference(r) if self.is_plain(&r.expr)) {
                return Ok(self.source(a));
            }
            let v = self.eval(a)?;
            let v = if v.path.is_some() { v } else { self.open(v)? };
            // Of what is in the program the reference was taken already.
            let bare = matches!(a, syn::Expr::Reference(_)) && !v.path.as_deref().is_some_and(|p| p.starts_with('&'));
            Ok(format!("{}{}", if bare { "&" } else { "" }, self.written(&v)?))
        };
        Ok(args.iter().map(one).collect::<Result<Vec<String>, String>>()?.join(", "))
    }

    fn apply(&self, f: &Val, args: Vec<Val>) -> Res {
        match &f.k {
            K::Closure(c, around) => {
                let before = self.names.replace(around.clone());
                let copied = self.copied.replace(around.len());
                let r = (|| {
                    for (p, v) in c.inputs.iter().zip(args) {
                        self.binds(p, v)?;
                    }
                    self.eval(&c.body)
                })();
                self.names.replace(before);
                self.copied.set(copied);
                r
            }
            K::Function(path) => {
                let name = path.rsplit("::").next().unwrap_or("");
                if name.starts_with(char::is_uppercase) {
                    let fields = args.into_iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect();
                    return Ok(K::Made(None, name.into(), fields).into());
                }
                let mut args = args.into_iter();
                let first = args.next().ok_or("the function wants a value")?;
                let library = self.open(first.clone()).ok().map(|v| self.library(v, name, args.clone().collect()));
                if let Some(Ok(Some(v))) = library {
                    return Ok(v);
                }
                let all = [first].into_iter().chain(args).map(|v| self.written(&v)).collect::<Result<Vec<_>, _>>()?;
                // As a method it takes what is there or a reference to it.
                if path.contains("::")
                    && let Ok(v) = self.ask(&format!("{}.{name}({})", all[0], all[1..].join(", ")))
                {
                    return Ok(v);
                }
                self.ask(&format!("{path}({})", all.join(", ")))
            }
            // One of the program's own.
            K::Raw(_) if f.path.is_some() => {
                let all = args.iter().map(|v| self.written(v)).collect::<Result<Vec<_>, _>>()?;
                self.ask(&format!("{}({})", f.path.as_deref().unwrap_or(""), all.join(", ")))
            }
            _ => Err("this is no closure".into()),
        }
    }

    fn method(&self, m: &syn::ExprMethodCall) -> Res {
        let name = m.method.to_string();
        let v = self.eval(&m.receiver)?;
        let kind = match &v.k {
            K::Raw(raw) => raw["type"].as_str().unwrap_or("").trim_start_matches(['&', '*']).trim_start_matches("mut ").to_owned(),
            _ => String::new(),
        };
        let own = match &v.k {
            K::Raw(_) => {
                let of_library = ["alloc::", "core::", "std::", "hashbrown::", "[", "("].iter().any(|p| kind.starts_with(p));
                !(of_library || matches!(kind.as_str(), "str" | "f32" | "f64" | "bool" | "char") || int_type(&kind).is_some())
            }
            K::Made(_, n, _) => !matches!(n.as_str(), "Some" | "None" | "Ok" | "Err"),
            _ => false,
        };
        // A lock is passed through, so there is no `Ok` around what it holds.
        let locks = |e: &syn::Expr| matches!(e, syn::Expr::MethodCall(m) if m.args.is_empty() && matches!(m.method.to_string().as_str(), "lock" | "read" | "write" | "try_lock"));
        if matches!(name.as_str(), "unwrap" | "expect") && locks(&m.receiver) && !matches!(v.k, K::Raw(_)) {
            return Ok(v);
        }
        // Same names everywhere, and nothing to run for them.
        let passes = matches!(name.as_str(), "clone" | "borrow" | "as_ref" | "to_owned" | "borrow_mut" | "as_mut") && m.args.is_empty();
        let given = || -> Result<Vec<Val>, String> {
            let mut args = Vec::new();
            for a in &m.args {
                args.push(match a {
                    syn::Expr::Path(p) if p.path.segments.len() > 1 || p.path.get_ident().is_some_and(|i| i == "Some" || i == "Ok") => {
                        self.eval(a).ok().filter(|v| matches!(v.k, K::Raw(_))).unwrap_or(K::Function(self.source(a)).into())
                    }
                    a => self.eval(a)?,
                });
            }
            Ok(args)
        };
        if own
            && OF_JSON.contains(&name.as_str())
            && let Some(v) = self.of_json(&v, &name, &given()?)?
        {
            return Ok(v);
        }
        if !own {
            let args = given()?;
            // `parse::<u8>()`.
            let turbofish = m.turbofish.as_ref().and_then(|t| t.args.first()).map(|a| self.source(a));
            if name == "parse"
                && let K::Str(s) = &self.open(v.clone())?.k
            {
                return parsed(s, turbofish.as_deref().unwrap_or(""));
            }
            if name == "collect" && turbofish.as_deref().is_some_and(|t| t.starts_with("String")) {
                let all: Result<Vec<String>, String> = self.entries(v)?.into_iter().map(|v| self.displayed(v)).collect();
                return Ok(string(all?.concat()));
            }
            // What can't be looked into may still have methods in the program.
            if kind.contains("path::Path")
                && let K::Str(p) = &self.open(v.clone())?.k
                && let Some(v) = of_path(p, &name, args.first().map(|a| self.open(a.clone())).transpose()?)
            {
                return Ok(v);
            }
            let looked = self.open(v.clone()).map(|v| self.library(v, &name, args));
            match looked {
                Ok(Ok(Some(v))) => return Ok(v),
                Ok(Err(why)) => return Err(why),
                Err(why) if v.path.is_none() || m.args.iter().any(|a| matches!(a, syn::Expr::Closure(_))) => return Err(why),
                Ok(Ok(None)) if v.path.is_none() && !matches!(v.k, K::Str(_)) => {
                    return Err(format!("`{name}` can't be worked out here for `{}`", self.brief(&v)?));
                }
                _ => {}
            }
        }
        let way = self.written(&v)?;
        let turbofish = m.turbofish.as_ref().map(|t| self.source(t)).unwrap_or_default();
        let r = self.arguments(&m.args).and_then(|args| self.ask(&format!("{way}.{name}{turbofish}({args})")));
        if r.is_err() && passes {
            return Ok(v);
        }
        // Where an iterator of the library stands can't be looked into, so what it goes over is taken.
        let hidden = |v: &Val| {
            let K::Raw(raw) = &v.k else { return false };
            let kind = raw["type"].as_str().unwrap_or("");
            let name = super::value::bare(kind);
            ["alloc::", "core::", "std::", "hashbrown::"].iter().any(|p| kind.starts_with(p))
                && (name.contains("Iter") || matches!(name, "Values" | "Keys" | "Range" | "Drain" | "Map" | "Filter" | "Rev"))
        };
        // Something around one value, such as `CachePadded`, which the program reaches through by `Deref`.
        if r.as_ref().map_or(true, hidden)
            && own
            && let Ok(Val { k: K::Made(_, _, mut fields), .. }) = self.open(v)
            && fields.len() == 1
            && let Ok(inner) = self.open(fields.remove(0).1)
            && let Ok(args) = given()
        {
            let of_path = |p: &str| of_path(p, &name, args.first().and_then(|a| self.open(a.clone()).ok()));
            if let K::Str(p) = &inner.k
                && kind.ends_with("PathBuf")
                && let Some(v) = of_path(p)
            {
                return Ok(v);
            }
            if let Ok(Some(v)) = self.library(inner, &name, args) {
                return Ok(v);
            }
        }
        r
    }

    fn sorted(&self, mut l: Vec<(Val, Val)>) -> Result<Vec<Val>, String> {
        let mut why = None;
        l.sort_by(|a, b| match self.order(&a.0, &b.0) {
            Ok(o) => o.unwrap_or(Ordering::Equal),
            Err(e) => {
                why = Some(e);
                Ordering::Equal
            }
        });
        why.map_or(Ok(l.into_iter().map(|(_, v)| v).collect()), Err)
    }

    /// What a method of the standard library gives, `None` if it is not known here.
    fn library(&self, v: Val, name: &str, args: Vec<Val>) -> Result<Option<Val>, String> {
        let one = || args.first().cloned().ok_or_else(|| format!("`{name}` wants a value"));
        let same_everywhere = args.is_empty()
            && matches!(
                name,
                "clone"
                    | "cloned"
                    | "copied"
                    | "borrow"
                    | "borrow_mut"
                    | "as_ref"
                    | "as_mut"
                    | "to_owned"
                    | "as_deref"
                    | "as_deref_mut"
                    | "into"
                    | "deref"
                    | "lock"
                    | "read"
                    | "write"
                    | "by_ref"
            );
        // Atomics and cells are shown as what is in them.
        let holds = args.is_empty() && matches!(name, "get" | "into_inner") || name == "load";
        if same_everywhere || holds && matches!(v.k, K::Int(..) | K::Bool(_) | K::Float(_) | K::Char(_)) {
            return Ok(Some(v));
        }
        if matches!(name, "cmp" | "partial_cmp" | "total_cmp") {
            let o = self.order(&v, &one()?)?.ok_or("these can't be put in order")?;
            let o: Val = K::Made(Some("Ordering".into()), format!("{o:?}"), Vec::new()).into();
            return Ok(Some(if name == "partial_cmp" { some(o) } else { o }));
        }
        match &v.k {
            K::Made(_, n, _) if matches!(n.as_str(), "Less" | "Equal" | "Greater") => Ok(match name {
                "reverse" => {
                    let other = match n.as_str() {
                        "Less" => "Greater",
                        "Greater" => "Less",
                        _ => "Equal",
                    };
                    Some(K::Made(Some("Ordering".into()), other.into(), Vec::new()).into())
                }
                "then" => Some(if n == "Equal" { one()? } else { v }),
                "then_with" => Some(if n == "Equal" { self.apply(&one()?, Vec::new())? } else { v }),
                _ => None,
            }),
            K::Str(s) => self.of_string(s, name, &args),
            K::Made(_, n, f) if matches!(n.as_str(), "Some" | "None" | "Ok" | "Err") => {
                let inner = f.first().map(|(_, v)| v.clone());
                let good = matches!(n.as_str(), "Some" | "Ok");
                self.of_option(&v, inner, good, name, &args)
            }
            K::Int(n, t) => of_int(*n, t, name, || self.number(one()?)),
            K::Float(f) => Ok(match name {
                "abs" => Some(K::Float(f.abs())),
                "trunc" => Some(K::Float(f.trunc())),
                "fract" => Some(K::Float(f.fract())),
                "signum" => Some(K::Float(f.signum())),
                "sqrt" => Some(K::Float(f.sqrt())),
                "floor" => Some(K::Float(f.floor())),
                "ceil" => Some(K::Float(f.ceil())),
                "round" => Some(K::Float(f.round())),
                "is_nan" => Some(K::Bool(f.is_nan())),
                "is_finite" => Some(K::Bool(f.is_finite())),
                "to_string" => Some(K::Str(f.to_string())),
                "min" | "max" => {
                    let other = float(&self.open(one()?)?.k).ok_or("this wants a number")?;
                    Some(K::Float(if name == "min" { f.min(other) } else { f.max(other) }))
                }
                _ => None,
            }
            .map(Val::from)),
            K::Bool(b) => Ok(match name {
                "to_string" => Some(string(b.to_string())),
                "then" => Some(if *b { some(self.apply(&one()?, Vec::new())?) } else { none() }),
                "then_some" => Some(if *b { some(one()?) } else { none() }),
                _ => None,
            }),
            K::Char(c) => Ok(match name {
                "is_alphabetic" => Some(truth(c.is_alphabetic())),
                "is_numeric" => Some(truth(c.is_numeric())),
                "is_alphanumeric" => Some(truth(c.is_alphanumeric())),
                "is_whitespace" => Some(truth(c.is_whitespace())),
                "is_uppercase" => Some(truth(c.is_uppercase())),
                "is_lowercase" => Some(truth(c.is_lowercase())),
                "is_control" => Some(truth(c.is_control())),
                "is_ascii" => Some(truth(c.is_ascii())),
                "is_ascii_lowercase" => Some(truth(c.is_ascii_lowercase())),
                "is_ascii_uppercase" => Some(truth(c.is_ascii_uppercase())),
                "is_ascii_hexdigit" => Some(truth(c.is_ascii_hexdigit())),
                "is_ascii_alphanumeric" => Some(truth(c.is_ascii_alphanumeric())),
                "is_ascii_digit" => Some(truth(c.is_ascii_digit())),
                "is_ascii_alphabetic" => Some(truth(c.is_ascii_alphabetic())),
                "is_ascii_punctuation" => Some(truth(c.is_ascii_punctuation())),
                "to_ascii_uppercase" => Some(K::Char(c.to_ascii_uppercase()).into()),
                "to_ascii_lowercase" => Some(K::Char(c.to_ascii_lowercase()).into()),
                "len_utf8" => Some(len(c.len_utf8())),
                "to_string" => Some(string(c.to_string())),
                _ => None,
            }),
            K::Map(m) => Ok(match name {
                "get" => Some(option(self.found(m.clone(), &one()?)?)),
                "contains_key" => Some(truth(self.found(m.clone(), &one()?)?.is_some())),
                "keys" | "into_keys" => {
                    Some(list(self.entries(v.clone())?.into_iter().map(|v| self.part(v, "0")).collect::<Result<_, _>>()?))
                }
                "values" | "into_values" | "values_mut" => {
                    Some(list(self.entries(v.clone())?.into_iter().map(|v| self.part(v, "1")).collect::<Result<_, _>>()?))
                }
                "range" => {
                    let K::Range(a, b) = self.open(one()?)?.k else { return Ok(None) };
                    let mut out = Vec::new();
                    for v in self.entries(v.clone())? {
                        let n = self.number(self.part(v.clone(), "0")?)?;
                        if a.is_none_or(|a| a <= n) && b.is_none_or(|b| n < b) {
                            out.push(v);
                        }
                    }
                    Some(list(out))
                }
                "first_key_value" => Some(option(self.entries(v.clone())?.into_iter().next())),
                "last_key_value" => Some(option(self.entries(v.clone())?.into_iter().last())),
                "len" | "is_empty" | "iter" | "into_iter" | "iter_mut" => return self.of_list(self.entries(v.clone())?, name, &args),
                _ => None,
            }),
            K::Set(_) if matches!(name, "first" | "last" | "contains" | "len" | "is_empty" | "iter" | "into_iter") => {
                self.of_list(self.entries(v.clone())?, name, &args)
            }
            K::Range(Some(a), Some(b)) if name == "contains" => {
                let n = self.number(one()?)?;
                Ok(Some(truth((*a..*b).contains(&n))))
            }
            K::List(_) | K::Range(Some(_), Some(_)) => self.of_list(self.entries(v)?, name, &args),
            _ => Ok(None),
        }
    }

    fn of_string(&self, s: &str, name: &str, args: &[Val]) -> Result<Option<Val>, String> {
        let one = || args.first().cloned().ok_or_else(|| format!("`{name}` wants a value"));
        let texts = |l: Vec<&str>| Some(list(l.into_iter().map(string).collect()));
        // A letter, a text or a closure over letters.
        let parts = |s: &str| -> Result<Vec<(usize, usize)>, String> {
            let p = self.open(one()?)?;
            Ok(match &p.k {
                K::Str(t) => s.match_indices(t.as_str()).map(|(i, m)| (i, i + m.len())).collect(),
                K::Char(c) => s.match_indices(*c).map(|(i, m)| (i, i + m.len())).collect(),
                K::List(_) => {
                    let letters = self.entries(p)?;
                    let mut out = Vec::new();
                    for (i, c) in s.char_indices() {
                        if self.has(&letters, &K::Char(c).into())? {
                            out.push((i, i + c.len_utf8()));
                        }
                    }
                    out
                }
                K::Closure(..) | K::Function(_) => {
                    let mut out = Vec::new();
                    for (i, c) in s.char_indices() {
                        if self.is_true(self.apply(&p, vec![K::Char(c).into()])?)? {
                            out.push((i, i + c.len_utf8()));
                        }
                    }
                    out
                }
                _ => return Err(format!("`{name}` wants a letter or a text")),
            })
        };
        Ok(match name {
            "len" => Some(len(s.len())),
            "is_empty" => Some(truth(s.is_empty())),
            "as_str" | "to_string" | "as_mut_str" | "into_boxed_str" | "into_string" | "display" | "to_string_lossy" | "as_path"
            | "to_path_buf" | "as_os_str" => Some(string(s)),
            "trim" => Some(string(s.trim())),
            "trim_start" => Some(string(s.trim_start())),
            "trim_end" => Some(string(s.trim_end())),
            "to_uppercase" => Some(string(s.to_uppercase())),
            "to_lowercase" => Some(string(s.to_lowercase())),
            "to_ascii_uppercase" => Some(string(s.to_ascii_uppercase())),
            "to_ascii_lowercase" => Some(string(s.to_ascii_lowercase())),
            "is_ascii" => Some(truth(s.is_ascii())),
            "chars" => Some(list(s.chars().map(|c| K::Char(c).into()).collect())),
            "char_indices" => Some(list(s.char_indices().map(|(i, c)| K::Tuple(vec![len(i), K::Char(c).into()]).into()).collect())),
            "bytes" | "as_bytes" | "into_bytes" => Some(list(s.bytes().map(|b| K::Int(i128::from(b), "u8").into()).collect())),
            "lines" => texts(s.lines().collect()),
            "split_whitespace" => texts(s.split_whitespace().collect()),
            "contains" => Some(truth(!parts(s)?.is_empty())),
            "starts_with" => Some(truth(parts(s)?.first().is_some_and(|p| p.0 == 0))),
            "ends_with" => Some(truth(parts(s)?.last().is_some_and(|p| p.1 == s.len()))),
            "find" => Some(option(parts(s)?.first().map(|p| len(p.0)))),
            "rfind" => Some(option(parts(s)?.last().map(|p| len(p.0)))),
            "matches" => texts(parts(s)?.into_iter().map(|(a, b)| &s[a..b]).collect()),
            "strip_prefix" => Some(option(parts(s)?.first().filter(|p| p.0 == 0).map(|p| string(&s[p.1..])))),
            "strip_suffix" => Some(option(parts(s)?.last().filter(|p| p.1 == s.len()).map(|p| string(&s[..p.0])))),
            "split_once" => Some(option(parts(s)?.first().map(|p| K::Tuple(vec![string(&s[..p.0]), string(&s[p.1..])]).into()))),
            "rsplit_once" => Some(option(parts(s)?.last().map(|p| K::Tuple(vec![string(&s[..p.0]), string(&s[p.1..])]).into()))),
            "is_char_boundary" => Some(truth(usize::try_from(self.number(one()?)?).is_ok_and(|n| s.is_char_boundary(n)))),
            "trim_start_matches" | "trim_end_matches" | "trim_matches" => {
                let all = parts(s)?;
                let (mut from, mut to) = (0, s.len());
                if name != "trim_end_matches" {
                    all.iter().for_each(|p| from = if p.0 == from { p.1 } else { from });
                }
                if name != "trim_start_matches" {
                    all.iter().rev().for_each(|p| to = if p.1 == to && p.0 >= from { p.0 } else { to });
                }
                Some(string(&s[from..to]))
            }
            "splitn" => {
                let most = usize::try_from(self.number(one()?)?).unwrap_or(0);
                let by = args.get(1).ok_or("`splitn` wants a number and a text")?;
                let Some(Val { k: K::List(all), .. }) = self.of_string(s, "split", std::slice::from_ref(by))? else { return Ok(None) };
                let Some(Val { k: K::List(between), .. }) = self.of_string(s, "matches", std::slice::from_ref(by))? else {
                    return Ok(None);
                };
                let size = |v: Option<&Val>| if let Some(Val { k: K::Str(s), .. }) = v { s.len() } else { 0 };
                let (mut out, mut from) = (Vec::new(), 0);
                for (i, v) in all.iter().enumerate().take(most) {
                    out.push(if i + 1 == most { string(&s[from..]) } else { v.clone() });
                    from += size(Some(v)) + size(between.get(i));
                }
                Some(list(out))
            }
            "split" => {
                let (mut out, mut from) = (Vec::new(), 0);
                for (a, b) in parts(s)? {
                    out.push(&s[from..a]);
                    from = b;
                }
                out.push(&s[from..]);
                texts(out)
            }
            "replace" => {
                let to = match args.get(1).map(|v| self.open(v.clone())).transpose()?.map(|v| v.k) {
                    Some(K::Str(t)) => t,
                    _ => return Err("`replace` wants two texts".into()),
                };
                let (mut out, mut from) = (String::new(), 0);
                for (a, b) in parts(s)? {
                    out.push_str(&s[from..a]);
                    out.push_str(&to);
                    from = b;
                }
                Some(string(out + &s[from..]))
            }
            "get" => match self.open(one()?)?.k {
                K::Range(a, b) => {
                    let at = usize::try_from(a.unwrap_or(0)).ok().zip(usize::try_from(b.unwrap_or(s.len() as i128)).ok());
                    Some(option(at.and_then(|(a, b)| s.get(a..b)).map(string)))
                }
                _ => None,
            },
            "repeat" => Some(string(s.repeat(usize::try_from(self.number(one()?)?).unwrap_or(0).min(10_000)))),
            "eq_ignore_ascii_case" => match self.open(one()?)?.k {
                K::Str(t) => Some(truth(s.eq_ignore_ascii_case(&t))),
                _ => None,
            },
            _ => None,
        })
    }

    fn of_option(&self, v: &Val, inner: Option<Val>, good: bool, name: &str, args: &[Val]) -> Result<Option<Val>, String> {
        let one = || args.first().cloned().ok_or_else(|| format!("`{name}` wants a value"));
        let result = matches!(&v.k, K::Made(_, n, _) if matches!(n.as_str(), "Ok" | "Err"));
        let made = |n: &str, v: Val| -> Val { K::Made(None, n.into(), vec![("0".into(), v)]).into() };
        let held = || inner.clone().ok_or_else(|| "there is no value in it".to_owned());
        // `Err` gives its error to the closure.
        let other = |f: &Val| if result { self.apply(f, vec![held()?]) } else { self.apply(f, Vec::new()) };
        Ok(Some(match name {
            "is_some" | "is_ok" => truth(good),
            "is_none" | "is_err" => truth(!good),
            "unwrap" | "expect" | "unwrap_or_default" if good => held()?,
            "unwrap" | "expect" => return Err(format!("this is `{}`, so `{name}` would panic", self.brief(v)?)),
            "unwrap_err" | "expect_err" if !good => held()?,
            "ok" => option(inner.filter(|_| good)),
            "err" => option(inner.filter(|_| !good)),
            "unwrap_or" => {
                if good {
                    held()?
                } else {
                    one()?
                }
            }
            "unwrap_or_else" => {
                if good {
                    held()?
                } else {
                    other(&one()?)?
                }
            }
            "map" => match good {
                true => made(if result { "Ok" } else { "Some" }, self.apply(&one()?, vec![held()?])?),
                false => v.clone(),
            },
            "map_err" => {
                if good {
                    v.clone()
                } else {
                    made("Err", self.apply(&one()?, vec![held()?])?)
                }
            }
            "and_then" => {
                if good {
                    self.apply(&one()?, vec![held()?])?
                } else {
                    v.clone()
                }
            }
            "is_some_and" | "is_ok_and" => {
                if good {
                    self.apply(&one()?, vec![held()?])?
                } else {
                    truth(false)
                }
            }
            "is_none_or" => {
                if good {
                    self.apply(&one()?, vec![held()?])?
                } else {
                    truth(true)
                }
            }
            "map_or" => {
                let f = args.get(1).ok_or("`map_or` wants a value and a closure")?;
                if good { self.apply(f, vec![held()?])? } else { one()? }
            }
            "map_or_else" => {
                let f = args.get(1).ok_or("`map_or_else` wants two closures")?;
                if good { self.apply(f, vec![held()?])? } else { other(&one()?)? }
            }
            "filter" => {
                if good && self.is_true(self.apply(&one()?, vec![held()?])?)? {
                    v.clone()
                } else {
                    none()
                }
            }
            "xor" => match self.open(one()?)? {
                Val { k: K::Made(_, n, _), .. } if n == "None" => v.clone(),
                _ if good => none(),
                other => other,
            },
            "or" => {
                if good {
                    v.clone()
                } else {
                    one()?
                }
            }
            "or_else" => {
                if good {
                    v.clone()
                } else {
                    other(&one()?)?
                }
            }
            "and" => {
                if good {
                    one()?
                } else {
                    v.clone()
                }
            }
            "ok_or" => {
                if good {
                    made("Ok", held()?)
                } else {
                    made("Err", one()?)
                }
            }
            "zip" => match self.open(one()?)?.k {
                K::Made(_, n, mut f) if good && n == "Some" => some(K::Tuple(vec![held()?, f.pop().ok_or("nothing to zip")?.1]).into()),
                _ => none(),
            },
            "flatten" => {
                if good {
                    held()?
                } else {
                    v.clone()
                }
            }
            "iter" | "into_iter" => list(inner.filter(|_| good).into_iter().collect()),
            _ => return Ok(None),
        }))
    }

    fn of_list(&self, l: Vec<Val>, name: &str, args: &[Val]) -> Result<Option<Val>, String> {
        let one = || args.first().cloned().ok_or_else(|| format!("`{name}` wants a value"));
        let count = || self.number(one()?).map(|n| usize::try_from(n).unwrap_or(0));
        let is = |v: &Val| self.is_true(self.apply(&one()?, vec![v.clone()])?);
        let first = |l: Vec<Val>| -> Result<Option<(usize, Val)>, String> {
            for (i, v) in l.into_iter().enumerate() {
                if is(&v)? {
                    return Ok(Some((i, v)));
                }
            }
            Ok(None)
        };
        Ok(Some(match name {
            "iter" | "into_iter" | "iter_mut" | "drain" | "collect" | "to_vec" | "as_slice" | "peekable" | "fuse" | "into_boxed_slice" => {
                list(l)
            }
            "len" | "count" => len(l.len()),
            "is_empty" => truth(l.is_empty()),
            "first" | "front" | "next" | "peek" => option(l.into_iter().next()),
            "last" | "back" | "next_back" => option(l.into_iter().last()),
            "get" => match self.open(one()?)?.k {
                K::Int(n, _) => option(usize::try_from(n).ok().and_then(|n| l.into_iter().nth(n))),
                K::Range(a, b) => {
                    let (a, b) = (a.unwrap_or(0), b.unwrap_or(l.len() as i128));
                    let part = (0..=b).contains(&a).then(|| l.get(a as usize..b as usize)).flatten();
                    option(part.map(|p| list(p.to_vec())))
                }
                _ => return Ok(None),
            },
            "nth" => option(l.into_iter().nth(count()?)),
            "take" => list(l.into_iter().take(count()?).collect()),
            "skip" => list(l.into_iter().skip(count()?).collect()),
            "step_by" => list(l.into_iter().step_by(count()?.max(1)).collect()),
            "rev" => list(l.into_iter().rev().collect()),
            "enumerate" => list(l.into_iter().enumerate().map(|(i, v)| K::Tuple(vec![len(i), v]).into()).collect()),
            "chain" => list(l.into_iter().chain(self.entries(one()?)?).collect()),
            "zip" => list({
                let other = match self.open(one()?)? {
                    Val { k: K::Range(Some(a), None), .. } => K::Range(Some(a), Some(a + l.len() as i128)).into(),
                    v => v,
                };
                l.into_iter().zip(self.entries(other)?).map(|(a, b)| K::Tuple(vec![a, b]).into()).collect()
            }),
            "contains" => truth(self.has(&l, &one()?)?),
            "starts_with" | "ends_with" => {
                let part = self.entries(one()?)?;
                let from = if name == "starts_with" { Some(0) } else { l.len().checked_sub(part.len()) };
                let there = from.and_then(|f| l.get(f..f + part.len()));
                truth(there.map_or(Ok(false), |t| self.same(&list(t.to_vec()), &list(part)))?)
            }
            "windows" | "chunks" => {
                let n = count()?.max(1);
                let parts: Vec<&[Val]> = if name == "windows" { l.windows(n).collect() } else { l.chunks(n).collect() };
                list(parts.into_iter().map(|p| list(p.to_vec())).collect())
            }
            "map" => list(l.into_iter().map(|v| self.apply(&one()?, vec![v])).collect::<Result<_, _>>()?),
            "for_each" => return Ok(None),
            "filter" | "retain" if name == "filter" => {
                let mut out = Vec::new();
                for v in l {
                    if is(&v)? {
                        out.push(v);
                    }
                }
                list(out)
            }
            "filter_map" | "flat_map" => {
                let mut out = Vec::new();
                for v in l {
                    out.extend(self.entries(self.apply(&one()?, vec![v])?)?);
                }
                list(out)
            }
            "flatten" => {
                let mut out = Vec::new();
                for v in l {
                    out.extend(self.entries(v)?);
                }
                list(out)
            }
            "take_while" | "skip_while" => {
                let mut n = 0;
                while n < l.len() && is(&l[n])? {
                    n += 1;
                }
                list(if name == "take_while" { l[..n].to_vec() } else { l[n..].to_vec() })
            }
            "any" => truth(first(l)?.is_some()),
            "all" => {
                for v in &l {
                    if !is(v)? {
                        return Ok(Some(truth(false)));
                    }
                }
                truth(true)
            }
            "find" => option(first(l)?.map(|(_, v)| v)),
            "rposition" => {
                let n = l.len();
                option(first(l.into_iter().rev().collect())?.map(|(i, _)| len(n - 1 - i)))
            }
            "partition" => {
                let (mut yes, mut no) = (Vec::new(), Vec::new());
                for v in l {
                    if is(&v)? { yes.push(v) } else { no.push(v) }
                }
                K::Tuple(vec![list(yes), list(no)]).into()
            }
            "split_first" | "split_last" if l.is_empty() => none(),
            "split_first" => some(K::Tuple(vec![l[0].clone(), list(l[1..].to_vec())]).into()),
            "split_last" => some(K::Tuple(vec![l[l.len() - 1].clone(), list(l[..l.len() - 1].to_vec())]).into()),
            "binary_search" => {
                let key = one()?;
                let (mut from, mut to) = (0, l.len());
                while from < to {
                    let mid = (from + to) / 2;
                    match self.order(&l[mid], &key)? {
                        Some(Ordering::Less) => from = mid + 1,
                        Some(Ordering::Greater) => to = mid,
                        _ => return Ok(Some(K::Made(None, "Ok".into(), vec![("0".into(), len(mid))]).into())),
                    }
                }
                K::Made(None, "Err".into(), vec![("0".into(), len(from))]).into()
            }
            "min_by" | "max_by" => {
                let mut best: Option<Val> = None;
                for v in l {
                    let Some(b) = best else {
                        best = Some(v);
                        continue;
                    };
                    let K::Made(_, o, _) = self.apply(&one()?, vec![b.clone(), v.clone()])?.k else {
                        return Err(format!("the closure of `{name}` gives no order"));
                    };
                    let takes = if name == "min_by" { o == "Greater" } else { o != "Greater" };
                    best = Some(if takes { v } else { b });
                }
                option(best)
            }
            "position" => option(first(l)?.map(|(i, _)| len(i))),
            "find_map" => {
                for v in l {
                    if let Some(v) = self.entries(self.apply(&one()?, vec![v])?)?.pop() {
                        return Ok(Some(some(v)));
                    }
                }
                none()
            }
            "fold" => {
                let f = args.get(1).ok_or("`fold` wants a value and a closure")?;
                l.into_iter().try_fold(one()?, |a, v| self.apply(f, vec![a, v]))?
            }
            "sum" | "product" => {
                let (mut whole, mut parts, mut kind, mut is_float) =
                    (i128::from(name == "product"), f64::from(u8::from(name == "product")), "", false);
                for v in l {
                    let k = self.open(v)?.k;
                    let f = float(&k).ok_or("only numbers can be added up")?;
                    if name == "sum" {
                        parts += f
                    } else {
                        parts *= f
                    }
                    match k {
                        K::Int(n, t) => {
                            kind = if t.is_empty() { kind } else { t };
                            let next = if name == "sum" { whole.checked_add(n) } else { whole.checked_mul(n) };
                            whole = next.ok_or("the result goes beyond the largest number")?;
                        }
                        _ => is_float = true,
                    }
                }
                if !is_float && !fits(whole, kind) {
                    return Err(format!("the result is {whole}, which is outside of `{kind}`: the program would panic or wrap around"));
                }
                if is_float { K::Float(parts).into() } else { K::Int(whole, kind).into() }
            }
            "min" | "max" | "min_by_key" | "max_by_key" | "sorted" | "sorted_by_key" => {
                let by_key = name.ends_with("_by_key");
                let key = |v: &Val| if by_key { self.apply(&one()?, vec![v.clone()]) } else { Ok(v.clone()) };
                let keyed = l.into_iter().map(|v| Ok((key(&v)?, v))).collect::<Result<Vec<_>, String>>()?;
                let l = self.sorted(keyed.clone())?;
                match &name[..3] {
                    "min" => option(l.into_iter().next()),
                    "max" => option(l.into_iter().last()),
                    _ => list(l),
                }
            }
            "concat" if !matches!(l.first().map(|v| self.open(v.clone())).transpose()?, Some(Val { k: K::Str(_), .. })) => {
                let mut out = Vec::new();
                for v in l {
                    out.extend(self.entries(v)?);
                }
                list(out)
            }
            "join" | "concat" => {
                let between = if name == "join" { self.displayed(one()?)? } else { String::new() };
                let all: Result<Vec<String>, String> = l.into_iter().map(|v| self.displayed(v)).collect();
                string(all?.join(&between))
            }
            _ => return Ok(None),
        }))
    }
}

/// `Kind` and `A` for `shop::Kind::A`.
fn made_of(p: &syn::Path) -> (Option<String>, String) {
    let mut names = p.segments.iter().rev().map(|s| s.ident.to_string());
    let last = names.next().unwrap_or_default();
    (names.next(), last)
}

fn float(k: &K) -> Option<f64> {
    match k {
        K::Float(f) => Some(*f),
        K::Int(n, "") => Some(*n as f64),
        K::Int(n, _) => Some(*n as f64),
        _ => None,
    }
}

fn calculated(op: &str, a: i128, b: i128) -> Option<i128> {
    match op {
        "+" => a.checked_add(b),
        "-" => a.checked_sub(b),
        "*" => a.checked_mul(b),
        "/" => a.checked_div(b),
        "%" => a.checked_rem(b),
        "&" => Some(a & b),
        "|" => Some(a | b),
        "^" => Some(a ^ b),
        "<<" => u32::try_from(b).ok().and_then(|b| a.checked_shl(b)),
        ">>" => u32::try_from(b).ok().and_then(|b| a.checked_shr(b)),
        _ => None,
    }
}

fn bits(kind: &str) -> Option<u32> {
    kind.trim_start_matches(['u', 'i']).parse().ok().or(kind.ends_with("size").then_some(64))
}

fn of_int(n: i128, t: &'static str, name: &str, other: impl Fn() -> Result<i128, String>) -> Result<Option<Val>, String> {
    let int = |n: i128| Some(K::Int(n, t).into());
    if let Some((how, op)) = name.split_once('_')
        && let Some(sign) =
            [("add", "+"), ("sub", "-"), ("mul", "*"), ("div", "/"), ("rem", "%")].iter().find(|(o, _)| *o == op).map(|o| o.1)
        && !t.is_empty()
    {
        let r = calculated(sign, n, other()?);
        let (_, from, to) = INTS.iter().find(|(k, ..)| *k == t).expect("an integer");
        return Ok(match how {
            "checked" => Some(option(r.filter(|r| fits(*r, t)).and_then(int))),
            "wrapping" => r.and_then(|r| int(wrapped(r, t))),
            "saturating" => r.and_then(|r| int(r.clamp(*from, *to))),
            _ => None,
        });
    }
    Ok(match name {
        "abs" => int(n.abs()),
        "min" => int(n.min(other()?)),
        "max" => int(n.max(other()?)),
        "abs_diff" => int((n - other()?).abs()),
        "signum" => int(n.signum()),
        "rem_euclid" => int(n.checked_rem_euclid(other()?).ok_or("division by zero")?),
        "div_euclid" => int(n.checked_div_euclid(other()?).ok_or("division by zero")?),
        "is_multiple_of" => {
            let m = other()?;
            Some(truth(if m == 0 { n == 0 } else { n % m == 0 }))
        }
        "div_ceil" => {
            let m = other()?;
            int(n.checked_div(m).ok_or("division by zero")? + i128::from(n % m != 0))
        }
        "is_positive" => Some(truth(n > 0)),
        "is_negative" => Some(truth(n < 0)),
        "leading_zeros" | "trailing_zeros" if bits(t).is_some() && n >= 0 => {
            let bits = bits(t).expect("looked at");
            let zeros = if name == "leading_zeros" { n.leading_zeros() - (128 - bits) } else { n.trailing_zeros().min(bits) };
            Some(K::Int(zeros.into(), "u32").into())
        }
        "pow" => {
            let r = u32::try_from(other()?).ok().and_then(|e| n.checked_pow(e)).filter(|r| fits(*r, t));
            int(r.ok_or("the result is too large for its type")?)
        }
        "to_string" => Some(string(n.to_string())),
        "is_power_of_two" => Some(truth(n > 0 && n & (n - 1) == 0)),
        "count_ones" if n >= 0 => Some(K::Int(i128::from(n.count_ones()), "u32").into()),
        "is_ascii_digit" => Some(truth((48..58).contains(&n))),
        _ => None,
    })
}

fn of_path(p: &str, name: &str, other: Option<Val>) -> Option<Val> {
    let p = std::path::Path::new(p);
    let text = |o: Option<&std::ffi::OsStr>| option(o.map(|o| string(o.to_string_lossy())));
    let other = match other.map(|o| o.k) {
        Some(K::Str(s)) => s,
        _ => String::new(),
    };
    Some(match name {
        "to_str" => text(Some(p.as_os_str())),
        "file_name" => text(p.file_name()),
        "file_stem" => text(p.file_stem()),
        "extension" => text(p.extension()),
        "parent" => text(p.parent().map(|p| p.as_os_str())),
        "is_absolute" => truth(p.is_absolute()),
        "is_relative" => truth(p.is_relative()),
        "starts_with" => truth(p.starts_with(other)),
        "ends_with" => truth(p.ends_with(other)),
        "join" => string(p.join(other).to_string_lossy()),
        "components" | "iter" => list(p.iter().map(|c| string(c.to_string_lossy())).collect()),
        _ => return None,
    })
}

fn parsed(s: &str, kind: &str) -> Res {
    let ok = |v: Val| K::Made(None, "Ok".into(), vec![("0".into(), v)]).into();
    let err = |e: String| K::Made(None, "Err".into(), vec![("0".into(), string(e))]).into();
    Ok(match (int_type(kind), kind) {
        (Some(t), _) => match s.parse::<i128>() {
            Ok(n) if fits(n, t) => ok(K::Int(n, t).into()),
            Ok(_) => err("number too large or too small to fit in target type".into()),
            Err(e) => err(e.to_string()),
        },
        (_, "f32" | "f64") => s.parse::<f64>().map_or_else(|e| err(e.to_string()), |f| ok(K::Float(f).into())),
        (_, "bool") => s.parse::<bool>().map_or_else(|e| err(e.to_string()), |b| ok(truth(b))),
        (_, "char") => s.parse::<char>().map_or_else(|e| err(e.to_string()), |c| ok(K::Char(c).into())),
        _ => return Err("say what to read, as in `parse::<u32>()`".into()),
    })
}

fn literal(l: &syn::Lit) -> Res {
    Ok(match l {
        syn::Lit::Str(s) => string(s.value()),
        syn::Lit::Char(c) => K::Char(c.value()).into(),
        syn::Lit::Byte(b) => K::Int(i128::from(b.value()), "u8").into(),
        syn::Lit::Bool(b) => truth(b.value),
        syn::Lit::Int(i) if matches!(i.suffix(), "f32" | "f64") => {
            K::Float(i.base10_digits().parse().map_err(|_| "no such number")?).into()
        }
        syn::Lit::Int(i) => K::Int(i.base10_parse::<i128>().map_err(|e| e.to_string())?, int_type(i.suffix()).unwrap_or("")).into(),
        syn::Lit::Float(f) => K::Float(f.base10_parse::<f64>().map_err(|e| e.to_string())?).into(),
        syn::Lit::ByteStr(b) => list(b.value().into_iter().map(|b| K::Int(i128::from(b), "u8").into()).collect()),
        _ => return Err("this literal can't be worked out here".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Variables by name and what is shown of them.
    struct Fake;

    impl Program for Fake {
        fn ask(&self, code: &str) -> Result<Value, String> {
            let (value, kind) = match code {
                "n" => ("7", "u8"),
                "name" => ("\"a\\u{1}b\"", "&str"),
                "items" => ("[Item { id: 1, kind: A }, Item { id: 2, kind: B(-3, 'é') }]", "alloc::vec::Vec<shop::Item>"),
                "many" => ("[1, 2, … 3 more]", "alloc::vec::Vec<u8>"),
                "map" => ("{\"k\": Some(1)}", "std::collections::hash::map::HashMap<alloc::string::String, core::option::Option<u8>>"),
                "kind" => ("A", "shop::Kind"),
                "items[1].total()" => ("20", "u32"),
                c => return Err(format!("no {c}")),
            };
            Ok(json!({"value": value, "type": kind, "variablesReference": 0}))
        }

        fn text(&self, v: &Value) -> String {
            v["value"].as_str().unwrap_or("").to_owned()
        }

        fn whole(&self, path: &str) -> Result<String, String> {
            if path == "many" { Ok("[1, 2, 3, 4, 5]".into()) } else { Err("no more".into()) }
        }
    }

    #[test]
    fn expressions_are_worked_out() {
        for (code, value) in [
            ("n + 1 == 8 && !(n > 9)", "true"),
            ("n - 8", "`7 - 8` is -1, which is outside of `u8`: the program would panic or wrap around"),
            ("n / 0", "division by zero"),
            ("n + 1u16", "`u8` and `u16` don't mix; one needs `as`"),
            ("(n as i32 - 8) as u8", "255"),
            ("name.len()", "3"),
            ("items.iter().map(|i| i.id).collect::<Vec<_>>()", "[1, 2]"),
            ("items.iter().filter(|i| i.kind != Kind::A).count()", "1"),
            ("items[1].total()", "20"),
            ("items.iter().find(|i| matches!(i.kind, Kind::B(..=0, c) if c == 'é')).map(|i| i.id)", "Some(2)"),
            ("items.iter().map(|i| i.nope).count()", "`Item { id: 1, kind: A }` has no field `nope`"),
            ("many.iter().sum::<u8>()", "15"),
            ("map[\"k\"].unwrap()", "1"),
            ("map.get(\"x\").is_none()", "true"),
            ("kind == Kind::A", "true"),
            ("kind == Other::A", "`Other` and `Kind` are different types"),
            ("[1, 2, 3].windows(2).all(|w| w[0] < w[1])", "true"),
            ("\"a=b\".split_once('=').unwrap().1", "\"b\""),
            ("{ let (a, b) = (1, 2.5); a as f64 + b }", "3.5"),
            ("(1..=4).rev().step_by(2).collect::<Vec<_>>()", "[4, 2]"),
            ("format!(\"{n}{{}} {:?}\", 'x')", "\"7{} 'x'\""),
            ("{ let mut n = 0; for i in &items { n += i.id; } n }", "3"),
            ("{ let mut n = 0; items.iter().map(|i| { n += i.id; n }).count() }", "a closure can't change what is outside of it here"),
            ("items.iter().max_by(|a, b| b.id.cmp(&a.id)).unwrap().id", "1"),
            ("\"a, b,c\".splitn(2, ',').map(str::trim).collect::<Vec<_>>()", "[\"a\", \"b,c\"]"),
            ("many.binary_search(&4)", "Ok(3)"),
            ("nope.len()", "no nope"),
        ] {
            let said = evaluate(code, &Fake).map(|v| v["value"].as_str().unwrap().to_owned()).unwrap_or_else(|e| e);
            assert_eq!(said, value, "{code}");
        }
    }
}

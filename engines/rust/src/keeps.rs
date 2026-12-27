//! What a refactoring that compiles may still change: how often and in which order code runs, and when a value
//! is dropped. Such an offer is refused with the reason.

use crate::text;
use proc_macro2::TokenTree;
use std::ops::Range;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

/// Methods that only look at something, whatever type has them.
const LOOKING: [&str; 50] = [
    "len",
    "is_empty",
    "as_str",
    "as_ref",
    "as_slice",
    "as_bytes",
    "as_deref",
    "as_path",
    "as_os_str",
    "clone",
    "cloned",
    "copied",
    "to_string",
    "to_owned",
    "to_vec",
    "to_path_buf",
    "into",
    "iter",
    "chars",
    "bytes",
    "lines",
    "first",
    "get",
    "contains",
    "contains_key",
    "starts_with",
    "ends_with",
    "trim",
    "trim_start",
    "trim_end",
    "is_some",
    "is_none",
    "is_ok",
    "is_err",
    "abs",
    "min",
    "max",
    "pow",
    "unwrap",
    "expect",
    "unwrap_or",
    "unwrap_or_default",
    "to_lowercase",
    "to_uppercase",
    "parent",
    "file_name",
    "extension",
    "join",
    "ok",
    "saturating_sub",
];
const PLAIN_MACROS: [&str; 10] = ["vec", "format", "matches", "stringify", "concat", "env", "line", "file", "cfg", "format_args"];

fn range(s: &impl Spanned) -> Range<usize> {
    s.span().byte_range()
}

/// What is asked about the project: the type of the variable at a place, and whether a type of that name does something
/// when it is dropped.
pub struct Types<'a> {
    pub kind: &'a dyn Fn(usize) -> Option<String>,
    pub drops: &'a dyn Fn(&str) -> bool,
}

impl Types<'_> {
    /// Whether it matters when the variable declared at a place is dropped.
    fn is_guard(&self, name: &str, at: usize) -> bool {
        let kind = (self.kind)(at);
        if kind.as_ref().is_some_and(|k| k.starts_with('&')) {
            return false;
        }
        let types: Vec<&str> = kind.iter().flat_map(|k| k.split(|c: char| !text::is_name_char(c))).filter(|w| !w.is_empty()).collect();
        let known = ["Ref", "RefMut", "TempDir", "TempPath", "NamedTempFile", "Entered"];
        // `_lock` is there only to live on.
        let kept = name.starts_with('_') && !types.iter().any(|t| is_harmless(t));
        kept || types.iter().any(|t| t.ends_with("Guard") || known.contains(t) || (self.drops)(t))
    }
}

/// Why the variable at `at` can't be written out where it is used.
pub fn inlined(code: &str, at: usize, types: &Types) -> Option<String> {
    let file = syn::parse_file(code).ok()?;
    let name = text::word_at(code, at);
    let mut finder = Declared { name, at, found: None };
    finder.visit_file(&file);
    let (block, i) = finder.found?;
    let syn::Stmt::Local(l) = &block.stmts[i] else { return None };
    let value = &*l.init.as_ref()?.expr;
    if types.is_guard(name, range(&l.pat).start) {
        return Some(format!("`{name}` lives until the end of its block, and what it holds would be dropped earlier"));
    }
    let shown = {
        let v = code[range(value)].split_whitespace().collect::<Vec<_>>().join(" ");
        if v.chars().count() > 60 { format!("{}…", v.chars().take(60).collect::<String>()) } else { v }
    };
    let rest = range(l).end..range(block).end - 1;
    // Up to where the name means something else.
    let end = block.stmts[i + 1..].iter().find(|s| matches!(s, syn::Stmt::Local(l) if names_of(&l.pat).contains(&name.to_owned())));
    let rest = rest.start..end.map_or(rest.end, |s| range(s).end);
    let uses: Vec<usize> = uses_of(name, code, rest.clone()).filter(|u| !end.is_some_and(|s| is_declared_by(s, *u))).collect();
    if !runs(value) {
        let last = *uses.last()?;
        let changed = names_in(value).into_iter().find(|n| is_changed(n, code, rest.start..last))?;
        return Some(format!("`{changed}` may change before `{name}` is used, so `{shown}` would give something else there"));
    }
    let [only] = uses[..] else {
        return Some(match uses.len() {
            0 => format!("`{shown}` would no longer run"),
            n => format!("`{shown}` would run {n} times"),
        });
    };
    for s in &block.stmts[i + 1..] {
        if !range(s).contains(&only) {
            let mut e = Effects::default();
            e.visit_stmt(s);
            if e.runs {
                return Some(format!("`{shown}` would run after code that now runs after it"));
            }
            continue;
        }
        let mut o = Order { at: only, whole: None, found: false, before: false, depends: false };
        o.visit_stmt(s);
        if o.depends {
            return Some(format!("`{shown}` would run only sometimes, or more than once"));
        }
        return o.before.then(|| format!("`{shown}` would run after code that now runs after it"));
    }
    None
}

/// Why an expression can't be put into a variable before the statement it is in. Without a range it is the smallest one.
pub fn taken_out(code: &str, cut: Range<usize>) -> Option<String> {
    let file = syn::parse_file(code).ok()?;
    let mut finder = Taken { cut, around: None, value: None, pattern: false };
    finder.visit_file(&file);
    if finder.pattern {
        return Some("it is a part of a pattern, where the name of a variable matches everything".to_owned());
    }
    let value = finder.value?;
    let whole = range(value);
    let mut o = Order { at: whole.start, whole: Some(whole.clone()), found: false, before: false, depends: false };
    let mut repeated = false;
    match finder.around? {
        Around::Statement(s) => {
            o.visit_stmt(s);
            repeated = matches!(s, syn::Stmt::Expr(syn::Expr::While(w), _) if range(&*w.cond).contains(&whole.start));
        }
        Around::Expression(e) => o.visit_expr(e),
    }
    let shown = code[whole].split_whitespace().collect::<Vec<_>>().join(" ");
    // One that fails is worse where it may not be reached now.
    let fails = shown.contains(['[', '/', '%']) || shown.contains("unwrap()") || shown.contains("expect(");
    if repeated && !names_in(value).is_empty() | runs(value) {
        return Some(format!("`{shown}` would be worked out once, and no longer in each round of the loop"));
    }
    if o.depends && (runs(value) || fails) {
        return Some(format!("`{shown}` would always run, and now it runs only sometimes"));
    }
    (o.before && runs(value)).then(|| format!("`{shown}` would run before code that now runs first"))
}

enum Around<'a> {
    Statement(&'a syn::Stmt),
    Expression(&'a syn::Expr),
}

/// The expression that is meant, and what the new variable goes before.
struct Taken<'a> {
    cut: Range<usize>,
    around: Option<Around<'a>>,
    value: Option<&'a syn::Expr>,
    /// Whether it stands in a pattern.
    pattern: bool,
}

impl Taken<'_> {
    fn has(&self, r: Range<usize>) -> bool {
        r.start <= self.cut.start && self.cut.end <= r.end
    }
}

impl<'a> Visit<'a> for Taken<'a> {
    fn visit_pat(&mut self, p: &'a syn::Pat) {
        // `a if a == 1`
        self.pattern |= self.has(range(p)) && !matches!(p, syn::Pat::Guard(_));
        visit::visit_pat(self, p);
    }

    fn visit_stmt(&mut self, s: &'a syn::Stmt) {
        if self.has(range(s)) {
            self.around = Some(Around::Statement(s));
            visit::visit_stmt(self, s);
        }
    }

    fn visit_arm(&mut self, a: &'a syn::Arm) {
        if self.has(range(&*a.body)) && !matches!(&*a.body, syn::Expr::Block(_)) {
            self.around = Some(Around::Expression(&a.body));
        }
        visit::visit_arm(self, a);
    }

    fn visit_expr(&mut self, e: &'a syn::Expr) {
        if !self.has(range(e)) {
            return;
        }
        if !self.cut.is_empty() || !matches!(e, syn::Expr::Path(_) | syn::Expr::Block(_)) {
            self.value = Some(e);
        }
        if let syn::Expr::Closure(c) = e
            && self.has(range(&*c.body))
            && !matches!(&*c.body, syn::Expr::Block(_))
        {
            self.around = Some(Around::Expression(&c.body));
        }
        visit::visit_expr(self, e);
    }
}

/// Why these statements can't become a function: something they declare lives on until after them.
pub fn extracted(code: &str, cut: Range<usize>, types: &Types) -> Option<String> {
    let file = syn::parse_file(code).ok()?;
    let mut finder = Statements { cut: cut.clone(), found: None };
    finder.visit_file(&file);
    let block = finder.found?;
    let after = block.stmts.iter().find(|s| range(*s).start >= cut.end)?;
    let rest = range(after).start..range(block).end;
    let inside = block.stmts.iter().filter(|s| cut.start <= range(*s).start && range(*s).end <= cut.end);
    for s in inside {
        let syn::Stmt::Local(l) = s else { continue };
        for (name, at) in places_of(&l.pat) {
            if uses_of(&name, code, rest.clone()).next().is_some() {
                continue;
            }
            if types.is_guard(&name, at) {
                return Some(format!(
                    "`{name}` would be dropped at the end of the new function, before the code after it runs; take that code along, or leave `{name}` out"
                ));
            }
        }
    }
    None
}

fn is_harmless(kind: &str) -> bool {
    let plain = ["String", "Vec", "PathBuf", "HashMap", "HashSet", "BTreeMap", "BTreeSet", "Duration", "Instant", "bool", "char", "str"];
    plain.contains(&kind) || (kind.starts_with(['u', 'i', 'f']) && kind[1..].parse::<u32>().is_ok()) || ["usize", "isize"].contains(&kind)
}

fn names_of(p: &syn::Pat) -> Vec<String> {
    places_of(p).into_iter().map(|p| p.0).collect()
}

fn places_of(p: &syn::Pat) -> Vec<(String, usize)> {
    struct Names(Vec<(String, usize)>);
    impl<'a> Visit<'a> for Names {
        fn visit_pat_ident(&mut self, p: &'a syn::PatIdent) {
            self.0.push((p.ident.to_string(), range(&p.ident).start));
            visit::visit_pat_ident(self, p);
        }
    }
    let mut n = Names(Vec::new());
    n.visit_pat(p);
    n.0
}

fn is_declared_by(s: &syn::Stmt, at: usize) -> bool {
    matches!(s, syn::Stmt::Local(l) if range(&l.pat).contains(&at))
}

/// Where a variable is named, also in `"{name}"`.
fn uses_of<'a>(name: &'a str, code: &'a str, within: Range<usize>) -> impl Iterator<Item = usize> + 'a {
    let part = &code[within.clone()];
    part.match_indices(name).map(move |(i, _)| within.start + i).filter(move |&i| {
        let (before, after) = (&code[..i], &code[i + name.len()..]);
        let whole = !before.ends_with(text::is_name_char) && !after.starts_with(text::is_name_char);
        let member = before.ends_with('.') && !before.ends_with("..");
        let field = after.trim_start().starts_with(':') && !after.trim_start().starts_with("::") && before.trim_end().ends_with(['{', ',']);
        let comment = before[before.rfind('\n').map_or(0, |n| n + 1)..].trim_start().starts_with("//");
        // `{name}` and `{name:?}` in a text are uses.
        let format = before.ends_with('{') && after.starts_with(['}', ':']);
        whole && !member && !comment && (!field || format)
    })
}

/// Whether evaluating this does more than looking.
fn runs(e: &syn::Expr) -> bool {
    let mut v = Effects::default();
    v.visit_expr(e);
    v.runs
}

/// Whether evaluating `code` has side effects (e.g., calls a non-pure function).
pub fn has_effects(code: &str) -> bool {
    syn::parse_str::<syn::Expr>(code).map_or(true, |e| runs(&e))
}

/// Whether the program could do something else if two expressions changed places.
pub fn order_matters(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (syn::parse_str::<syn::Expr>(a), syn::parse_str::<syn::Expr>(b)) else { return true };
    match (runs(&a), runs(&b)) {
        (false, false) => false,
        (true, true) => true,
        (true, false) => touched_in(&a).iter().any(|n| names_in(&b).contains(n)),
        (false, true) => touched_in(&b).iter().any(|n| names_in(&a).contains(n)),
    }
}

/// Variables that an expression could change: what it calls methods of, borrows as `&mut` or assigns to.
fn touched_in(e: &syn::Expr) -> Vec<String> {
    struct Touched(Vec<String>);
    impl<'a> Visit<'a> for Touched {
        fn visit_expr(&mut self, e: &'a syn::Expr) {
            match e {
                syn::Expr::MethodCall(m) if method_runs(m) => self.0.extend(names_in(&m.receiver)),
                syn::Expr::Reference(r) if r.mutability.is_some() => self.0.extend(names_in(&r.expr)),
                syn::Expr::Assign(a) => self.0.extend(names_in(&a.left)),
                syn::Expr::Binary(b) if is_assigning(&b.op) => self.0.extend(names_in(&b.left)),
                syn::Expr::Macro(m) => self.0.extend(m.mac.tokens.clone().into_iter().filter_map(|t| match t {
                    TokenTree::Ident(i) => Some(i.to_string()),
                    _ => None,
                })),
                _ => {}
            }
            visit::visit_expr(self, e);
        }
    }
    let mut v = Touched(Vec::new());
    v.visit_expr(e);
    v.0
}

fn call_runs(c: &syn::ExprCall) -> bool {
    let syn::Expr::Path(p) = &*c.func else { return true };
    let Some(last) = p.path.segments.last() else { return true };
    let last = last.ident.to_string();
    !last.starts_with(char::is_uppercase) && !["new", "default", "from", "with_capacity"].contains(&last.as_str())
}

fn method_runs(m: &syn::ExprMethodCall) -> bool {
    !LOOKING.contains(&m.method.to_string().as_str())
}

fn macro_runs(m: &syn::Macro) -> bool {
    !m.path.segments.last().is_some_and(|s| PLAIN_MACROS.contains(&s.ident.to_string().as_str())) || calls_in(m.tokens.clone(), usize::MAX)
}

/// Whether tokens before `end` have a call.
fn calls_in(tokens: proc_macro2::TokenStream, end: usize) -> bool {
    let mut named = false;
    for t in tokens {
        if t.span().byte_range().start >= end {
            return false;
        }
        match &t {
            TokenTree::Group(g) => {
                if g.delimiter() == proc_macro2::Delimiter::Parenthesis && named && t.span().byte_range().end <= end {
                    return true;
                }
                if calls_in(g.stream(), end) {
                    return true;
                }
                named = false;
            }
            TokenTree::Ident(i) => {
                let i = i.to_string();
                named = !LOOKING.contains(&i.as_str()) && !i.starts_with(char::is_uppercase);
            }
            _ => named = false,
        }
    }
    false
}

#[derive(Default)]
struct Effects {
    runs: bool,
}

impl<'a> Visit<'a> for Effects {
    fn visit_expr(&mut self, e: &'a syn::Expr) {
        self.runs |= match e {
            // What it does happens when it is called.
            syn::Expr::Closure(_) => return,
            syn::Expr::Call(c) => call_runs(c),
            syn::Expr::MethodCall(m) => method_runs(m),
            syn::Expr::Binary(b) => is_assigning(&b.op),
            syn::Expr::Await(_)
            | syn::Expr::Try(_)
            | syn::Expr::Assign(_)
            | syn::Expr::Return(_)
            | syn::Expr::Break(_)
            | syn::Expr::Continue(_)
            | syn::Expr::Loop(_)
            | syn::Expr::While(_)
            | syn::Expr::ForLoop(_)
            | syn::Expr::Unsafe(_)
            | syn::Expr::Yield(_) => true,
            _ => false,
        };
        visit::visit_expr(self, e);
    }

    fn visit_macro(&mut self, m: &'a syn::Macro) {
        self.runs |= macro_runs(m);
    }

    fn visit_item(&mut self, _: &'a syn::Item) {}
}

fn is_assigning(op: &syn::BinOp) -> bool {
    use syn::BinOp::*;
    matches!(
        op,
        AddAssign(_)
            | SubAssign(_)
            | MulAssign(_)
            | DivAssign(_)
            | RemAssign(_)
            | BitXorAssign(_)
            | BitAndAssign(_)
            | BitOrAssign(_)
            | ShlAssign(_)
            | ShrAssign(_)
    )
}

/// Goes through a statement in the order it is evaluated in, up to one place.
struct Order {
    at: usize,
    /// The place is an expression, not a variable.
    whole: Option<Range<usize>>,
    found: bool,
    /// Something else runs before that place.
    before: bool,
    /// Whether that place is reached depends on something, or it is reached again and again.
    depends: bool,
}

impl Order {
    fn part(&mut self, r: Range<usize>) {
        if !self.found && r.contains(&self.at) {
            (self.depends, self.found) = (true, true);
        }
    }
}

impl<'a> Visit<'a> for Order {
    fn visit_expr(&mut self, e: &'a syn::Expr) {
        if self.found {
            return;
        }
        if self.whole.as_ref() == Some(&range(e)) {
            self.found = true;
            return;
        }
        match e {
            syn::Expr::Path(p) if self.whole.is_none() && range(p).contains(&self.at) => self.found = true,
            syn::Expr::Closure(c) => self.part(range(c)),
            syn::Expr::Async(c) => self.part(range(c)),
            syn::Expr::If(i) => {
                self.visit_expr(&i.cond);
                self.part(range(i));
            }
            syn::Expr::Match(m) => {
                self.visit_expr(&m.expr);
                self.part(range(m));
            }
            syn::Expr::ForLoop(f) => {
                self.visit_expr(&f.expr);
                self.part(range(f));
            }
            syn::Expr::While(w) => self.part(range(w)),
            syn::Expr::Loop(l) => self.part(range(l)),
            syn::Expr::Binary(b) if matches!(b.op, syn::BinOp::And(_) | syn::BinOp::Or(_)) => {
                self.visit_expr(&b.left);
                self.part(range(&b.right));
            }
            syn::Expr::Assign(a) => {
                self.visit_expr(&a.right);
                self.visit_expr(&a.left);
            }
            _ => visit::visit_expr(self, e),
        }
        // Of what holds the place, only the parts before it have run.
        if !self.found && !matches!(e, syn::Expr::Closure(_)) {
            let mut own = Effects::default();
            own.visit_expr(e);
            self.before |= own.runs;
        }
    }

    fn visit_field_value(&mut self, f: &'a syn::FieldValue) {
        if range(f).contains(&self.at) && f.colon_token.is_none() {
            self.found = true;
        }
        visit::visit_field_value(self, f);
    }

    fn visit_macro(&mut self, m: &'a syn::Macro) {
        if self.found {
            return;
        }
        if range(m).contains(&self.at) {
            self.found = true;
            self.before |= calls_in(m.tokens.clone(), self.at);
        }
    }

    fn visit_item(&mut self, _: &'a syn::Item) {}
}

/// Variables that an expression reads.
fn names_in(e: &syn::Expr) -> Vec<String> {
    struct Names(Vec<String>);
    impl<'a> Visit<'a> for Names {
        fn visit_expr_path(&mut self, p: &'a syn::ExprPath) {
            self.0.extend(p.path.get_ident().map(|i| i.to_string()).filter(|n| !n.starts_with(char::is_uppercase)));
        }
    }
    let mut n = Names(Vec::new());
    n.visit_expr(e);
    n.0
}

/// Whether code gives a variable, or something in it, another value.
fn is_changed(name: &str, code: &str, within: Range<usize>) -> bool {
    let mutable =
        name == "self" || code[..within.start].contains(&format!("mut {name}")) || code[..within.start].contains(&format!("{name}: &mut "));
    uses_of(name, code, within).any(|i| {
        if code[..i].trim_end().ends_with("&mut") {
            return true;
        }
        let mut rest = &code[i + name.len()..];
        // `.field` and `[..]` after it
        loop {
            if let Some(r) = rest.strip_prefix('.') {
                let n = r.find(|c| !text::is_name_char(c)).unwrap_or(r.len());
                if r[n..].starts_with('(') {
                    return mutable && !LOOKING.contains(&&r[..n]);
                }
                if n == 0 {
                    return false;
                }
                rest = &r[n..];
            } else if rest.starts_with('[') {
                let Some(n) = rest.find(']') else { return false };
                rest = &rest[n + 1..];
            } else {
                break;
            }
        }
        let rest = rest.trim_start();
        let op = rest.trim_start_matches(['+', '-', '*', '/', '%', '^', '&', '|', '<', '>']);
        op.starts_with('=')
            && !op.starts_with("==")
            && !op.starts_with("=>")
            && !(rest.len() - op.len() == 1 && rest.starts_with(['<', '>']))
    })
}

/// The `let` that the name at a place comes from.
struct Declared<'a> {
    name: &'a str,
    at: usize,
    found: Option<(&'a syn::Block, usize)>,
}

impl<'a> Visit<'a> for Declared<'a> {
    fn visit_block(&mut self, b: &'a syn::Block) {
        if !range(b).contains(&self.at) {
            return;
        }
        for (i, s) in b.stmts.iter().enumerate() {
            let syn::Stmt::Local(l) = s else { continue };
            let simple = matches!(&l.pat, syn::Pat::Ident(p) if p.ident == self.name)
                || matches!(&l.pat, syn::Pat::Type(t) if matches!(&*t.pat, syn::Pat::Ident(p) if p.ident == self.name));
            let here = range(&l.pat).contains(&self.at);
            if simple && (here || range(l).end <= self.at) {
                self.found = Some((b, i));
            }
        }
        visit::visit_block(self, b);
    }
}

/// The block that has the selected statements.
struct Statements<'a> {
    cut: Range<usize>,
    found: Option<&'a syn::Block>,
}

impl<'a> Visit<'a> for Statements<'a> {
    fn visit_block(&mut self, b: &'a syn::Block) {
        let has = |s: &syn::Stmt| self.cut.start <= range(s).start && range(s).end <= self.cut.end;
        if b.stmts.iter().any(has) && range(b).start < self.cut.start && self.cut.end < range(b).end {
            self.found.get_or_insert(b);
        }
        visit::visit_block(self, b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inline(body: &str, mark: &str) -> Option<String> {
        let code = format!("fn f() {{\n{body}\n}}\n");
        inlined(&code, code.find(mark).unwrap() + 4, &Types { kind: &|_| None, drops: &|_| false })
    }

    #[test]
    fn a_variable_is_written_out_only_where_that_changes_nothing() {
        for right in [
            "let a = tick(1); a + tick(2)",
            "let a = tick(1); println!(\"{}\", a);",
            "let a = tick(1); let c = b.len(); f(c, a)",
            "let a = tick(1); if a > 1 { x() }",
            "let a = b.len(); g(); h(a); a",
            "let a = Some(3); if x() { y(a) } else { z(a) }",
            "let a = tick(1); let b = S { a };",
            "let a = tick(1); let a = a + 1; g(a); a",
        ] {
            assert_eq!(inline(right, "let a"), None, "{right}");
        }
        for (wrong, why) in [
            ("let a = tick(1); let b = tick(2); b - a", "after code"),
            ("let a = tick(1); if a == 1 { return; } out.push(a);", "2 times"),
            ("let a = tick(1); f(tick(2), a)", "after code"),
            ("let a = tick(1); println!(\"{} {}\", tick(2), a);", "after code"),
            ("let a = tick(1); println!(\"{a} {a}\");", "2 times"),
            ("let a = tick(1); if x { y(a) }", "sometimes"),
            ("let a = tick(1); x && a", "sometimes"),
            ("let a = tick(1); all.map(|b| b + a)", "sometimes"),
            ("let a = tick(1); g()", "no longer"),
            ("let mut n = 1; let a = n; n += 1; a", "`n` may change"),
            ("let mut n = v(); let a = n.len(); n.push(1); a", "`n` may change"),
            ("let a = s.next()?; a", "after"),
        ] {
            let said = inline(wrong, "let a");
            // The last one is right.
            assert_eq!(said.is_some(), why != "after", "{wrong}: {said:?}");
            assert!(said.is_none_or(|s| s.contains(why)), "{wrong}");
        }
    }

    #[test]
    fn an_expression_is_taken_out_only_where_that_changes_nothing() {
        for (body, value, why) in [
            ("let x = tick(1) + 2;", "tick(1)", ""),
            ("f(a.len(), tick(1));", "tick(1)", ""),
            ("f(tick(2), a.len());", "a.len()", ""),
            ("x && a.len() > 2", "a.len()", ""),
            ("if x { y(tick(1)) }", "tick(1)", ""),
            ("all.map(|a| a + tick(1));", "tick(1)", ""),
            ("match x { 1 => tick(1) + 1, _ => 2 }", "tick(1)", ""),
            ("for a in tick(1) { b(a) }", "tick(1)", ""),
            ("f(tick(2), tick(1));", "tick(1)", "before code"),
            ("x && tick(1) > 2", "tick(1)", "sometimes"),
            ("!v.is_empty() && v[0] == 1", "v[0]", "sometimes"),
            ("while i < 3 { i += 1; }", "i < 3", "each round"),
            ("match x { 71 => y, _ => 2 }", "71", "part of a pattern"),
            ("if let Some(71) = x { y }", "71", "part of a pattern"),
            ("match x { a if a == 71 => y, _ => 2 }", "a == 71", ""),
            ("if x { 1 } else if tick(1) { 2 } else { 3 }", "tick(1)", "sometimes"),
        ] {
            let code = format!("fn f() {{\n{body}\n}}\n");
            let at = code.find(value).unwrap();
            let said = taken_out(&code, at..at + value.len());
            assert_eq!(said.is_some(), !why.is_empty(), "{body}: {said:?}");
            assert!(said.is_none_or(|s| s.contains(why)), "{body}");
        }
    }

    #[test]
    fn a_guard_stays_where_it_is() {
        let code = "fn f() {\n    let _g = G(7);\n    let h = lock();\n    let n = 3;\n    tick(n)\n}\n";
        let ask = |from: &str, to: &str, kind: &str| {
            let end = code.find(to).unwrap() + to.len();
            let types = Types { kind: &|_| (!kind.is_empty()).then(|| kind.to_owned()), drops: &|t| t == "G" };
            extracted(code, code.find(from).unwrap()..end, &types)
        };
        assert!(ask("let _g", "G(7);", "G").unwrap().contains("`_g` would be dropped"));
        assert!(ask("let _g", "G(7);", "").is_some());
        assert_eq!(ask("let _g", "G(7);", "u32"), None);
        assert!(ask("let h", "lock();", "std::sync::MutexGuard<'_, u8>").unwrap().contains("`h`"));
        assert_eq!(ask("let h", "lock();", "Vec<u8>"), None);
        assert_eq!(ask("let _g", "tick(n)", "G"), None);
    }
}

//! Where the type of a value comes from. PHP enforces a written type; one that only a docblock
//! gives, or that a container works out at run time, is a guess.

use phpantom_lsp::Backend;
use phpantom_lsp::types::ClassLikeKind;

/// Whether the type of an expression is a guess. `at` is where it ends in the text.
pub fn is_guess(b: &Backend, text: &str, at: usize, expression: &str) -> bool {
    follow(b, text, at, expression, 0)
}

fn is_name(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The text without the name it ends with, and that name.
fn last_name(text: &str) -> (&str, &str) {
    let start = text.trim_end_matches(is_name).len();
    text.split_at(start)
}

fn follow(b: &Backend, text: &str, at: usize, expression: &str, depth: usize) -> bool {
    let e = expression.trim();
    if depth <= 5
        && let Some(results) = results(e)
    {
        return results.iter().any(|r| follow(b, text, at, r, depth + 1));
    }
    // A subclass can have another value for the constant.
    if e.to_ascii_lowercase().strip_prefix("static::").is_some_and(|n| !n.is_empty() && n.chars().all(is_name)) {
        return true;
    }
    // `new $this->name()`: what is in the variable is a class or an object.
    if e.strip_prefix("new").is_some_and(|r| r.trim_start().starts_with(['$', '('])) {
        return true;
    }
    if let Some(copied) = e.strip_prefix("clone").filter(|r| r.starts_with([' ', '(', '\n'])) {
        return follow(b, text, at, copied, depth + 1);
    }
    let first = last_name(&e[..e.find(|c: char| !is_name(c)).unwrap_or(e.len())]).1.to_ascii_lowercase();
    if depth > 5 || e.is_empty() || ["new", "clone", "fn", "function", "static", "match", "throw", "include", "require"].contains(&first.as_str()) && !e[first.len()..].starts_with("::") {
        return false;
    }
    if e.ends_with(')') {
        let Some(open) = opening(e) else { return false };
        // `(new $name())`
        if open == 0 {
            return follow(b, text, at, &e[1..e.len() - 1], depth + 1);
        }
        let (before, name) = last_name(e[..open].trim_end());
        let given = || arguments(&e[open + 1..e.len() - 1]).iter().any(|a| follow(b, text, at, a, depth + 1));
        return !name.is_empty() && call(b, before.trim_end(), name, given);
    }
    if e.ends_with(']') {
        // An element, not `[1, 2]`: arrays have no types for what is in them.
        return e.rfind('[').is_some_and(|i| e[..i].trim_end().ends_with(|c: char| is_name(c) || matches!(c, ')' | ']')));
    }
    let (before, name) = last_name(e);
    if let Some(before) = before.strip_suffix('$')
        && before.is_empty()
        && name != "this"
    {
        return variable(b, text, at, name, depth);
    }
    if before.ends_with("->") || before.ends_with("::$") {
        let index = b.fqn_class_index().read();
        let mut all = index.values().flat_map(|c| c.properties.iter()).filter(|p| p.name.trim_start_matches('$') == name);
        return all.any(|p| p.native_type_hint.is_none());
    }
    false
}

/// What `a ? b : c` or `a ?? b` may give.
fn results(e: &str) -> Option<Vec<&str>> {
    let cuts = top_level(e, |rest, before| match rest.as_bytes() {
        [b'?', b'?', ..] => 2,
        [b'?', b'-', b'>', ..] => 0,
        [b'?', ..] => 1,
        [b':', b':', ..] => 0,
        [b':', ..] if !before.ends_with(':') => 1,
        _ => 0,
    });
    let &(first, length) = cuts.first()?;
    let mut parts = Vec::new();
    let mut from = 0;
    for (at, n) in cuts {
        parts.push(e[from..at].trim());
        from = at + n;
    }
    parts.push(e[from..].trim());
    // The condition is a result only of `??` and `?:`.
    if length == 1 && !e[first + 1..].trim_start().starts_with(':') {
        parts.remove(0);
    }
    parts.retain(|p| !p.is_empty());
    Some(parts)
}

fn arguments(list: &str) -> Vec<&str> {
    let mut from = 0;
    let mut out = Vec::new();
    for (at, _) in top_level(list, |rest, _| usize::from(rest.starts_with(','))) {
        out.push(&list[from..at]);
        from = at + 1;
    }
    out.push(&list[from..]);
    out
}

/// The places outside of brackets and strings where `cut`, given the text from there and before it,
/// says how many bytes to cut out.
fn top_level(text: &str, cut: impl Fn(&str, &str) -> usize) -> Vec<(usize, usize)> {
    let (mut depth, mut quote, mut skip, mut out) = (0i32, None, 0, Vec::new());
    for (i, c) in text.char_indices() {
        if i < skip {
            continue;
        }
        match (quote, c) {
            (Some(_), '\\') => skip = i + 2,
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => depth -= 1,
            _ if depth == 0 => {
                let n = cut(&text[i..], &text[..i]);
                if n > 0 {
                    out.push((i, n));
                    skip = i + n;
                }
            }
            _ => {}
        }
    }
    out
}

/// Whether any function or method of this name leaves its result to a docblock. `given` says whether
/// an argument is a guess.
fn call(b: &Backend, before: &str, name: &str, given: impl FnOnce() -> bool) -> bool {
    let vague = |t: Option<String>| t.is_none_or(|t| ["mixed", "object", "iterable", "array"].contains(&t.trim_start_matches('?').to_ascii_lowercase().as_str()));
    if before.ends_with("->") || before.ends_with("::") {
        let index = b.fqn_class_index().read();
        let mut all = index.values().flat_map(|c| c.methods.iter()).filter(|m| m.name.eq_ignore_ascii_case(name)).peekable();
        // One of a package that isn't there.
        return all.peek().is_none()
            || all.any(|m| {
                let native = m.native_return_type.as_ref().map(ToString::to_string);
                vague(native.clone()) || m.return_type.as_ref().is_some_and(|t| is_closer(&t.to_string(), native.as_deref().unwrap_or_default()))
            });
    }
    if before.ends_with('$') {
        return true;
    }
    let below = |n: &str| n.rsplit('\\').next().is_some_and(|n| n.eq_ignore_ascii_case(name));
    let depends = {
        let all = b.global_functions().read();
        let mut depends = false;
        for (_, (from, f)) in all.iter().filter(|(n, _)| below(n)) {
            let returns = f.native_return_type_str();
            if from.starts_with("file:") && vague(returns.clone()) {
                return true;
            }
            // `str_replace` gives an array for an array, and `current` what is in one.
            depends |= returns.is_none_or(|t| t == "mixed" || t.contains("array"));
        }
        depends
    };
    depends && given()
}

/// Whether the docblock names a class that the written type doesn't.
fn is_closer(told: &str, written: &str) -> bool {
    let classes = |t: &str| t.split(|c: char| !is_name(c) && c != '\\' && c != '$').filter(|w| w.starts_with(|c: char| c.is_uppercase() || c == '\\')).map(str::to_owned).collect::<Vec<_>>();
    let written = classes(written);
    !written.is_empty() && classes(told).iter().any(|c| !written.contains(c))
}

/// Looks backwards for what gave a variable its value: an assignment, a loop or a parameter.
fn variable(b: &Backend, text: &str, at: usize, name: &str, depth: usize) -> bool {
    let wanted = format!("${name}");
    let at = at.min(text.len());
    let start = function_start(&text[..at]);
    for (i, _) in text[start..at].rmatch_indices(&wanted) {
        let i = start + i;
        let after = &text[i + wanted.len()..];
        if after.starts_with(is_name) {
            continue;
        }
        let (before, after) = (text[..i].trim_end(), after.trim_start());
        let (rest, word) = last_name(before);
        // `/** @var A $x */`, over an assignment or alone.
        let line = text[..i].rsplit('\n').next().unwrap_or_default();
        if line.contains("@var ") && !line.contains("*/") {
            return true;
        }
        if word.eq_ignore_ascii_case("as") || before.ends_with("=>") && in_a_loop(before) {
            return true;
        }
        if let Some(open) = opened(before)
            && has_parameters(text[..open].trim_end())
        {
            let typed = before.trim_end_matches(['&', '.']).trim_end();
            return !typed.ends_with(|c: char| is_name(c) || c == ')');
        }
        let Some(value) = after.strip_prefix('=').filter(|v| !v.starts_with(['=', '>'])) else { continue };
        // `$a = &$b`, `$a =& f()`
        let value = value.trim_start().trim_start_matches('&');
        // `const A $x = 1` and `static $x = 1` are assignments too; `$a->$x = 1` is not.
        if rest.ends_with("->") && word.is_empty() {
            continue;
        }
        let value = statement(value);
        // `$a = f($a)`, seen from the argument.
        if value.as_ptr() as usize + value.len() >= text.as_ptr() as usize + at {
            continue;
        }
        if word.is_empty() && before.strip_suffix("*/").is_some_and(|c| c[c.rfind("/*").unwrap_or(0)..].contains("@var ")) {
            return true;
        }
        // The value may name the variable itself, as it was before.
        if follow(b, text, i, value, depth + 1) {
            return true;
        }
        // One in an `if` that is over may not have happened: then it is the one before.
        if !leaves_a_block(&text[i..at]) {
            return false;
        }
    }
    false
}

fn leaves_a_block(text: &str) -> bool {
    let mut depth = 0i32;
    text.bytes().any(|c| {
        depth += match c {
            b'{' => 1,
            b'}' => -1,
            _ => 0,
        };
        depth < 0
    })
}

/// Where the parameters begin of the function or method that the end of the text is in. Closures
/// don't count, as they get variables from around them.
fn function_start(text: &str) -> usize {
    let mut depth = 0i32;
    for (i, c) in text.bytes().enumerate().rev() {
        match c {
            b'}' => depth += 1,
            b'{' if depth > 0 => depth -= 1,
            b'{' => {
                let Some(end) = text[..i].rfind(')') else { return 0 };
                let result = text[end + 1..i].trim();
                if !result.is_empty() && !result.starts_with(':') {
                    continue;
                }
                let Some(open) = opening(&text[..=end]) else { continue };
                let (before, name) = last_name(text[..open].trim_end());
                if !name.is_empty() && last_name(before.trim_end().trim_end_matches('&').trim_end()).1.eq_ignore_ascii_case("function") {
                    return open;
                }
            }
            _ => {}
        }
    }
    0
}

/// The start of the text, up to where its statement or bracket ends.
fn statement(text: &str) -> &str {
    let (mut depth, mut quote) = (0i32, None);
    let end = text.char_indices().find(|&(i, c)| {
        match (quote, c) {
            (Some(q), _) if c == q && !text[..i].ends_with('\\') => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => depth -= 1,
            (None, ';' | ',') if depth == 0 => return true,
            // `<?php $a = b() ?>`
            (None, '?') if text[i..].starts_with("?>") => return true,
            _ => {}
        }
        depth < 0
    });
    &text[..end.map_or(text.len(), |(i, _)| i)]
}

/// Where the bracket that is open at the end of the text begins, if it is a parenthesis.
fn opened(text: &str) -> Option<usize> {
    let mut depth = 0;
    let found = text.bytes().enumerate().rev().take(5000).find(|(_, c)| {
        depth += match c {
            b')' | b']' | b'}' => 1,
            b'(' | b'[' | b'{' => -1,
            _ => 0,
        };
        depth < 0 || *c == b';' && depth == 0
    });
    found.filter(|(_, c)| *c == b'(').map(|(i, _)| i)
}

fn has_parameters(before: &str) -> bool {
    let word = |t: &str| last_name(t).1.to_ascii_lowercase();
    let is = |w: String| w == "function" || w == "fn";
    is(word(before.trim_end_matches('&').trim_end())) || is(word(last_name(before).0.trim_end().trim_end_matches('&').trim_end()))
}

fn in_a_loop(before: &str) -> bool {
    opened(before).is_some_and(|i| last_name(before[..i].trim_end()).1.eq_ignore_ascii_case("foreach"))
}

/// Where the parenthesis that ends the text was opened.
pub fn opening(text: &str) -> Option<usize> {
    let mut depth = 0;
    text.bytes().enumerate().rev().take(5000).find_map(|(i, c)| {
        depth += match c {
            b')' => 1,
            b'(' => -1,
            _ => 0,
        };
        (depth == 0).then_some(i)
    })
}

/// Whether a method that an interface or a class asks `expected` arguments for does with `given`
/// in something below it. The object can be one of those.
pub fn may_take_fewer(b: &Backend, method: &str, expected: usize, given: usize) -> bool {
    let index = b.fqn_class_index().read();
    let required = |c: &phpantom_lsp::ClassInfo| {
        c.methods.iter().find(|m| m.name.eq_ignore_ascii_case(method)).map(|m| m.parameters.iter().filter(|p| p.is_required).count())
    };
    let above: Vec<String> = index.values().filter(|c| c.kind != ClassLikeKind::Enum && required(c) == Some(expected)).map(|c| c.fqn().to_string()).collect();
    !above.is_empty()
        && index.values().any(|c| required(c).is_some_and(|r| r <= given) && above.iter().any(|a| crate::certainty::descends(&index, &c.fqn(), a, false)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_a_variable_to_where_its_type_is_written() {
        let b = Backend::new_headless();
        let guess = |code: &str| {
            let at = code.rfind("$x").unwrap();
            is_guess(&b, code, at, "$x")
        };
        assert!(!guess("function f(A $x) { $x->a(); }"));
        assert!(!guess("function f(int $n = 1, ?A &$x = null) { $x->a(); }"));
        assert!(guess("function f(int $n, $x) { $x->a(); }"));
        assert!(guess("function f(A $x) { foreach ($x as $k => $x) { $x->a(); } }"));
        assert!(guess("foreach ($all as $x) { $x->a(); }"));
        assert!(!guess("$x = new A(1); $x->a();"));
        assert!(!guess("$x = $y = new A; $x->a();"));
        assert!(guess("$x = $all['a']; $x->a();"));
        assert!(!guess("$x = ['a' => 1]; $x->a();"));
        assert!(guess("$y = $all[0]; $x = $y; if ($x == 1) $x->a();"));
        assert!(guess("$x = $make(1); $x->a();"));
        assert!(!guess("f(fn(A $x) => $x->a());"));
        assert!(guess("f(fn($x) => $x->a());"));
    }
}

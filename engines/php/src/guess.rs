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
    let first = last_name(&e[..e.find(|c: char| !is_name(c)).unwrap_or(e.len())]).1.to_ascii_lowercase();
    if depth > 5 || e.is_empty() || ["new", "clone", "fn", "function", "static", "match", "throw", "include", "require"].contains(&first.as_str()) {
        return false;
    }
    if e.ends_with(')') {
        let Some(open) = opening(e) else { return false };
        let (before, name) = last_name(e[..open].trim_end());
        return !name.is_empty() && call(b, before.trim_end(), name);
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

/// Whether any function or method of this name leaves its result to a docblock.
fn call(b: &Backend, before: &str, name: &str) -> bool {
    let vague = |t: Option<String>| t.is_none_or(|t| ["mixed", "object", "iterable", "array"].contains(&t.trim_start_matches('?').to_ascii_lowercase().as_str()));
    if before.ends_with("->") || before.ends_with("::") {
        let index = b.fqn_class_index().read();
        let mut all = index.values().flat_map(|c| c.methods.iter()).filter(|m| m.name.eq_ignore_ascii_case(name));
        return all.any(|m| vague(m.native_return_type.as_ref().map(ToString::to_string)));
    }
    if before.ends_with('$') {
        return true;
    }
    let below = |n: &str| n.rsplit('\\').next().is_some_and(|n| n.eq_ignore_ascii_case(name));
    b.global_functions().read().iter().any(|(n, (from, f))| below(n) && from.starts_with("file:") && vague(f.native_return_type_str()))
}

/// Looks backwards for what gave a variable its value: an assignment, a loop or a parameter.
fn variable(b: &Backend, text: &str, at: usize, name: &str, depth: usize) -> bool {
    let wanted = format!("${name}");
    for (i, _) in text[..at.min(text.len())].rmatch_indices(&wanted) {
        let after = &text[i + wanted.len()..];
        if after.starts_with(is_name) {
            continue;
        }
        let (before, after) = (text[..i].trim_end(), after.trim_start());
        let (rest, word) = last_name(before);
        if word.eq_ignore_ascii_case("as") || before.ends_with("=>") && in_a_loop(before) {
            return true;
        }
        if let Some(open) = opened(before)
            && has_parameters(text[..open].trim_end())
        {
            let typed = before.trim_end_matches(['&', '.']).trim_end();
            return !typed.ends_with(|c: char| is_name(c) || c == ')');
        }
        let Some(value) = after.strip_prefix('=').filter(|v| !v.starts_with(['=', '>', '&'])) else { continue };
        // `const A $x = 1` and `static $x = 1` are assignments too; `$a->$x = 1` is not.
        if rest.ends_with("->") && word.is_empty() {
            continue;
        }
        // The value may name the variable itself, as it was before.
        return follow(b, text, i, statement(value), depth + 1);
    }
    false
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

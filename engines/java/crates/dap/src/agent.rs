//! semadex: values for an agent, which reads them in one go instead of opening them one by one:
//! `Cart { items: [Item { name: "tea", price: 2 }], total: null }`. Also what Kotlin calls its
//! variables, whose names in the class file say how they were compiled.

use std::rc::Rc;

use crate::{
    evaluator::{is_subtype, Cx, Val},
    jdwp::{simple_name, FieldInfo, Value, Vm},
    session::{Session, VarRef},
    variables::find_field,
};

const DEPTH: usize = 4;
/// Parts of an object or a collection that are shown.
const PARTS: usize = 12;
/// Values in one text, as each takes a few questions to the JVM.
const VALUES: usize = 80;
const TEXT: usize = 200;

/// Libraries whose objects say best themselves what they are.
pub(crate) const PLATFORM: [&str; 6] = [
    "Ljava/",
    "Ljavax/",
    "Ljdk/",
    "Lsun/",
    "Lkotlin/",
    "Lkotlinx/",
];

pub(crate) struct Budget(usize);

impl Session {
    pub(crate) fn deep(&mut self, vm: &Rc<Vm>, value: &Value, declared: Option<&str>) -> String {
        self.deep_value(vm, value, declared, DEPTH, &mut Budget(VALUES))
    }

    fn deep_value(
        &mut self,
        vm: &Rc<Vm>,
        value: &Value,
        declared: Option<&str>,
        depth: usize,
        budget: &mut Budget,
    ) -> String {
        budget.0 = budget.0.saturating_sub(1);
        let described = self.describe(vm, value, declared);
        let id = match described.reference {
            None if described.value.starts_with('"') => {
                return match depth == DEPTH {
                    true => described.value,
                    false => cut(&described.value),
                }
            }
            // Empty collections have nothing to open either.
            None if described.value.contains(" size=") => match value.object_id() {
                Some(id) => id,
                None => return described.value,
            },
            None | Some(VarRef::Load(_)) => return described.value,
            Some(VarRef::Object(id) | VarRef::Collection(id) | VarRef::Array { id, .. }) => id,
            Some(_) => return described.value,
        };
        let shown = self.deep_object(vm, id, depth, budget, &described.value);
        shown.unwrap_or(described.value)
    }

    fn deep_object(
        &mut self,
        vm: &Rc<Vm>,
        id: u64,
        depth: usize,
        budget: &mut Budget,
        short: &str,
    ) -> anyhow::Result<String> {
        let class = vm.object_type(id)?;
        let signature = vm.class_signature(class)?;
        if let Some(element) = signature.strip_prefix('[') {
            return self.deep_list(vm, id, false, Some(element), depth, budget);
        }
        if PLATFORM.iter().any(|p| signature.starts_with(p)) {
            // What `by lazy` has computed, if anything.
            if signature.ends_with("LazyImpl;") {
                if let Some((_, field)) = find_field(vm, class, "_value")? {
                    let value = vm.object_values(id, &[field.id])?;
                    let value = value.first().copied().unwrap_or(Value::Void);
                    if let Some(inner) = value.object_id().filter(|id| *id != 0) {
                        let class = vm.object_type(inner)?;
                        if vm
                            .class_signature(class)?
                            .ends_with("/UNINITIALIZED_VALUE;")
                        {
                            return Ok("not computed yet".to_owned());
                        }
                    }
                    return Ok(self.deep_value(vm, &value, None, depth, budget));
                }
            }
            if short.contains(" size=0") {
                let map = is_subtype(vm, class, &signature, "Ljava/util/Map;")?;
                return Ok(if map { "{}" } else { "[]" }.to_owned());
            }
            let list = ["Ljava/util/Collection;", "Ljava/util/Map;"]
                .iter()
                .any(|s| is_subtype(vm, class, &signature, s).unwrap_or(false));
            if list {
                if let VarRef::Elements { array, entries, .. } = self.collection_elements(vm, id)? {
                    return self.deep_list(vm, array, entries, None, depth, budget);
                }
            }
            let methods = self.methods_named(vm, class, "toString")?;
            let own = methods
                .iter()
                .find(|(_, m)| m.signature == "()Ljava/lang/String;");
            let own = own.is_some_and(|(c, _)| {
                vm.class_signature(*c)
                    .is_ok_and(|s| s != "Ljava/lang/Object;")
            });
            let name = plain_name(&signature);
            if !own {
                return Ok(name);
            }
            let frame = self.last_frame(vm);
            let mut cx = Cx::new(vm.clone(), frame.ok_or_else(not_stopped)?, true);
            let text = self.call_no_arg(&mut cx, id, "toString", "()Ljava/lang/String;")?;
            let text = match text.object_id() {
                Some(text) => cut(&vm.string_value(text)?),
                None => "null".to_owned(),
            };
            // `java.io.IOException: closed` and the like name themselves.
            return Ok(match text.contains(&name) || name == "StringBuilder" {
                true => text,
                false => format!("{name} {text}"),
            });
        }
        // An enum constant.
        if !short.contains('@') {
            return Ok(short.to_owned());
        }
        let name = plain_name(&signature);
        if signature.contains("$$Lambda") || signature.contains("$$ExternalSyntheticLambda") {
            return Ok("a lambda".to_owned());
        }
        if is_subtype(vm, class, &signature, "Ljava/lang/Throwable;")? {
            let message = self.throwable_message(id);
            return Ok(message.map_or(name.clone(), |m| format!("{name}: {}", cut(&m))));
        }
        let mut fields: Vec<(String, Value, String)> = Vec::new();
        for class in vm.class_chain(class)? {
            let own = vm.fields(class)?;
            let shown = |f: &&FieldInfo| !f.is_static() && !f.name.starts_with("this$");
            let own: Vec<_> = own.iter().filter(shown).collect();
            // Of the JDK's classes that others extend, nothing inside matters.
            let platform = vm.class_signature(class)?;
            if own.is_empty() || PLATFORM.iter().any(|p| platform.starts_with(p)) {
                continue;
            }
            let ids: Vec<u64> = own.iter().map(|f| f.id).collect();
            for (field, value) in own.iter().zip(vm.object_values(id, &ids)?) {
                fields.push((kotlin_name(&field.name), value, field.signature.clone()));
            }
        }
        if fields.is_empty() {
            return Ok(name);
        }
        if depth == 0 || budget.0 == 0 {
            return Ok(format!("{name} {{…}}"));
        }
        let more = fields.len().saturating_sub(PARTS);
        let mut parts = Vec::new();
        for (name, value, signature) in fields.iter().take(PARTS) {
            let value = self.unwrapped(vm, value);
            let shown = self.deep_value(vm, &value, Some(signature), depth - 1, budget);
            parts.push(format!("{name}: {shown}"));
        }
        if more > 0 {
            parts.push(format!("… {more} more"));
        }
        Ok(format!("{name} {{ {} }}", parts.join(", ")))
    }

    fn deep_list(
        &mut self,
        vm: &Rc<Vm>,
        array: u64,
        entries: bool,
        element: Option<&str>,
        depth: usize,
        budget: &mut Budget,
    ) -> anyhow::Result<String> {
        let len = vm.array_length(array)?;
        let (open, close) = if entries { ('{', '}') } else { ('[', ']') };
        if len > 0 && (depth == 0 || budget.0 == 0) {
            return Ok(format!("{open}{len} items{close}"));
        }
        let simple = element.is_some_and(|e| e.len() == 1);
        let shown = len.min(if simple { 40 } else { PARTS as i32 });
        let mut parts = Vec::new();
        let values = match shown {
            0 => Vec::new(),
            _ => vm.array_values(array, 0, shown)?,
        };
        for value in values {
            if budget.0 == 0 && !simple {
                break;
            }
            parts.push(match value.object_id() {
                Some(entry) if entries => {
                    let (key, value) = self.entry_parts(vm, entry)?;
                    let key = self.deep_value(vm, &key, None, depth - 1, budget);
                    format!(
                        "{key}: {}",
                        self.deep_value(vm, &value, None, depth - 1, budget)
                    )
                }
                _ => self.deep_value(vm, &value, element, depth - 1, budget),
            });
        }
        let more = len as usize - parts.len();
        if more > 0 {
            parts.push(format!("… {more} more"));
        }
        Ok(format!("{open}{}{close}", parts.join(", ")))
    }

    /// Kotlin keeps a variable that a lambda changes in an object of its own.
    pub(crate) fn unwrapped(&self, vm: &Vm, value: &Value) -> Value {
        let inner = || {
            let id = value.object_id().filter(|id| *id != 0)?;
            let class = vm.object_type(id).ok()?;
            let signature = vm.class_signature(class).ok()?;
            if !signature.starts_with("Lkotlin/jvm/internal/Ref$") {
                return None;
            }
            let (_, field) = find_field(vm, class, "element").ok()??;
            vm.object_values(id, &[field.id]).ok()?.first().copied()
        };
        inner().unwrap_or(*value)
    }

    /// `getX()`, `isX()` or `x()` of an object, for `it.x` in Kotlin. `None` without such a method.
    pub(crate) fn kotlin_property(
        &mut self,
        cx: &mut Cx,
        id: u64,
        name: &str,
    ) -> anyhow::Result<Option<Val>> {
        if !cx.kotlin || !cx.allow_invoke {
            return Ok(None);
        }
        let mut upper = name.to_owned();
        if let Some(first) = upper.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        let class = cx.vm.object_type(id)?;
        for method in [format!("get{upper}"), name.to_owned()] {
            let found = self.methods_named(&cx.vm.clone(), class, &method)?;
            let found = found.iter().find(|(_, m)| m.signature.starts_with("()"));
            if let Some(signature) = found.map(|(_, m)| m.signature.clone()) {
                let value = self.call_no_arg(cx, id, &method, &signature)?;
                // Reading a property is nothing that must not happen twice.
                self.invocations -= 1;
                let returned = signature.trim_start_matches("()").to_owned();
                return Ok(Some(Val::Jdwp(value, Some(returned))));
            }
        }
        Ok(None)
    }
}

fn not_stopped() -> anyhow::Error {
    anyhow::anyhow!("the program is not stopped")
}

/// `Lshop/Cart$Item;` is `Cart.Item`.
fn plain_name(signature: &str) -> String {
    let name = signature
        .trim_start_matches('L')
        .trim_end_matches(';')
        .replace('/', ".");
    simple_name(&name).replace('$', ".")
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(TEXT) {
        Some((at, _)) => format!("{}… ({} characters)", &text[..at], text.chars().count()),
        None => text.to_owned(),
    }
}

/// The variable of the source for one of the class file: `$count` is captured by a lambda, `x$iv`
/// belongs to an inline function, `$this$apply` is a receiver.
pub(crate) fn kotlin_name(name: &str) -> String {
    let name = name.trim_end_matches("$iv").trim_end_matches("$delegate");
    match name.strip_prefix("$this$") {
        Some(function) => format!("this@{function}"),
        None => match name.strip_prefix('$') {
            Some(captured) if !captured.is_empty() => captured.to_owned(),
            _ => name.to_owned(),
        },
    }
}

/// Only says that the code of an inline function or its lambda runs.
pub(crate) fn is_marker(name: &str) -> bool {
    name.starts_with("$i$f$") || name.starts_with("$i$a$")
}

/// Kotlin written so that the parser for Java reads it: `a?.b!!` as `a.b`, `x is T` as
/// `x instanceof T`. Text in quotes stays.
pub(crate) fn java_from_kotlin(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c == '"' || c == '\'' {
            let mut escaped = false;
            let end = rest.char_indices().skip(1).find(|(_, d)| {
                let end = *d == c && !escaped;
                escaped = *d == '\\' && !escaped;
                end
            });
            let end = end.map_or(rest.len(), |(at, _)| at + 1);
            out.push_str(&rest[..end]);
            rest = &rest[end..];
            continue;
        }
        const PAIRS: [(&str, &str); 3] = [("?.", "."), ("!!", ""), (" is ", " instanceof ")];
        // `!!done` is Java too.
        let found = PAIRS.iter().find(|(from, _)| {
            rest.starts_with(from)
                && (*from != "!!"
                    || out.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | ')' | ']')))
        });
        match found {
            Some((from, to)) => {
                out.push_str(to);
                rest = &rest[from.len()..];
            }
            None => {
                out.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_expressions_of_kotlin() {
        let names = [
            "$count",
            "x$iv$iv",
            "$this$apply",
            "lazy$delegate",
            "it",
            "$",
        ];
        let shown: Vec<_> = names.iter().map(|n| kotlin_name(n)).collect();
        assert_eq!(shown, ["count", "x", "this@apply", "lazy", "it", "$"]);
        assert_eq!(
            java_from_kotlin("a?.b!!.c == \"x?.y!!\""),
            "a.b.c == \"x?.y!!\""
        );
        assert_eq!(java_from_kotlin("!!a && b == c"), "!!a && b == c");
        assert_eq!(java_from_kotlin("a is List"), "a instanceof List");
    }
}

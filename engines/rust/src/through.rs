//! Calls of a method through the trait that it implements. Which implementation `x.run()` means isn't known where `x`
//! is a `dyn Trait` or of a type parameter, so ridx counts such a call to the trait alone.

use crate::child::Server;
use crate::nested::{start_of, uri_of};
use crate::{Engine, text};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use syn::visit::{self, Visit};

/// So many usages of a method of a trait are looked at.
const MOST: usize = 1500;
/// So many places are named.
const SHOWN: usize = 8;

/// An item of an `impl Trait for Type`: the name of the trait, and where it stands there.
struct Implemented {
    at: usize,
    found: Option<(String, usize)>,
}

impl<'ast> Visit<'ast> for Implemented {
    fn visit_item_impl(&mut self, i: &'ast syn::ItemImpl) {
        let of = i.trait_.as_ref().and_then(|(path, _)| path.segments.last()).map(|s| &s.ident);
        let here = i.items.iter().filter_map(|x| match x {
            syn::ImplItem::Fn(f) => Some(&f.sig.ident),
            syn::ImplItem::Const(c) => Some(&c.ident),
            syn::ImplItem::Type(t) => Some(&t.ident),
            _ => None,
        });
        if let (Some(of), true) = (of, here.into_iter().any(|n| n.span().byte_range().start == self.at)) {
            self.found = Some((of.to_string(), of.span().byte_range().start));
        }
        visit::visit_item_impl(self, i);
    }
}

/// Where an item of a trait stands.
struct OfTrait<'a> {
    /// The trait's own name stands there.
    of: usize,
    name: &'a str,
    found: Option<usize>,
}

impl<'ast> Visit<'ast> for OfTrait<'_> {
    fn visit_item_trait(&mut self, t: &'ast syn::ItemTrait) {
        if t.ident.span().byte_range().start == self.of {
            let mut names = t.items.iter().filter_map(|x| match x {
                syn::TraitItem::Fn(f) => Some(&f.sig.ident),
                syn::TraitItem::Const(c) => Some(&c.ident),
                syn::TraitItem::Type(t) => Some(&t.ident),
                _ => None,
            });
            self.found = names.find(|n| *n == self.name).map(|n| n.span().byte_range().start);
        }
        visit::visit_item_trait(self, t);
    }
}

impl Engine {
    /// Adds the usages through the trait to those of an item that implements a part of it, and says which they are.
    pub fn add_through_trait(self: &Arc<Self>, ridx: &Server, method: &str, p: &Value, answer: &mut Value) {
        let calls = method == "callHierarchy/incomingCalls";
        if !calls && method != "textDocument/references" {
            return;
        }
        let ask = match calls {
            true => json!({"textDocument": {"uri": p["item"]["uri"]}, "position": p["item"]["selectionRange"]["start"]}),
            false => json!({"textDocument": p["textDocument"], "position": p["position"]}),
        };
        let here = || {
            let file = uri_of(&ask["textDocument"]).as_str().and_then(text::path_of)?;
            let content = self.content(&file).ok()?;
            let at = crate::name_start(&content, &ask["position"]);
            let mut i = Implemented { at, found: None };
            i.visit_file(&syn::parse_file(&content).ok()?);
            i.found.map(|_| (file, at))
        };
        let Some((file, at)) = here().or_else(|| self.leads(ridx, &ask)) else { return };
        if !file.starts_with(self.root()) {
            return;
        }
        let Ok(content) = self.content(&file) else { return };
        let mut i = Implemented { at, found: None };
        let Ok(parsed) = syn::parse_file(&content) else { return };
        i.visit_file(&parsed);
        let Some((of, named)) = i.found else { return };
        let name = text::word_at(&content, at);
        let place = |t: &str, uri: &str, at: usize| json!({"textDocument": {"uri": uri}, "position": text::position(t, at)});
        let Some((home, of_at)) = self.leads(ridx, &place(&content, &text::uri(&file), named)) else { return };
        if !home.starts_with(self.root()) {
            self.left_out(&format!(
                "`{name}` belongs to `{of}` of a library: calls through that trait, which the language and the library make too, are not listed"
            ));
            return;
        }
        let Ok(there) = self.content(&home) else { return };
        let mut t = OfTrait { of: of_at, name, found: None };
        let Ok(parsed) = syn::parse_file(&there) else { return };
        t.visit_file(&parsed);
        let Some(declared) = t.found else { return };
        let mut more = place(&there, &text::uri(&home), declared);
        more["context"] = json!({"includeDeclaration": false});
        let _ = self.prepare(ridx, "textDocument/references", &more);
        let Ok(Value::Array(all)) = self.ask_builds(ridx, "textDocument/references", &more) else { return };
        if all.len() > MOST {
            self.left_out(&format!(
                "`{name}` is also called through `{of}`, which is used in too many places to look at: ask for `{of}::{name}`"
            ));
            return;
        }
        // `const ID: u8 = 1;` in an `impl` is no use of the trait's.
        let declares = |l: &Value| {
            let content = uri_of(l).as_str().and_then(text::path_of).and_then(|f| self.content(&f).ok()).unwrap_or_default();
            let before = &content[..text::offset(&content, start_of(l))];
            before.split_whitespace().next_back().is_some_and(|w| crate::nested::DECLARES.contains(&w))
        };
        let through: Vec<Value> = all
            .into_iter()
            .filter(|l| {
                let ask = json!({"textDocument": {"uri": uri_of(l)}, "position": start_of(l)});
                let own = uri_of(l).as_str().and_then(text::path_of).is_some_and(|f| f == home)
                    && *start_of(l) == text::position(&there, declared);
                !own && !declares(l) && self.leads(ridx, &ask).is_some_and(|(f, at)| f == home && at == declared)
            })
            .collect();
        let known = |l: &Value, a: &Value| a.as_array().into_iter().flatten().any(|k| uri_of(k) == uri_of(l) && start_of(k) == start_of(l));
        let mut found: Vec<Value> = through.into_iter().filter(|l| calls || !known(l, answer)).collect();
        found.sort_by_key(|l| (uri_of(l).to_string(), start_of(l)["line"].as_u64(), start_of(l)["character"].as_u64()));
        if calls {
            let made = self.holders(ridx, self.root(), &json!(found), true);
            let called = |l: &Value| {
                let mut ranges = made.as_array().into_iter().flatten().filter(|c| c["from"]["uri"] == *uri_of(l));
                ranges.any(|c| c["fromRanges"].as_array().is_some_and(|r| r.contains(&l["range"])))
            };
            found.retain(called);
            crate::builds::add_calls(answer, made);
        } else if !found.is_empty() {
            if !answer.is_array() {
                *answer = json!([]);
            }
            answer.as_array_mut().expect("made above").extend(found.iter().cloned());
        }
        if found.is_empty() {
            return;
        }
        let shown = |l: &Value| {
            let f = uri_of(l).as_str().and_then(text::path_of).unwrap_or_default();
            format!("{}:{}", f.strip_prefix(self.root()).unwrap_or(&f).display(), start_of(l)["line"].as_u64().unwrap_or(0) + 1)
        };
        let places: Vec<String> = found.iter().take(SHOWN).map(shown).collect();
        let rest = if found.len() > SHOWN { format!(" and {} more", found.len() - SHOWN) } else { String::new() };
        self.left_out(&format!("through `{of}`, so another implementation may be meant: {}{rest}", places.join(", ")));
    }

    /// Where the declaration of what is at a place begins.
    fn leads(self: &Arc<Self>, ridx: &Server, ask: &Value) -> Option<(PathBuf, usize)> {
        let d = self.ask_builds(ridx, "textDocument/definition", ask).ok()?;
        let d = if d.is_array() { &d[0] } else { &d };
        let file = uri_of(d).as_str().and_then(text::path_of)?;
        let content = self.content(&file).ok()?;
        Some((file, text::offset(&content, start_of(d))))
    }
}

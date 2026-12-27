//! What PHP refuses when it declares a class: members that don't fit what the class extends,
//! implements or uses, and types that don't fit their values.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use mago_names::ResolvedNames;
use mago_span::{HasPosition, HasSpan, Span};
use mago_syntax::cst::*;
use mago_syntax::walker::MutWalker;
use phpantom_lsp::types::{ClassLikeKind, MethodInfo};
use phpantom_lsp::{Backend, ClassInfo, Visibility};
use tower_lsp_server::gen_lsp_types::DiagnosticSeverity as Severity;

pub type Found = Vec<(Span, String, Severity)>;

pub fn check<'arena>(b: &Backend, program: &Program<'arena>, names: &ResolvedNames<'arena>) -> Found {
    let v = b.php_version();
    let mut here = Declared::default();
    here.walk_program(program, &mut ());
    let mut c = Checker { b, names, version: (v.major, v.minor), here: here.at, namespace: String::new(), texts: Mutex::default(), found: Vec::new() };
    c.walk_program(program, &mut ());
    c.found
}

fn text_of(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn joined(namespace: &str, name: &[u8]) -> String {
    let name = text_of(name);
    if namespace.is_empty() { name } else { format!("{namespace}\\{name}") }
}

fn name_of(n: &Namespace<'_>) -> String {
    n.name.as_ref().map(|n| text_of(n.value()).trim_start_matches('\\').to_owned()).unwrap_or_default()
}

/// Where this file declares its classes. Another file can have one of the same name, and the
/// index holds only one of them.
#[derive(Default)]
struct Declared {
    namespace: String,
    at: HashMap<String, Vec<u32>>,
}

impl Declared {
    fn add(&mut self, name: &LocalIdentifier<'_>, keyword: &Keyword<'_>) {
        let full = joined(&self.namespace, name.value).to_lowercase();
        self.at.entry(full).or_default().push(keyword.span().start.offset);
    }
}

impl<'ast, 'arena> MutWalker<'ast, 'arena, ()> for Declared {
    fn walk_in_namespace(&mut self, n: &'ast Namespace<'arena>, _: &mut ()) {
        self.namespace = name_of(n);
    }
    fn walk_in_class(&mut self, c: &'ast Class<'arena>, _: &mut ()) {
        self.add(&c.name, &c.class);
    }
    fn walk_in_interface(&mut self, c: &'ast Interface<'arena>, _: &mut ()) {
        self.add(&c.name, &c.interface);
    }
    fn walk_in_trait(&mut self, c: &'ast Trait<'arena>, _: &mut ()) {
        self.add(&c.name, &c.r#trait);
    }
    fn walk_in_enum(&mut self, c: &'ast Enum<'arena>, _: &mut ()) {
        self.add(&c.name, &c.r#enum);
    }
}

/// One alternative of a type. Class names are lower-case and full.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Mixed,
    Void,
    Never,
    Static,
    Null,
    True,
    False,
    Int,
    Float,
    Text,
    Array,
    Callable,
    Object,
    Class(String),
    All(Vec<Kind>),
}

type Type = Vec<Kind>;

/// A class while its members are checked.
struct Own<'x, 'arena> {
    /// As messages show it.
    name: String,
    full: String,
    kind: ClassLikeKind,
    extends: Vec<&'x Identifier<'arena>>,
    implements: Vec<&'x Identifier<'arena>>,
    members: &'x Sequence<'arena, ClassLikeMember<'arena>>,
}

/// What a class gets its members from.
struct Above {
    /// Nearest first, each before the traits it uses.
    parents: Vec<Arc<ClassInfo>>,
    interfaces: Vec<Arc<ClassInfo>>,
    /// Those the class itself uses, and those they use.
    traits: Vec<Arc<ClassInfo>>,
    /// What `self` means in a trait, by the trait.
    selves: HashMap<String, String>,
    /// Methods of traits that a class gives another name or visibility.
    adapted: HashSet<String>,
    /// Whether nothing was missing.
    whole: bool,
}

struct Checker<'a, 'arena> {
    b: &'a Backend,
    names: &'a ResolvedNames<'arena>,
    version: (u8, u8),
    here: HashMap<String, Vec<u32>>,
    namespace: String,
    /// The files of classes above, by class.
    texts: Mutex<HashMap<String, Arc<str>>>,
    found: Found,
}

impl<'arena> Checker<'_, 'arena> {
    fn report(&mut self, at: &impl HasSpan, message: impl Into<String>) {
        self.found.push((at.span(), message.into(), Severity::Error));
    }

    /// Reports what only PHP versions from `since` on refuse.
    fn report_since(&mut self, since: (u8, u8), at: &impl HasSpan, message: impl Into<String>) {
        let severity = if self.version >= since { Severity::Error } else { Severity::Warning };
        self.found.push((at.span(), message.into(), severity));
    }

    fn full(&self, id: &Identifier<'arena>) -> String {
        self.names.resolve(&id.position()).map_or_else(|| text_of(id.value()), text_of).trim_start_matches('\\').to_owned()
    }

    /// The class of that name, unless it can be another one than this file means.
    fn class(&self, name: &str) -> Option<Arc<ClassInfo>> {
        let c = self.b.class_named(name.trim_start_matches('\\'))?;
        if self.b.is_declared_twice(&c.fqn()) {
            return None;
        }
        match self.here.get(&c.fqn().to_lowercase()).map(Vec::as_slice) {
            None => Some(c),
            Some([at]) if *at == c.keyword_offset => Some(c),
            Some(_) => None,
        }
    }

    fn above(&self, own: &Own<'_, 'arena>) -> Above {
        let mut out = Above { parents: Vec::new(), interfaces: Vec::new(), traits: Vec::new(), selves: HashMap::new(), adapted: HashSet::new(), whole: true };
        let mut todo: VecDeque<String> = own.implements.iter().map(|i| self.full(i)).collect();
        if own.kind == ClassLikeKind::Interface {
            todo.extend(own.extends.iter().map(|i| self.full(i)));
        } else {
            let mut next = own.extends.first().map(|i| self.full(i));
            while let Some(name) = next.take() {
                let Some(p) = self.class(&name) else {
                    out.whole = false;
                    break;
                };
                todo.extend(p.interfaces.iter().map(ToString::to_string));
                // More would be a circle.
                if out.parents.len() < 200 {
                    next = p.parent_class.map(|n| n.to_string());
                }
                let traits = self.traits_of(p.used_traits.iter().map(ToString::to_string).collect(), &p.fqn(), &mut out);
                out.adapted.extend(p.trait_aliases.iter().flat_map(|a| [Some(a.method_name), a.alias]).flatten().map(|n| n.to_lowercase()));
                out.parents.push(p);
                out.parents.extend(traits);
            }
        }
        let mut seen = HashSet::new();
        while let Some(name) = todo.pop_front() {
            if !seen.insert(name.to_lowercase()) {
                continue;
            }
            let Some(i) = self.class(&name) else {
                out.whole = false;
                continue;
            };
            todo.extend(i.interfaces.iter().chain(&i.parent_class).map(ToString::to_string));
            out.interfaces.push(i);
        }
        let used = own.members.iter().filter_map(|m| if let ClassLikeMember::TraitUse(u) = m { Some(u) } else { None });
        let used = used.flat_map(|u| u.trait_names.iter()).map(|t| self.full(t)).collect();
        out.traits = self.traits_of(used, &own.full, &mut out);
        out
    }

    /// The traits of those names and what they use themselves, for a class.
    fn traits_of(&self, mut names: VecDeque<String>, class: &str, out: &mut Above) -> Vec<Arc<ClassInfo>> {
        let (mut found, mut seen) = (Vec::new(), HashSet::new());
        while let Some(name) = names.pop_front() {
            if !seen.insert(name.to_lowercase()) {
                continue;
            }
            let Some(t) = self.class(&name) else {
                out.whole = false;
                continue;
            };
            names.extend(t.used_traits.iter().map(ToString::to_string));
            out.adapted.extend(t.trait_aliases.iter().flat_map(|a| [Some(a.method_name), a.alias]).flatten().map(|n| n.to_lowercase()));
            out.selves.entry(t.fqn().to_lowercase()).or_insert_with(|| class.to_lowercase());
            found.push(t);
        }
        found
    }

    fn class_like(&mut self, own: &Own<'_, 'arena>) {
        let above = self.above(own);
        for member in own.members {
            match member {
                ClassLikeMember::Method(m) => {
                    self.method(own, m, &above);
                    if m.name.value.eq_ignore_ascii_case(b"__construct") {
                        for p in m.parameter_list.parameters.iter().filter(|p| !p.modifiers.is_empty()) {
                            self.property(own, &p.variable, p.hint.as_ref(), &p.modifiers, &above);
                        }
                    }
                }
                ClassLikeMember::Property(p) => {
                    for v in p.variables() {
                        self.property(own, v, p.hint(), p.modifiers(), &above);
                    }
                    let attributes = match p {
                        Property::Plain(p) => &p.attribute_lists,
                        Property::Hooked(p) => &p.attribute_lists,
                    };
                    self.overriding_attribute(own, attributes, p.variables().first(), &above);
                    if let Property::Hooked(h) = p {
                        self.hooks(own, h);
                    }
                }
                ClassLikeMember::Constant(c) => self.constant(own, c, &above),
                _ => {}
            }
        }
        if !matches!(own.kind, ClassLikeKind::Trait) && own.extends.is_empty() {
            self.without_parent(own);
        }
    }

    /// `parent::` in a class that extends nothing. A closure can get another class.
    fn without_parent(&mut self, own: &Own<'_, 'arena>) {
        let mut uses = Parents::default();
        for member in own.members {
            match member {
                ClassLikeMember::Method(m) => uses.walk_method(m, &mut ()),
                ClassLikeMember::Constant(c) => uses.walk_class_like_constant(c, &mut ()),
                ClassLikeMember::Property(p) => uses.walk_property(p, &mut ()),
                _ => {}
            }
        }
        for at in uses.0 {
            self.report_since((8, 0), &at, "Cannot use \"parent\" when current class scope has no parent");
        }
    }

    fn has_attribute(&self, lists: &Sequence<'arena, AttributeList<'arena>>, name: &str) -> Option<Span> {
        lists.iter().flat_map(|l| l.attributes.iter()).find(|a| self.full(&a.name).eq_ignore_ascii_case(name)).map(HasSpan::span)
    }

    /// The attribute asks PHP not to look where the others stand.
    fn is_checked_later(&self, lists: &Sequence<'arena, AttributeList<'arena>>) -> bool {
        self.has_attribute(lists, "DelayedTargetValidation").is_some()
    }

    fn overriding_attribute(&mut self, own: &Own<'_, 'arena>, lists: &Sequence<'arena, AttributeList<'arena>>, v: Option<&&DirectVariable<'arena>>, above: &Above) {
        let (Some(at), Some(v)) = (self.has_attribute(lists, "Override"), v) else { return };
        if self.version < (8, 5) || !above.whole || own.kind == ClassLikeKind::Trait {
            return;
        }
        let name = text_of(v.name);
        let has = |c: &Arc<ClassInfo>| c.properties.iter().any(|p| p.name.trim_start_matches('$') == name.trim_start_matches('$') && p.visibility != Visibility::Private);
        if !above.parents.iter().chain(&above.interfaces).chain(&above.traits).any(has) {
            self.report(&at, format!("{}::{name} has #[\\Override] attribute, but no matching parent property exists", own.name));
        }
    }

    fn method(&mut self, own: &Own<'_, 'arena>, m: &Method<'arena>, above: &Above) {
        let name = text_of(m.name.value);
        let theirs = |c: &Arc<ClassInfo>| c.methods.iter().find(|t| t.name.eq_ignore_ascii_case(&name) && !t.is_virtual && t.visibility != Visibility::Private).cloned().map(|t| (c.clone(), t));
        let parent = above.parents.iter().find_map(theirs);
        let promised: Vec<_> = above.interfaces.iter().filter_map(theirs).collect();
        let used: Vec<_> = above.traits.iter().filter_map(|c| c.methods.iter().find(|t| t.name.eq_ignore_ascii_case(&name) && t.is_abstract).map(|t| (c.clone(), t.clone()))).collect();
        if let Some(at) = self.has_attribute(&m.attribute_lists, "Override")
            && above.whole
            && own.kind != ClassLikeKind::Trait
            && self.version >= (8, 3)
            && !name.eq_ignore_ascii_case("__toString")
        {
            let is_new = parent.is_none() && promised.is_empty() && used.is_empty() && !above.adapted.contains(&name.to_lowercase());
            let compared = !name.eq_ignore_ascii_case("__construct") || parent.iter().chain(&promised).chain(&used).any(|(_, t)| t.is_abstract);
            if is_new || !compared {
                self.report(&at, format!("{}::{name}() has #[\\Override] attribute, but no matching parent method exists", own.name));
            }
        }
        if above.adapted.contains(&name.to_lowercase()) {
            return;
        }
        // The only private method that counts.
        if name.eq_ignore_ascii_case("__construct")
            && let Some((owner, _)) = above.parents.iter().find_map(|c| c.methods.iter().find(|t| t.name.eq_ignore_ascii_case("__construct")).map(|t| (c, t))).filter(|(_, t)| t.is_final && t.visibility == Visibility::Private)
        {
            return self.report(&m.name, format!("Cannot override final method {}::__construct()", owner.fqn()));
        }
        if let Some((owner, theirs)) = &parent {
            let there = format!("{}::{}()", owner.fqn(), theirs.name);
            if theirs.is_final {
                return self.report(&m.name, format!("Cannot override final method {there}"));
            }
            let is_static = m.modifiers.iter().any(|x| matches!(x, Modifier::Static(_)));
            if is_static != theirs.is_static {
                let (from, to) = if is_static { ("non-static", "static") } else { ("static", "non-static") };
                return self.report(&m.name, format!("Cannot make {from} method {there} {to}"));
            }
            let is_abstract = m.modifiers.iter().any(|x| matches!(x, Modifier::Abstract(_)));
            if is_abstract && !theirs.is_abstract && owner.kind == ClassLikeKind::Class {
                return self.report(&m.name, format!("Cannot make non abstract method {there} abstract"));
            }
        }
        // PHP doesn't compare constructors, unless one above them is abstract.
        let parent = if name.eq_ignore_ascii_case("__construct") {
            above.parents.iter().find_map(|c| c.methods.iter().find(|t| t.name.eq_ignore_ascii_case("__construct") && t.is_abstract).map(|t| (c.clone(), t.clone())))
        } else {
            parent
        };
        if self.version < (8, 0) && parent.is_none() && promised.is_empty() {
            return;
        }
        for (owner, theirs) in parent.iter().chain(&promised).chain(&used) {
            let there = format!("{}::{}()", owner.fqn(), theirs.name);
            if rank(visibility(m.modifiers.iter())) > rank(theirs.visibility) && owner.kind != ClassLikeKind::Trait {
                return self.report(&m.name, format!("Access level to {name}() must be {} or weaker, as in {there}", shown(theirs.visibility)));
            }
            // Stubs mix the signatures of several PHP versions, so only the project's own and
            // its libraries' are compared.
            if !self.is_from_a_file(owner) {
                let required = m.parameter_list.parameters.iter().rposition(|p| p.default_value.is_none() && p.ellipsis.is_none()).map_or(0, |i| i + 1);
                if owner.kind == ClassLikeKind::Interface && required > theirs.parameters.len() {
                    return self.report(&m.name, format!("Declaration of {name}() must be compatible with {there}: it requires {required} parameters instead of {}", theirs.parameters.len()));
                }
                continue;
            }
            if let Some(why) = self.incompatible(own, m, owner, theirs, above) {
                return self.report(&m.name, format!("Declaration of {name}() must be compatible with {there}: {why}"));
            }
        }
    }

    fn is_from_a_file(&self, class: &ClassInfo) -> bool {
        self.b.fqn_uri_index().read().get(&class.fqn()).is_some_and(|u| u.starts_with("file:"))
    }

    /// Why PHP refuses the method as an override, when that is certain.
    fn incompatible(&self, own: &Own<'_, 'arena>, mine: &Method<'arena>, owner: &ClassInfo, theirs: &MethodInfo, above: &Above) -> Option<String> {
        let params: Vec<_> = mine.parameter_list.parameters.iter().collect();
        let rest = params.last().filter(|p| p.ellipsis.is_some());
        let required = params.iter().rposition(|p| p.default_value.is_none() && p.ellipsis.is_none()).map_or(0, |i| i + 1);
        // Without those that only the docblock has, for `func_get_args()`.
        let given: Vec<_> = theirs.parameters.iter().filter(|p| p.is_required || p.is_variadic || p.default_value.is_some()).collect();
        let their_required = given.iter().rposition(|p| p.is_required && !p.is_variadic).map_or(0, |i| i + 1);
        if required > their_required {
            return Some(format!("it requires {required} parameters instead of {their_required}"));
        }
        if given.last().is_some_and(|p| p.is_variadic) && rest.is_none() {
            return Some("it no longer takes any number of parameters".into());
        }
        if params.len() < given.len() && rest.is_none() {
            return Some(format!("it takes {} parameters instead of {}", params.len(), given.len()));
        }
        for (i, t) in given.iter().enumerate() {
            let Some(p) = params.get(i).or(rest) else { break };
            let shown = text_of(p.variable.name);
            if p.ampersand.is_some() != t.is_reference {
                return Some(format!("only one of them takes {shown} by reference"));
            }
            let Some(hint) = &p.hint else { continue };
            let mut accepts = self.hint(hint, Some(own));
            if p.default_value.as_ref().is_some_and(|d| is_null(d.value)) {
                accepts.push(Kind::Null);
            }
            let mut passed = match &t.native_type_hint {
                Some(t) => self.printed(&t.to_string(), owner, above)?,
                None => vec![Kind::Mixed],
            };
            if t.default_value.as_ref().is_some_and(|d| d.to_string().eq_ignore_ascii_case("null")) {
                passed.push(Kind::Null);
            }
            if let Some(lost) = passed.iter().find(|k| self.fits(k, &accepts, &own.full) == Some(false)) {
                return Some(format!("{shown} no longer accepts {}", self.told(lost, t.native_type_hint.is_none())));
            }
        }
        if mine.ampersand.is_none() && self.text(owner).get(..theirs.name_offset as usize).is_some_and(|t| t.trim_end().ends_with('&')) {
            return Some("it doesn't return a reference".into());
        }
        let is_text = theirs.name.eq_ignore_ascii_case("__toString");
        let theirs = &theirs.native_return_type;
        let allowed = self.printed(&theirs.as_ref()?.to_string(), owner, above)?;
        let Some(r) = &mine.return_type_hint else {
            // PHP adds the type itself.
            if self.version >= (8, 0) && is_text {
                return None;
            }
            return Some(format!("it needs the return type {}", theirs.as_ref()?));
        };
        let new = self.hint(&r.hint, Some(own)).into_iter().find(|k| self.fits(k, &allowed, &own.full) == Some(false))?;
        Some(format!("it may return {}", self.told(&new, false)))
    }

    fn told(&self, k: &Kind, no_type: bool) -> String {
        match k {
            Kind::Mixed if no_type => "values of any type".into(),
            Kind::Class(n) => self.b.class_named(n).map_or_else(|| n.clone(), |c| c.fqn().to_string()),
            Kind::All(k) => k.iter().map(|k| self.told(k, false)).collect::<Vec<_>>().join("&"),
            Kind::Text => "string".into(),
            other => format!("{other:?}").to_lowercase(),
        }
    }

    /// Whether every value of `k` is one of `allowed`; `None` when a class isn't known.
    fn fits(&self, k: &Kind, allowed: &[Kind], own: &str) -> Option<bool> {
        if allowed.contains(k) || *k == Kind::Never {
            return Some(true);
        }
        if allowed.contains(&Kind::Mixed) {
            return Some(*k != Kind::Void);
        }
        let any = |all: &mut dyn Iterator<Item = Option<bool>>| {
            let mut unknown = false;
            for a in all {
                match a {
                    Some(true) => return Some(true),
                    None => unknown = true,
                    Some(false) => {}
                }
            }
            if unknown { None } else { Some(false) }
        };
        let object = allowed.contains(&Kind::Object);
        match k {
            // `bool` and `iterable` are read as their parts.
            Kind::Mixed => Some(false),
            Kind::Static if object => Some(true),
            Kind::Static if own.is_empty() => None,
            Kind::Static => self.fits(&Kind::Class(own.to_lowercase()), &allowed.iter().filter(|a| **a != Kind::Static).cloned().collect::<Vec<_>>(), own),
            Kind::Class(_) | Kind::All(_) if object => Some(true),
            Kind::Class(n) if n == "closure" && allowed.contains(&Kind::Callable) => None,
            Kind::Class(n) => any(&mut allowed.iter().map(|a| match a {
                Kind::Class(to) => self.descends(n, to),
                Kind::All(parts) => {
                    let mut all = Some(true);
                    for p in parts {
                        match self.fits(k, std::slice::from_ref(p), own) {
                            Some(true) => {}
                            Some(false) => return Some(false),
                            None => all = None,
                        }
                    }
                    all
                }
                _ => Some(false),
            })),
            Kind::All(parts) => any(&mut allowed.iter().map(|a| match a {
                Kind::All(wanted) => {
                    let each = wanted.iter().map(|w| any(&mut parts.iter().map(|p| self.fits(p, std::slice::from_ref(w), own))));
                    let each: Vec<_> = each.collect();
                    if each.contains(&Some(false)) { Some(false) } else { each.into_iter().all(|x| x == Some(true)).then_some(true) }
                }
                a => any(&mut parts.iter().map(|p| self.fits(p, std::slice::from_ref(a), own))),
            })),
            _ => Some(false),
        }
    }

    fn descends(&self, from: &str, to: &str) -> Option<bool> {
        // PHP adds these by itself.
        let implicit = ["stringable", "unitenum", "backedenum"].contains(&to);
        // Asked for by its other name.
        let named = self.class(to).map(|c| c.fqn().to_lowercase());
        let to = named.as_deref().unwrap_or(to);
        let (mut todo, mut seen, mut unknown) = (vec![from.to_owned()], HashSet::new(), implicit || self.class(to).is_none());
        while let Some(n) = todo.pop() {
            if n.eq_ignore_ascii_case(to) {
                return Some(true);
            }
            if !seen.insert(n.to_lowercase()) {
                continue;
            }
            match self.class(&n) {
                Some(c) => {
                    // A `class_alias` has another name than it was asked for.
                    if c.fqn().eq_ignore_ascii_case(to) {
                        return Some(true);
                    }
                    todo.extend(c.parent_class.iter().chain(&c.interfaces).map(ToString::to_string));
                }
                None => unknown = true,
            }
        }
        if unknown { None } else { Some(false) }
    }

    fn hint(&self, hint: &Hint<'arena>, own: Option<&Own<'_, 'arena>>) -> Type {
        let mut out = Vec::new();
        self.add_hint(hint, own, &mut out);
        out
    }

    fn add_hint(&self, hint: &Hint<'arena>, own: Option<&Own<'_, 'arena>>, out: &mut Type) {
        match hint {
            Hint::Identifier(id) => out.push(Kind::Class(self.full(id).to_lowercase())),
            Hint::Parenthesized(p) => self.add_hint(p.hint, own, out),
            Hint::Nullable(n) => {
                out.push(Kind::Null);
                self.add_hint(n.hint, own, out);
            }
            Hint::Union(u) => {
                self.add_hint(u.left, own, out);
                self.add_hint(u.right, own, out);
            }
            Hint::Intersection(i) => {
                let mut all = Vec::new();
                for side in [i.left, i.right] {
                    let mut part = Vec::new();
                    self.add_hint(side, own, &mut part);
                    for k in part {
                        match k {
                            Kind::All(more) => all.extend(more),
                            k => all.push(k),
                        }
                    }
                }
                out.push(Kind::All(all));
            }
            Hint::Null(_) => out.push(Kind::Null),
            Hint::True(_) => out.push(Kind::True),
            Hint::False(_) => out.push(Kind::False),
            Hint::Bool(_) => out.extend([Kind::True, Kind::False]),
            Hint::Array(_) => out.push(Kind::Array),
            Hint::Callable(_) => out.push(Kind::Callable),
            Hint::Static(_) => out.push(Kind::Static),
            Hint::Self_(_) => out.push(Kind::Class(own.map(|o| o.full.to_lowercase()).unwrap_or_default())),
            Hint::Parent(_) => out.push(Kind::Class(own.and_then(|o| o.extends.first()).map(|p| self.full(p)).unwrap_or_default().to_lowercase())),
            Hint::Void(_) => out.push(Kind::Void),
            Hint::Never(_) => out.push(Kind::Never),
            Hint::Float(_) => out.push(Kind::Float),
            Hint::Integer(_) => out.push(Kind::Int),
            Hint::String(_) => out.push(Kind::Text),
            Hint::Object(_) => out.push(Kind::Object),
            Hint::Mixed(_) => out.push(Kind::Mixed),
            Hint::Iterable(_) => out.extend([Kind::Array, Kind::Class("traversable".into())]),
        }
    }

    /// A type that PHPantom has printed. `None` when it isn't one PHP could read.
    fn printed(&self, text: &str, owner: &ClassInfo, above: &Above) -> Option<Type> {
        let mut out = Vec::new();
        for part in split(text, '|') {
            let part = part.trim();
            let part = part.strip_prefix('?').inspect(|_| out.push(Kind::Null)).unwrap_or(part);
            let part = part.strip_prefix('(').and_then(|p| p.strip_suffix(')')).unwrap_or(part);
            let all = split(part, '&');
            if all.len() > 1 {
                let mut kinds = Vec::new();
                for p in all {
                    kinds.extend(self.printed(p, owner, above)?);
                }
                out.push(Kind::All(kinds));
                continue;
            }
            let lower = part.trim_start_matches('\\').to_lowercase();
            match lower.as_str() {
                "bool" => out.extend([Kind::True, Kind::False]),
                "iterable" => out.extend([Kind::Array, Kind::Class("traversable".into())]),
                "mixed" => out.push(Kind::Mixed),
                "void" => out.push(Kind::Void),
                "never" => out.push(Kind::Never),
                "static" => out.push(Kind::Static),
                "null" => out.push(Kind::Null),
                "true" => out.push(Kind::True),
                "false" => out.push(Kind::False),
                "int" => out.push(Kind::Int),
                "float" => out.push(Kind::Float),
                "string" => out.push(Kind::Text),
                "array" => out.push(Kind::Array),
                "callable" => out.push(Kind::Callable),
                "object" => out.push(Kind::Object),
                "self" => {
                    let owner = owner.fqn().to_lowercase();
                    out.push(Kind::Class(above.selves.get(&owner).cloned().unwrap_or(owner)));
                }
                "parent" if owner.kind == ClassLikeKind::Trait => return None,
                "parent" => out.push(Kind::Class(owner.parent_class?.to_lowercase())),
                n if n.is_empty() || !n.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '\\')) => return None,
                _ => out.push(Kind::Class(lower)),
            }
        }
        Some(out)
    }

    fn property(&mut self, own: &Own<'_, 'arena>, v: &DirectVariable<'arena>, hint: Option<&Hint<'arena>>, modifiers: &Sequence<'arena, Modifier<'arena>>, above: &Above) {
        let shown_name = text_of(v.name);
        let name = shown_name.trim_start_matches('$');
        let found = above.parents.iter().find_map(|c| {
            let theirs = c.properties.iter().find(|t| t.name.trim_start_matches('$') == name && t.name_offset != 0 && t.visibility != Visibility::Private)?;
            // Before PHP 8.2 its objects have them and the class doesn't declare them.
            let undeclared = c.fqn().eq_ignore_ascii_case("DatePeriod") && self.version < (8, 2);
            (!undeclared).then(|| (c.clone(), theirs.clone()))
        });
        let Some((owner, theirs)) = found else { return };
        let there = owner.fqn();
        if rank(visibility(modifiers.iter())) > rank(theirs.visibility) {
            return self.report(v, format!("Access level to {shown_name} must be {} or weaker, as in class {there}", shown(theirs.visibility)));
        }
        if !self.is_from_a_file(&owner) {
            return;
        }
        let set = modifiers.iter().find_map(|m| match m {
            Modifier::PrivateSet(_) => Some(Visibility::Private),
            Modifier::ProtectedSet(_) => Some(Visibility::Protected),
            Modifier::PublicSet(_) => Some(Visibility::Public),
            _ => None,
        });
        let their_set = theirs.set_visibility.unwrap_or(if theirs.is_readonly { Visibility::Protected } else { theirs.visibility });
        if set.is_some_and(|mine| rank(mine) > rank(their_set)) && their_set != Visibility::Private && !self.has_hooks(&owner, name) {
            return self.report(v, format!("Set access level of {shown_name} must be {}(set) or weaker, as in class {there}", shown(their_set)));
        }
        if theirs.set_visibility == Some(Visibility::Private) || self.is_final_property(&owner, name) {
            return self.report(v, format!("Cannot override final property {there}::{shown_name}"));
        }
        let is_static = modifiers.iter().any(|m| matches!(m, Modifier::Static(_)));
        if is_static != theirs.is_static {
            let (from, to) = if is_static { ("non static", "static") } else { ("static", "non static") };
            return self.report(v, format!("Cannot redeclare {from} {there}::{shown_name} as {to}"));
        }
        let is_readonly = modifiers.iter().any(|m| matches!(m, Modifier::Readonly(_)));
        // The modifier can also come from the class.
        if theirs.is_readonly && !is_readonly && !self.class(&own.full).is_none_or(|c| c.is_readonly) {
            return self.report(v, format!("Cannot redeclare readonly property {there}::{shown_name} as non-readonly"));
        }
        if !theirs.is_readonly && is_readonly {
            return self.report(v, format!("Cannot redeclare non-readonly property {there}::{shown_name} as readonly"));
        }
        match (hint, &theirs.native_type_hint) {
            (Some(_), None) => self.report(v, format!("Type of {shown_name} must not be defined, as in class {there}")),
            (None, Some(t)) => self.report(v, format!("Type of {shown_name} must be {t}, as in class {there}")),
            (Some(mine), Some(t)) => {
                let Some(wanted) = self.printed(&t.to_string(), &owner, above) else { return };
                let mine = self.hint(mine, Some(own));
                // With hooks the type may change in one direction.
                let one_way = |a: &Type, b: &Type| a.iter().any(|k| self.fits(k, b, &own.full) == Some(false));
                let differs = if theirs.set_visibility.is_some() { false } else { one_way(&mine, &wanted) || one_way(&wanted, &mine) };
                if differs && !self.has_hooks(&owner, name) {
                    self.report(v, format!("Type of {shown_name} must be {t}, as in class {there}"));
                }
            }
            (None, None) => {}
        }
    }

    /// The file the class is in.
    fn text(&self, class: &ClassInfo) -> Arc<str> {
        let name = class.fqn().to_string();
        let known = self.texts.lock().ok().and_then(|t| t.get(&name).cloned());
        if let Some(text) = known {
            return text;
        }
        let uri = self.b.fqn_uri_index().read().get(&name).map(ToString::to_string);
        let text: Arc<str> = uri.and_then(|u| self.b.get_file_content(&u)).unwrap_or_default().into();
        if let Ok(mut texts) = self.texts.lock() {
            texts.insert(name, text.clone());
        }
        text
    }

    /// Whether `final` stands before the property, by the text of its class.
    fn is_final_property(&self, owner: &ClassInfo, name: &str) -> bool {
        let text = self.text(owner);
        let declared = format!("${name}");
        let body = text.get(owner.start_offset as usize..owner.end_offset as usize).unwrap_or_default();
        body.match_indices(&declared).any(|(i, _)| {
            let is_whole = !body[i + declared.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_');
            let before = &body[..i];
            let from = before.rfind([';', '{', '}', '/', '=', ']']).map_or(0, |i| i + 1);
            // A comment can have the word too: `// the final $x`.
            let in_comment = before[..from].ends_with('/') && !before[..from].ends_with("*/");
            let is_modifier = |w: &str| ["final", "public", "protected", "private", "static", "readonly", "var"].contains(&w.to_ascii_lowercase().split('(').next().unwrap_or_default());
            let mut modifiers = before[from..].split_whitespace().take_while(|w| is_modifier(w));
            is_whole && !in_comment && modifiers.any(|w| w.eq_ignore_ascii_case("final"))
        })
    }

    /// Whether the class declares the property with hooks, by its text.
    fn has_hooks(&self, owner: &ClassInfo, name: &str) -> bool {
        let text = self.text(owner);
        let declared = format!("${name}");
        let body = text.get(owner.start_offset as usize..owner.end_offset as usize).unwrap_or_default();
        body.match_indices(&declared).any(|(i, _)| body[i + declared.len()..].trim_start().starts_with('{'))
    }

    fn hooks(&mut self, own: &Own<'_, 'arena>, p: &HookedProperty<'arena>) {
        for h in &p.hook_list.hooks {
            if let Some(at) = self.has_attribute(&h.attribute_lists, "NoDiscard").filter(|_| !self.is_checked_later(&h.attribute_lists)) {
                self.report_since((8, 5), &at, "#[\\NoDiscard] is not supported for property hooks");
            }
            let Some(given) = h.parameter_list.as_ref().and_then(|l| l.parameters.first()) else { continue };
            let Some(hint) = &p.hint else { continue };
            let accepts = given.hint.as_ref().map(|h| self.hint(h, Some(own)));
            let fits = |k: &Kind| accepts.as_ref().map_or(Some(*k == Kind::Mixed), |a| self.fits(k, a, &own.full));
            if self.hint(hint, Some(own)).iter().any(|k| fits(k) == Some(false)) {
                let shown = text_of(p.item.variable().name);
                self.report(&given.variable, format!("Type of parameter {} of hook {}::{shown}::set must be compatible with property type", text_of(given.variable.name), own.name));
            }
        }
    }

    fn constant(&mut self, own: &Own<'_, 'arena>, c: &ClassLikeConstant<'arena>, above: &Above) {
        let is_private = c.modifiers.iter().any(|m| matches!(m, Modifier::Private(_)));
        let is_final = c.modifiers.iter().any(|m| matches!(m, Modifier::Final(_)));
        let marked = self.has_attribute(&c.attribute_lists, "Override").filter(|_| self.version >= (8, 6) && above.whole && matches!(own.kind, ClassLikeKind::Class | ClassLikeKind::Interface));
        for item in &c.items {
            let name = text_of(item.name.value);
            if let Some(at) = marked
                && !above.parents.iter().chain(&above.interfaces).chain(&above.traits).any(|a| a.constants.iter().any(|t| *t.name == *name && t.visibility != Visibility::Private))
            {
                self.report(&at, format!("{}::{name} has #[\\Override] attribute, but no matching parent constant exists", own.name));
            }
            if name.eq_ignore_ascii_case("class") {
                self.report(&item.name, "A class constant must not be called 'class'; it is reserved for class name fetching");
                continue;
            }
            if is_private && is_final {
                self.report(&item.name, format!("Private constant {}::{name} cannot be final as it is not visible to other classes", own.name));
            }
            if let (Some(hint), Some(kind)) = (&c.hint, literal(item.value)) {
                self.value(&format!("class constant {}::{name}", own.name), hint, item.value, &kind, false);
            }
            let theirs = |a: &Arc<ClassInfo>| a.constants.iter().find(|t| *t.name == *name && t.visibility != Visibility::Private).cloned().map(|t| (a.clone(), t));
            let Some((owner, theirs)) = above.parents.iter().chain(&above.interfaces).find_map(theirs) else { continue };
            let there = format!("{}::{name}", owner.fqn());
            if theirs.is_final {
                self.report(&item.name, format!("{}::{name} cannot override final constant {there}", own.name));
                continue;
            }
            if rank(visibility(c.modifiers.iter())) > rank(theirs.visibility) {
                self.report(&item.name, format!("Access level to {}::{name} must be {} or weaker, as in class {}", own.name, shown(theirs.visibility), owner.fqn()));
                continue;
            }
            if !self.is_from_a_file(&owner) {
                continue;
            }
            let Some(wanted) = theirs.type_hint.as_ref().and_then(|t| self.printed(&t.to_string(), &owner, above)) else { continue };
            let ok = c.hint.as_ref().is_some_and(|h| !self.hint(h, Some(own)).iter().any(|k| self.fits(k, &wanted, &own.full) == Some(false)));
            if !ok {
                let t = theirs.type_hint.as_ref().map(ToString::to_string).unwrap_or_default();
                self.report(&item.name, format!("Type of {}::{name} must be compatible with {there} of type {t}", own.name));
            }
        }
    }

    /// A literal that the type can't hold. `null` makes a parameter nullable.
    fn value(&mut self, what: &str, hint: &Hint<'arena>, value: &Expression<'arena>, kind: &Kind, null_ok: bool) {
        let allowed = self.hint(hint, None);
        let ok = allowed.contains(&Kind::Mixed) || allowed.contains(kind) || *kind == Kind::Int && allowed.contains(&Kind::Float) || *kind == Kind::Null && null_ok;
        if !ok {
            let told = self.told(kind, false);
            self.report(value, format!("Cannot use {told} as {what}"));
        }
    }

    /// What can't be an attribute class.
    fn as_attribute(&mut self, lists: &Sequence<'arena, AttributeList<'arena>>, kind: &str, name: &str) {
        if self.is_checked_later(lists) {
            return;
        }
        if let Some(at) = self.has_attribute(lists, "Attribute") {
            self.report_since((8, 5), &at, format!("Cannot apply #[\\Attribute] to {kind} {name}"));
        }
    }

    fn unused_result(&mut self, lists: &Sequence<'arena, AttributeList<'arena>>, returns: Option<&FunctionLikeReturnTypeHint<'arena>>) {
        let Some(at) = self.has_attribute(lists, "NoDiscard") else { return };
        let what = match returns.map(|r| &r.hint) {
            Some(Hint::Void(_)) => "A void function does not return a value",
            Some(Hint::Never(_)) => "A never returning function does not return a value",
            _ => return,
        };
        self.report_since((8, 5), &at, format!("{what}, but #[\\NoDiscard] requires a return value"));
    }
}

/// `parent` outside of closures and other classes.
#[derive(Default)]
struct Parents(Vec<Span>);

impl<'ast, 'arena> MutWalker<'ast, 'arena, ()> for Parents {
    fn walk_closure(&mut self, _: &'ast Closure<'arena>, _: &mut ()) {}
    fn walk_arrow_function(&mut self, _: &'ast ArrowFunction<'arena>, _: &mut ()) {}
    fn walk_anonymous_class(&mut self, _: &'ast AnonymousClass<'arena>, _: &mut ()) {}
    fn walk_in_expression(&mut self, e: &'ast Expression<'arena>, _: &mut ()) {
        if let Expression::Parent(k) = e {
            self.0.push(k.span());
        }
    }
}

fn is_null(e: &Expression<'_>) -> bool {
    matches!(literal(e), Some(Kind::Null))
}

fn literal(e: &Expression<'_>) -> Option<Kind> {
    Some(match e {
        Expression::Literal(l) => match l {
            Literal::String(_) => Kind::Text,
            Literal::Integer(_) => Kind::Int,
            Literal::Float(_) => Kind::Float,
            Literal::True(_) => Kind::True,
            Literal::False(_) => Kind::False,
            Literal::Null(_) => Kind::Null,
        },
        Expression::Array(_) | Expression::LegacyArray(_) => Kind::Array,
        _ => return None,
    })
}

/// Cuts at `at` where it is in no parentheses.
fn split(text: &str, at: char) -> Vec<&str> {
    let (mut out, mut depth, mut from) = (Vec::new(), 0, 0);
    for (i, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            c if c == at && depth == 0 => {
                out.push(&text[from..i]);
                from = i + 1;
            }
            _ => {}
        }
    }
    out.push(&text[from..]);
    out
}

fn visibility<'x, 'arena: 'x>(modifiers: impl Iterator<Item = &'x Modifier<'arena>>) -> Visibility {
    let mut v = Visibility::Public;
    for m in modifiers {
        match m {
            Modifier::Private(_) => v = Visibility::Private,
            Modifier::Protected(_) => v = Visibility::Protected,
            _ => {}
        }
    }
    v
}

fn rank(v: Visibility) -> u8 {
    match v {
        Visibility::Public => 0,
        Visibility::Protected => 1,
        Visibility::Private => 2,
    }
}

fn shown(v: Visibility) -> &'static str {
    match v {
        Visibility::Public => "public",
        Visibility::Protected => "protected",
        Visibility::Private => "private",
    }
}

impl<'ast, 'arena> MutWalker<'ast, 'arena, ()> for Checker<'_, 'arena> {
    fn walk_in_namespace(&mut self, n: &'ast Namespace<'arena>, _: &mut ()) {
        self.namespace = name_of(n);
    }

    fn walk_in_class(&mut self, c: &'ast Class<'arena>, _: &mut ()) {
        let name = text_of(c.name.value);
        let own = Own {
            full: joined(&self.namespace, c.name.value),
            kind: ClassLikeKind::Class,
            extends: c.extends.iter().flat_map(|e| e.types.iter()).collect(),
            implements: c.implements.iter().flat_map(|e| e.types.iter()).collect(),
            members: &c.members,
            name,
        };
        if c.modifiers.iter().any(|m| matches!(m, Modifier::Abstract(_))) {
            self.as_attribute(&c.attribute_lists, "abstract class", &own.name);
        }
        if let Some(at) = self.has_attribute(&c.attribute_lists, "Deprecated").filter(|_| !self.is_checked_later(&c.attribute_lists)) {
            self.report_since((8, 5), &at, format!("Cannot apply #[\\Deprecated] to class {}", own.name));
        }
        if let Some(id) = own.extends.first()
            && let Some(parent) = self.class(&self.full(id))
            && parent.kind == ClassLikeKind::Trait
        {
            self.report(*id, format!("Class {} cannot extend trait {}", own.name, parent.fqn()));
        }
        if let Some(id) = own.extends.first()
            && let Some(parent) = self.class(&self.full(id))
            && parent.kind == ClassLikeKind::Class
        {
            let there = parent.fqn();
            let is_readonly = c.modifiers.iter().any(|m| matches!(m, Modifier::Readonly(_)));
            if parent.is_final {
                self.report(*id, format!("Class {} cannot extend final class {there}", own.name));
            } else if is_readonly != parent.is_readonly {
                let (mine, theirs) = if is_readonly { ("Readonly", "non-readonly") } else { ("Non-readonly", "readonly") };
                self.report(*id, format!("{mine} class {} cannot extend {theirs} class {there}", own.name));
            }
        }
        self.class_like(&own);
    }

    fn walk_in_anonymous_class(&mut self, c: &'ast AnonymousClass<'arena>, _: &mut ()) {
        self.class_like(&Own {
            name: "class@anonymous".into(),
            full: String::new(),
            kind: ClassLikeKind::Class,
            extends: c.extends.iter().flat_map(|e| e.types.iter()).collect(),
            implements: c.implements.iter().flat_map(|e| e.types.iter()).collect(),
            members: &c.members,
        });
    }

    fn walk_in_interface(&mut self, c: &'ast Interface<'arena>, _: &mut ()) {
        let name = text_of(c.name.value);
        self.as_attribute(&c.attribute_lists, "interface", &name);
        self.class_like(&Own {
            full: joined(&self.namespace, c.name.value),
            kind: ClassLikeKind::Interface,
            extends: c.extends.iter().flat_map(|e| e.types.iter()).collect(),
            implements: Vec::new(),
            members: &c.members,
            name,
        });
    }

    fn walk_in_trait(&mut self, c: &'ast Trait<'arena>, _: &mut ()) {
        let name = text_of(c.name.value);
        self.as_attribute(&c.attribute_lists, "trait", &name);
        self.class_like(&Own { full: joined(&self.namespace, c.name.value), kind: ClassLikeKind::Trait, extends: Vec::new(), implements: Vec::new(), members: &c.members, name });
    }

    fn walk_in_enum(&mut self, c: &'ast Enum<'arena>, _: &mut ()) {
        let name = text_of(c.name.value);
        self.as_attribute(&c.attribute_lists, "enum", &name);
        self.class_like(&Own {
            full: joined(&self.namespace, c.name.value),
            kind: ClassLikeKind::Enum,
            extends: Vec::new(),
            implements: c.implements.iter().flat_map(|e| e.types.iter()).collect(),
            members: &c.members,
            name,
        });
    }

    fn walk_in_function(&mut self, f: &'ast Function<'arena>, _: &mut ()) {
        self.unused_result(&f.attribute_lists, f.return_type_hint.as_ref());
    }
    fn walk_in_method(&mut self, f: &'ast Method<'arena>, _: &mut ()) {
        self.unused_result(&f.attribute_lists, f.return_type_hint.as_ref());
    }
    fn walk_in_closure(&mut self, f: &'ast Closure<'arena>, _: &mut ()) {
        self.unused_result(&f.attribute_lists, f.return_type_hint.as_ref());
    }
    fn walk_in_arrow_function(&mut self, f: &'ast ArrowFunction<'arena>, _: &mut ()) {
        self.unused_result(&f.attribute_lists, f.return_type_hint.as_ref());
    }

    fn walk_in_function_like_parameter(&mut self, p: &'ast FunctionLikeParameter<'arena>, _: &mut ()) {
        let (Some(hint), Some(default)) = (&p.hint, &p.default_value) else { return };
        // A promoted parameter is a property too.
        let null_ok = p.modifiers.is_empty();
        if let Some(kind) = literal(default.value) {
            self.value(&format!("default value for parameter {}", text_of(p.variable.name)), hint, default.value, &kind, null_ok);
        }
    }

    fn walk_in_property(&mut self, p: &'ast Property<'arena>, _: &mut ()) {
        let Some(hint) = p.hint() else { return };
        let items: Vec<&PropertyItem<'arena>> = match p {
            Property::Plain(p) => p.items.iter().collect(),
            Property::Hooked(p) => vec![&p.item],
        };
        for item in items {
            if let PropertyItem::Concrete(c) = item
                && let Some(kind) = literal(c.value)
            {
                self.value(&format!("default value for property {}", text_of(c.variable.name)), hint, c.value, &kind, false);
            }
        }
    }
}

//! Code of a Java or Kotlin project that nothing uses, or only tests.
//!
//! What a program starts with is alive, and so is all that something alive uses. Frameworks call code by
//! annotation, by name in a configuration file or in a text; whatever could be such a case counts as used,
//! so that what is listed can be deleted.

use crate::error::{Error, Result};
use crate::graph::{Graph, Kind, Use};
use crate::session;
use crate::tokens;
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// So many lines for one question; the data has all.
const LISTED: usize = 100;

/// Annotations that make nobody call the code.
const HARMLESS: &[&str] = &[
    "Override", "Deprecated", "SuppressWarnings", "Suppress", "SafeVarargs", "FunctionalInterface", "Nullable", "NotNull", "NonNull", "Nonnull", "CheckForNull", "NullMarked", "NullUnmarked",
    "ParametersAreNonnullByDefault", "CheckReturnValue", "CanIgnoreReturnValue", "Immutable", "ThreadSafe", "NotThreadSafe", "GuardedBy", "VisibleForTesting", "TestOnly", "ApiStatus", "Internal",
    "Experimental", "Contract", "Unmodifiable", "JvmStatic", "JvmField", "JvmOverloads", "JvmName", "JvmSynthetic", "JvmInline", "JvmDefault", "JvmSuppressWildcards", "JvmWildcard", "JvmRecord",
    "JvmMultifileClass", "Throws", "Synchronized", "Volatile", "Transient", "Strictfp", "OptIn", "RequiresOptIn", "PublishedApi", "DslMarker", "Retention", "Target", "Documented", "Inherited",
    "Repeatable", "MustBeDocumented", "SinceKotlin", "Beta", "GwtCompatible", "GwtIncompatible", "J2ktIncompatible", "J2ObjCIncompatible", "Generated", "SuppressFBWarnings", "SuppressLint",
    "Data", "Value", "Getter", "Setter", "Builder", "ToString", "EqualsAndHashCode", "NoArgsConstructor", "AllArgsConstructor", "RequiredArgsConstructor", "Slf4j", "With", "UtilityClass", "SneakyThrows",
    "Composable", "Stable", "ExperimentalStdlibApi", "Language", "Pure", "Serial", "Tailrec", "InlineOnly", "Incubating", "NonNullApi", "NonNullFields", "API", "Since",
];

/// Called by Java itself.
const BY_JAVA: &[&str] = &["readObject", "writeObject", "readResolve", "writeReplace", "readObjectNoData", "serialVersionUID", "serialPersistentFields", "finalize", "premain", "agentmain"];

/// Files that name code: configuration, scripts of the build, pages.
const NAMING: &[&str] = &["xml", "properties", "yml", "yaml", "gradle", "kts", "toml", "fxml", "jsp", "ftl", "html", "pro", "conf", "json", "groovy", "imports", "factories"];

fn annotated(g: &Graph, d: usize) -> bool {
    g.decls[d].annotations().any(|a| !HARMLESS.contains(&a))
}

fn public(g: &Graph, d: usize) -> bool {
    let decl = &g.decls[d];
    let kotlin = g.files[decl.file].path.extension().is_some_and(|e| e == "kt");
    let own = if kotlin {
        !decl.says("private") && !decl.says("internal")
    } else {
        let of_interface = decl.parent.is_some_and(|p| ["interface", "@interface"].iter().any(|i| g.decls[p].says(i))) || decl.kind == Kind::Entry;
        decl.says("public") || decl.says("protected") || (of_interface && !decl.says("private"))
    };
    own && decl.parent.is_none_or(|p| public(g, p))
}

/// The folders whose code others can use: something in their build says that it is published.
struct Published {
    all: bool,
    apps: HashSet<String>,
    single: HashSet<String>,
}

impl Published {
    fn of(ws: &Workspace) -> Published {
        let mut p = Published { all: false, apps: HashSet::new(), single: HashSet::new() };
        let builds = session::walk(&ws.root, |f| {
            let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name == "pom.xml" || name == "gradle.properties" || name.ends_with(".gradle") || name.ends_with(".gradle.kts") || (name.ends_with(".kt") && f.components().any(|c| c.as_os_str() == "buildSrc"))
        });
        for f in builds {
            let Ok(text) = session::read(&f) else { continue };
            let dir = f.parent().map(|d| ws.shown(d)).unwrap_or_default();
            let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
            if f.ends_with("pom.xml") {
                if has(&["<packaging>war<", "spring-boot-maven-plugin"]) {
                    p.apps.insert(dir);
                } else if has(&["<licenses>", "<distributionManagement>", "central-publishing", "nexus-staging", "maven-gpg-plugin"]) {
                    p.all |= dir.is_empty();
                    p.single.insert(dir);
                }
                continue;
            }
            if has(&["org.springframework.boot", "com.android.application", "id 'war'", "id(\"war\")", "mainClass"]) && !dir.is_empty() {
                p.apps.insert(dir.clone());
            }
            // A script for all modules, or shared by some, says it for all of them.
            p.all |= has(&["maven-publish", "maven.publish", "mavenPublishing", "POM_ARTIFACT_ID", "POM_LICENCE", "POM_LICENSE", "nexus-publish", "publishing {"]);
        }
        p
    }

    fn has(&self, module: &str) -> bool {
        let module = if module == "." { "" } else { module };
        (self.all && !self.apps.contains(module)) || self.single.contains(module)
    }
}

/// How else a member is called from another language or a configuration: `total` for `getTotal`, and back.
fn other_names(name: &str, kind: Kind) -> Vec<String> {
    let mut all = vec![name.to_owned()];
    let first = |s: &str, up: bool| {
        let mut c = s.chars();
        c.next().map_or(String::new(), |f| if up { f.to_uppercase().chain(c).collect() } else { f.to_lowercase().chain(c).collect() })
    };
    match kind {
        Kind::Function => {
            let property = ["get", "set", "is"].iter().filter_map(|p| name.strip_prefix(p)).find(|r| r.starts_with(|c: char| c.is_uppercase()));
            all.extend(property.map(|p| first(p, false)));
        }
        Kind::Value => all.extend(["get", "set", "is"].iter().map(|p| format!("{p}{}", first(name, true)))),
        _ => {}
    }
    all
}

struct Walk<'a> {
    g: &'a Graph,
    /// The uses inside of each declaration, and its members.
    uses: Vec<Vec<&'a Use>>,
    members: Vec<Vec<usize>>,
    /// Declarations and what they override in the project; the ones that also override something of a library.
    over: Vec<Vec<usize>>,
    under: Vec<Vec<usize>>,
    of_library: HashSet<usize>,
    /// Declarations of the same name in the same package, in several files.
    same: HashMap<usize, Vec<usize>>,
}

impl<'a> Walk<'a> {
    fn new(g: &'a Graph) -> Walk<'a> {
        let n = g.decls.len();
        let mut w = Walk { g, uses: vec![Vec::new(); n], members: vec![Vec::new(); n], over: vec![Vec::new(); n], under: vec![Vec::new(); n], of_library: HashSet::new(), same: HashMap::new() };
        for u in &g.uses {
            if let Some(b) = u.by {
                w.uses[b].push(u);
            }
        }
        for (i, d) in g.decls.iter().enumerate() {
            if let Some(p) = d.parent {
                w.members[p].push(i);
            }
        }
        let mut found = HashSet::new();
        for (d, o) in &g.overrides {
            found.insert(*d);
            match o {
                Some(o) => {
                    w.over[*d].push(*o);
                    w.under[*o].push(*d);
                }
                None => {
                    w.of_library.insert(*d);
                }
            }
        }
        // The class above is not known: it can be anything.
        w.of_library.extend((0..n).filter(|d| !found.contains(d) && (g.decls[*d].says("override") || g.decls[*d].annotations().any(|a| a == "Override"))));
        // Also through others of the project.
        let mut todo: Vec<usize> = w.of_library.iter().copied().collect();
        while let Some(d) = todo.pop() {
            todo.extend(w.under[d].iter().copied().filter(|u| w.of_library.insert(*u)));
        }
        // One class written again for another version of Java or another platform.
        let mut same: HashMap<(&str, String, bool), Vec<usize>> = HashMap::new();
        for (i, d) in g.decls.iter().enumerate() {
            same.entry((&g.files[d.file].package, g.title(i), d.kind == Kind::Type)).or_default().push(i);
        }
        for all in same.into_values().filter(|a| a.iter().any(|d| g.decls[*d].file != g.decls[a[0]].file)) {
            for &d in &all {
                w.same.insert(d, all.clone());
            }
        }
        w
    }

    /// All that `roots` lead to.
    fn alive(&self, roots: impl Iterator<Item = usize>) -> Vec<bool> {
        let mut alive = vec![false; self.g.decls.len()];
        // Its initializer runs, whether or not the field is read.
        let mut runs = alive.clone();
        let mut todo: Vec<(usize, bool)> = roots.map(|r| (r, true)).collect();
        while let Some((d, used)) = todo.pop() {
            if used {
                if std::mem::replace(&mut alive[d], true) {
                    continue;
                }
                let decl = &self.g.decls[d];
                todo.extend(decl.parent.map(|p| (p, true)));
                if decl.kind == Kind::Type || decl.kind == Kind::Entry {
                    for &m in &self.members[d] {
                        let member = &self.g.decls[m];
                        let called = self.of_library.contains(&m) || self.over[m].iter().any(|o| alive[*o]);
                        // An object inside of a class is there with it.
                        let with_it = member.says("companion") || member.says("init");
                        match member.kind {
                            _ if called || with_it => todo.push((m, true)),
                            Kind::Value | Kind::Entry => todo.push((m, false)),
                            Kind::Constructor => todo.push((m, false)),
                            _ => {}
                        }
                    }
                }
                todo.extend(self.same.get(&d).into_iter().flatten().map(|s| (*s, true)));
                // Without what it overrides, it doesn't compile.
                todo.extend(self.over[d].iter().map(|o| (*o, true)));
                // Who overrides it is called too, if there is such an object.
                todo.extend(self.under[d].iter().filter(|u| self.g.decls[**u].parent.is_none_or(|p| alive[p])).map(|u| (*u, true)));
            }
            if !std::mem::replace(&mut runs[d], true) {
                todo.extend(self.uses[d].iter().map(|u| (u.of, true)));
            }
        }
        alive
    }
}

const USAGE: &str = "usage: unused [PATH..] [--public]";

pub fn run(ws: &Workspace, cwd: &Path, args: &[String]) -> Result<Value> {
    let (mut asked, mut all) = (Vec::new(), false);
    for a in args {
        match a.as_str() {
            "--public" => all = true,
            o if o.starts_with('-') => return Err(Error::usage(USAGE)),
            a => asked.push(a),
        }
    }
    answer(ws, &Graph::of(ws)?, cwd, &asked, all)
}

/// With `all`, what others could use of a published module is looked at too.
fn answer(ws: &Workspace, g: &Graph, cwd: &Path, asked: &[&str], all: bool) -> Result<Value> {
    let below = g.below(cwd, asked);
    if !below.contains(&true) {
        return Err(Error::not_found("no Java or Kotlin code here"));
    }
    let published = Published::of(ws);
    let mut offered: HashMap<usize, bool> = HashMap::new();
    let mut is_offered = |file: usize| *offered.entry(file).or_insert_with(|| published.has(&ws.project_of(&g.files[file].path).unwrap_or_default()));
    let words = Words::of(ws, g);
    let w = Walk::new(g);

    let mut api = 0;
    let mut roots: Vec<usize> = Vec::new();
    for (i, d) in g.decls.iter().enumerate() {
        let tests = g.files[d.file].tests;
        let of_annotated = d.parent.is_some_and(|p| annotated(g, p));
        let main = d.name == "main" && d.kind == Kind::Function;
        let by_test_name = tests && ((d.kind == Kind::Type && ["Test", "Spec", "IT"].iter().any(|t| d.name.contains(t))) || (d.kind == Kind::Function && d.name.starts_with("test")));
        let of_annotation = d.parent.is_some_and(|p| g.decls[p].says("@interface") || g.decls[p].says("annotation"));
        // `a + b`, `for (x in y)` and the like call functions without naming them.
        let of_external = d.parent.is_some_and(|p| g.decls[p].says("external"));
        let by_sign = d.says("operator") || (d.name.starts_with("component") && d.kind == Kind::Function);
        if main || of_external || by_test_name || of_annotation || by_sign || of_annotated || annotated(g, i) || BY_JAVA.contains(&d.name.as_str()) || d.says("native") || d.says("external") || d.says("actual") || words.name(d.name.as_str(), d.kind) {
            roots.push(i);
        } else if !tests && public(g, i) && is_offered(d.file) {
            api += 1;
            if !all {
                roots.push(i);
            }
        }
    }
    // What has its name where no engine can tell the meaning counts as used, with all that it uses.
    let mut asked_about = HashMap::new();
    let mut unclear = 0;
    let with_tests = loop {
        let alive = w.alive(roots.iter().copied());
        let mut dead = Vec::new();
        for i in (0..g.decls.len()).filter(|i| !alive[*i]) {
            if words.is_unclear(ws, g, i, &mut asked_about)? {
                dead.push(i);
            }
        }
        if dead.is_empty() {
            break alive;
        }
        unclear += dead.iter().filter(|i| below[g.decls[**i].file]).count();
        roots.extend(dead);
    };
    let without = w.alive(roots.iter().copied().filter(|r| !g.files[g.decls[*r].file].tests));

    // Constants that somebody goes through all of.
    let walked: HashSet<usize> = (0..g.decls.len()).filter(|d| words.through.contains(&g.decls[*d].name)).collect();
    // Those of a field may be read from a file or a command line.
    let read_in: HashSet<usize> = g.uses.iter().filter(|u| u.by.is_some_and(|b| g.decls[b].kind == Kind::Value && !g.files[u.file].line(u.at.0).contains(&format!("{}.", g.decls[u.of].name)))).map(|u| u.of).collect();
    let named_in: HashSet<usize> = g.uses.iter().filter(|u| !g.in_import(u)).map(|u| u.of).collect();
    let candidate = |i: usize| {
        let d = &g.decls[i];
        let quiet = match d.kind {
            Kind::Entry => d.parent.is_some_and(|p| walked.contains(&p) || read_in.contains(&p)),
            // One without parameters is often there to forbid others, and errors have the usual four.
            Kind::Constructor => true,
            Kind::Type => d.says("companion") || d.name.is_empty(),
            // Part of what a record or a data class is.
            Kind::Value => d.parent.is_some_and(|p| g.decls[p].says("record") || g.decls[p].says("data")),
            Kind::Function => false,
        };
        // Classes made up for one test have members that only a library or nobody looks at.
        let made_up = || matches!(d.kind, Kind::Value | Kind::Entry) || d.parent.is_some_and(|p| g.decls[p].parent.is_some());
        let quiet = quiet || (g.files[d.file].tests && made_up());
        // What only its own members use is as unused as they are.
        !quiet && below[d.file] && !d.parent.is_some_and(|p| !with_tests[p])
    };
    let mut nothing: Vec<usize> = (0..g.decls.len()).filter(|i| !with_tests[*i] && candidate(*i)).collect();
    // The top one of those that override each other says it for all.
    nothing.retain(|i| w.over[*i].is_empty());
    let mut tests_only: Vec<usize> = (0..g.decls.len())
        .filter(|i| with_tests[*i] && !without[*i] && candidate(*i) && !g.files[g.decls[*i].file].tests && w.over[*i].is_empty())
        .filter(|i| g.decls[*i].parent.is_none_or(|p| without[p]))
        .collect();
    let place = |i: &usize| (g.files[g.decls[*i].file].shown.clone(), g.decls[*i].at);
    nothing.sort_by_key(place);
    tests_only.sort_by_key(place);

    let mut text: Vec<String> = Vec::new();
    let one = |i: usize| format!("  {}:{} {} {}{}", g.files[g.decls[i].file].shown, g.decls[i].at.0 + 1, kind(g, i), g.title(i), if named_in.contains(&i) { ", used by unused code" } else { "" });
    for (title, some) in [("Nothing uses:", &nothing), ("Only tests use:", &tests_only)] {
        if some.is_empty() {
            continue;
        }
        text.push(title.to_owned());
        text.extend(some.iter().take(LISTED).map(|i| if title.starts_with('N') { one(*i) } else { one(*i).replace(", used by unused code", "") }));
        if some.len() > LISTED {
            text.push(format!("  … and {} more; name a folder to see them", some.len() - LISTED));
        }
    }
    if text.is_empty() {
        text.push("Everything is used.".into());
    }
    if api > 0 && !all {
        text.push(format!("{api} public declarations of published modules count as used; --public lists those that nothing here uses."));
    }
    if unclear > 0 {
        text.push(format!("{unclear} more are left out: their name is used where it is not clear what it means."));
    }
    let data = |some: &[usize]| -> Vec<Value> { some.iter().map(|i| json!({"path": g.files[g.decls[*i].file].shown, "line": g.decls[*i].at.0 + 1, "kind": kind(g, *i), "name": g.title(*i)})).collect() };
    Ok(json!({"ok": true, "text": text.join("\n"), "data": {"unused": data(&nothing), "tests_only": data(&tests_only), "public": api, "unclear": unclear}}))
}

fn kind(g: &Graph, i: usize) -> &'static str {
    let d = &g.decls[i];
    match d.kind {
        Kind::Type => ["interface", "enum", "record", "object", "typealias"].into_iter().find(|k| d.says(k)).unwrap_or("class"),
        Kind::Constructor => "constructor",
        Kind::Function if d.parent.is_some() => "method",
        Kind::Function => "function",
        Kind::Value if d.says("val") || d.says("var") => "property",
        Kind::Value => "field",
        Kind::Entry => "constant",
    }
}

/// The words of a project, outside of what the engines understand.
struct Words {
    /// In configuration, scripts and pages, and whole texts in code.
    named: HashSet<String>,
    /// Types with `values()`, `entries` or `.class` after them.
    through: HashSet<String>,
    /// Where each name is in code: file and place.
    code: HashMap<String, Vec<(usize, usize)>>,
    /// The places that the graph has.
    explained: HashSet<(usize, usize)>,
}

impl Words {
    fn of(ws: &Workspace, g: &Graph) -> Words {
        let mut w = Words { named: HashSet::new(), through: HashSet::new(), code: HashMap::new(), explained: HashSet::new() };
        w.explained = g.uses.iter().map(|u| (u.file, u.at)).chain(g.decls.iter().map(|d| (d.file, d.at))).map(|(f, at)| (f, g.files[f].offset(at))).collect();
        let known: HashSet<&str> = g.decls.iter().map(|d| d.name.as_str()).collect();
        let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
        let naming = session::walk(&ws.root, |p| {
            let shown = ws.shown(p);
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            NAMING.contains(&ext) || shown.contains("META-INF/") || shown.ends_with("module-info.java")
        });
        for p in naming {
            if p.metadata().is_ok_and(|m| m.len() > 2_000_000) {
                continue;
            }
            let Ok(text) = session::read(&p) else { continue };
            w.named.extend(text.split(|c| !is_word(c)).filter(|x| known.contains(x) || x.starts_with(char::is_lowercase)).map(str::to_owned));
        }
        for (n, f) in g.files.iter().enumerate() {
            let ext = f.path.extension().and_then(|e| e.to_str()).unwrap_or("");
            let all = tokens::read(&f.text, ext);
            let word = |i: usize| all.get(i).map_or("", |t| &f.text[t.start..t.end]);
            for (i, t) in all.iter().enumerate() {
                let here = word(i);
                match t.kind {
                    tokens::Kind::Name => {
                        let name = here.trim_matches('`');
                        if known.contains(name) {
                            w.code.entry(name.to_owned()).or_default().push((n, t.start));
                        }
                        if matches!(word(i + 1), "." | "::") && matches!(word(i + 2), "values" | "entries" | "valueOf" | "class") {
                            w.through.insert(name.to_owned());
                        }
                        if matches!(name, "enumValues" | "enumEntries" | "enumValueOf" | "EnumSet" | "EnumMap") {
                            w.through.extend((i + 1..i + 6).map(|k| word(k).to_owned()));
                        }
                    }
                    tokens::Kind::Constant if here.starts_with('"') => {
                        // `"${total}"` is code in Kotlin.
                        if ext == "kt" && here.contains('$') {
                            for (at, _) in here.match_indices('$') {
                                let rest = here[at + 1..].trim_start_matches('{');
                                let end = here[at + 1..].find('}').map_or(rest.len(), |e| e.min(rest.len()));
                                for x in rest[..end].split(|c| !is_word(c)).filter(|x| known.contains(x)) {
                                    w.code.entry(x.to_owned()).or_default().push((n, t.start));
                                }
                            }
                        }
                        let inner = here.trim_matches('"');
                        let last = inner.rsplit(['.', '#', '$', '/']).next().unwrap_or("");
                        if known.contains(last) {
                            w.named.insert(last.to_owned());
                        }
                    }
                    _ => {}
                }
            }
        }
        w
    }

    fn name(&self, name: &str, kind: Kind) -> bool {
        other_names(name, kind).iter().any(|n| self.named.contains(n))
    }

    /// Whether something has its name in a place that no engine explains. `asked` keeps what is known of places.
    fn is_unclear(&self, ws: &Workspace, g: &Graph, d: usize, asked: &mut HashMap<(usize, usize), bool>) -> Result<bool> {
        let d = &g.decls[d];
        for name in other_names(&d.name, d.kind) {
            for &(file, at) in self.code.get(&name).into_iter().flatten().filter(|p| !self.explained.contains(p)) {
                let clear = match asked.get(&(file, at)) {
                    Some(c) => *c,
                    None => {
                        let c = is_clear(ws, g, file, at)?;
                        asked.insert((file, at), c);
                        c
                    }
                };
                if !clear {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// Whether the engine knows what the name at a place is, such as a variable or something of a library.
fn is_clear(ws: &Workspace, g: &Graph, file: usize, at: usize) -> Result<bool> {
    let f = &g.files[file];
    let place = f.at(at);
    let line = f.line(place.0);
    if line.trim_start().starts_with("import ") || line.trim_start().starts_with("package ") {
        return Ok(true);
    }
    let s = ws.session_for(&f.path)?;
    let params = json!({"textDocument": {"uri": crate::text::uri(&f.path)}, "position": {"line": place.0, "character": place.1}});
    // A file for another version of Java may be part of no module.
    let Ok(found) = s.query("textDocument/definition", params) else { return Ok(false) };
    Ok(found.as_array().map_or(!found.is_null(), |a| !a.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::sample;

    /// What is unused and what only tests use.
    fn ask(files: &[(&str, &str)], other: &[(&str, &str)], all: bool) -> [Vec<String>; 2] {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonical(dir.path()).unwrap();
        let g = sample::graph(&root, files);
        for (name, text) in other {
            std::fs::write(root.join(name), text).unwrap();
        }
        let v = answer(&Workspace::new(root.clone(), None), &g, &root, &[], all).unwrap();
        ["unused", "tests_only"].map(|k| v["data"][k].as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap().to_owned()).collect())
    }

    const APP: &str = "package a;
class §App {
  public static void §main() { new §Shop().open(); }
}
";

    #[test]
    fn what_nothing_reaches_is_unused_and_what_only_tests_reach_is_told_apart() {
        let shop = "package a;
class §Shop {
  void §open() { count(); }
  int §count() { return 1; }
  int §first() { return second(); }
  int §second() { return first(); }
  int §tested() { return 2; }
}
class §Old { void §inside() {} }
";
        let test = "package a;
class §ShopTest { @Test void §works() { new Shop().tested(); } }
";
        let files = [("src/main/java/a/App.java", &*APP.replace("new §", "new ")), ("src/main/java/a/Shop.java", shop), ("src/test/java/a/ShopTest.java", test)];
        // A circle keeps nobody alive, and an unused class says it for its members.
        assert_eq!(ask(&files, &[], false), [vec!["Shop.first", "Shop.second", "Old"], vec!["Shop.tested"]]);
    }

    #[test]
    fn what_others_may_call_counts_as_used() {
        let shop = "package a;
class §Shop {
  void §open() {}
  @EventListener void §onStart() {}
  void §setLimit() {}
  @Override public String §toString() { return used(); }
  String §used() { return null; }
  @Deprecated void §old() {}
}
interface §Pay { void §pay(); }
class §Card { @Override public void §pay() {} }
";
        let app = APP.replace("new §", "new ").replace(".open()", ".open(); Card c; Pay p; p.pay()");
        let files = [("src/main/java/a/App.java", &*app), ("src/main/java/a/Shop.java", shop)];
        assert_eq!(ask(&files, &[("shop.yml", "shop:\n  limit: 3\n")], false)[0], ["Shop.old"]);
        assert_eq!(ask(&files, &[], false)[0], ["Shop.setLimit", "Shop.old"]);
    }

    #[test]
    fn a_published_module_offers_its_public_code() {
        let shop = "package a;
public class §Shop {
  public void §open() { inner(); }
  void §inner() {}
  void §left() {}
}
";
        let files = [("src/main/java/a/Shop.java", shop)];
        let build = [("build.gradle", "plugins { id 'maven-publish' }")];
        assert_eq!(ask(&files, &build, false)[0], ["Shop.left"]);
        assert_eq!(ask(&files, &build, true)[0], ["Shop"]);
        assert_eq!(ask(&files, &[], false)[0], ["Shop"]);
    }
}

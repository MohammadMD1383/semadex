//! A test class for a class or function of Java or Kotlin: where the build looks for it, with the framework and in the
//! style that the tests of the module have already.

use crate::error::{Error, Result};
use crate::session;
use crate::stubs::package_of;
use crate::text;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const CLASSES: [u64; 5] = [5, 10, 11, 19, 23];
const FUNCTIONS: [u64; 2] = [6, 12];
/// What the names of tests end with.
const ENDS: [&str; 5] = ["Test", "Tests", "Spec", "TestCase", "IT"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framework {
    Jupiter,
    JUnit4,
    TestNg,
    KotlinTest,
    /// The style of its classes.
    Kotest(&'static str),
}

/// The styles of Kotest, and how each writes a test.
const STYLES: [(&str, &str); 5] = [("FunSpec", "test(\"@\")"), ("ShouldSpec", "should(\"@\")"), ("StringSpec", "\"@\""), ("ExpectSpec", "expect(\"@\")"), ("DescribeSpec", "it(\"@\")")];

impl Framework {
    fn of(text: &str) -> Option<Framework> {
        if let Some((name, _)) = STYLES.iter().find(|(s, _)| text.contains(&format!("io.kotest.core.spec.style.{s}")) || text.contains("io.kotest.core.spec.style.*") && text.contains(&format!(": {s}("))) {
            return Some(Framework::Kotest(name));
        }
        let has = |package: &str| ["Test", "*"].iter().any(|n| text.contains(&format!("import {package}.{n}")));
        [("org.junit.jupiter.api", Framework::Jupiter), ("org.junit", Framework::JUnit4), ("org.testng.annotations", Framework::TestNg), ("kotlin.test", Framework::KotlinTest)].into_iter().find(|(p, _)| has(p)).map(|(_, f)| f)
    }

    /// From what a build file names, where there are no tests yet.
    fn of_build(text: &str, kotlin: bool) -> Option<Framework> {
        let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
        match () {
            () if kotlin && has(&["kotest"]) => Some(Framework::Kotest("FunSpec")),
            () if kotlin && has(&["kotlin(\"test", "kotlin-test", "kotlin.test"]) => Some(Framework::KotlinTest),
            () if has(&["junit-jupiter", "junit.jupiter", "useJUnitPlatform", "spring-boot-starter-test"]) => Some(Framework::Jupiter),
            () if has(&["testng"]) => Some(Framework::TestNg),
            () if has(&["junit:junit", "<artifactId>junit<", "libs.junit"]) => Some(Framework::JUnit4),
            () => None,
        }
    }
}

/// What a test is asked for: a class or file with its functions, or one function.
#[derive(Debug)]
pub struct Wanted {
    /// The class, or the file of a function outside of classes.
    of: String,
    /// The class or function that was named.
    named: String,
    functions: Vec<String>,
    target: Target,
}

/// Where it goes.
#[derive(Debug)]
struct Target {
    /// The folder of the package.
    dir: PathBuf,
    /// All tests of the module.
    root: PathBuf,
    package: String,
    kotlin: bool,
    /// The test class that is there.
    known: Option<PathBuf>,
}

fn line(range: &Value, end: &str) -> u64 {
    range[end]["line"].as_u64().unwrap_or(0)
}

fn kind(symbol: &Value) -> u64 {
    symbol["kind"].as_u64().unwrap_or(0)
}

/// `f()` in some engines.
fn name(symbol: &Value) -> &str {
    symbol["name"].as_str().unwrap_or("").split('(').next().unwrap_or("")
}

fn children(symbol: &Value) -> impl Iterator<Item = &Value> {
    symbol["children"].as_array().into_iter().flatten()
}

/// The named thing, inside of what else.
fn path_to<'a>(content: &str, symbols: &mut dyn Iterator<Item = &'a Value>, at: (u64, u64)) -> Vec<&'a Value> {
    for s in symbols {
        let own = &s["selectionRange"];
        let from = own["start"]["character"].as_u64().unwrap_or(0);
        let to = own["end"]["character"].as_u64().unwrap_or(0);
        // A line alone stands for what begins there.
        let starts = |line: &str| line.chars().take(at.1 as usize).all(char::is_whitespace);
        let is_named = line(own, "start") == at.0 && at.1 <= to && (at.1 >= from || starts(text::line(content, at.0 as usize).unwrap_or("")));
        if is_named {
            return vec![s];
        }
        let mut inner = path_to(content, &mut children(s), at);
        if !inner.is_empty() {
            inner.insert(0, s);
            return inner;
        }
    }
    Vec::new()
}

fn is_private(content: &str, symbol: &Value) -> bool {
    let from = text::offset(content, &symbol["range"]["start"]);
    let to = text::offset(content, &symbol["selectionRange"]["start"]);
    let head = content.get(from..to).unwrap_or("");
    let code = head.rsplit("*/").next().unwrap_or(head);
    code.split(|c: char| !c.is_alphanumeric()).any(|w| w == "private")
}

/// What a test could be made for at a place, if anything.
pub fn wanted(root: &Path, path: &Path, content: &str, symbols: &Value, at: (u64, u64)) -> Option<Wanted> {
    let kotlin = match path.extension()?.to_str()? {
        "java" => false,
        "kt" => true,
        _ => return None,
    };
    let way = path_to(content, &mut symbols.as_array()?.iter(), at);
    let (named, around) = way.split_last()?;
    if way.iter().any(|s| is_private(content, s)) {
        return None;
    }
    let of_object = ["toString", "hashCode", "equals", "main"];
    let is_tested = |s: &Value| FUNCTIONS.contains(&kind(s)) && !is_private(content, s) && !of_object.contains(&name(s));
    let (class, functions, single) = if CLASSES.contains(&kind(named)) {
        // Those of the companion object belong to the class.
        let companion = children(named).filter(|c| kotlin && kind(c) == 19 && name(c) == "Companion").flat_map(children);
        (name(named).to_owned(), children(named).chain(companion).filter(|s| is_tested(s)).map(|s| name(s).to_owned()).collect(), false)
    } else if is_tested(named) {
        let class = around.iter().rev().find(|s| CLASSES.contains(&kind(s)) && name(s) != "Companion").map(|s| name(s).to_owned());
        // Nothing sees a function in a function.
        if around.iter().any(|s| FUNCTIONS.contains(&kind(s))) {
            return None;
        }
        let file = path.file_stem()?.to_str()?.split('.').next()?.to_owned();
        (class.unwrap_or(file), vec![name(named).to_owned()], true)
    } else {
        return None;
    };
    let target = target(root, path, content, &class, kotlin)?;
    if !single && target.known.is_some() {
        return None;
    }
    Some(Wanted { of: class, named: name(named).to_owned(), functions, target })
}

fn target(root: &Path, path: &Path, content: &str, class: &str, kotlin: bool) -> Option<Target> {
    let shown = path.strip_prefix(root).ok()?;
    let parts: Vec<&str> = shown.iter().filter_map(|p| p.to_str()).collect();
    if crate::dependencies::of_tests(&parts.join("/")) {
        return None;
    }
    // `src/main/java/…`, `src/commonMain/kotlin/…`
    let at = parts.windows(2).rposition(|w| w[0] == "src" && (w[1] == "main" || w[1].ends_with("Main")))? + 1;
    let set = if parts[at] == "main" { "test".to_owned() } else { format!("{}Test", parts[at].trim_end_matches("Main")) };
    let module: PathBuf = root.join(parts[..at].iter().collect::<PathBuf>());
    let tests = module.join(&set);
    let inside: PathBuf = parts[at + 1..parts.len() - 1].iter().collect();
    let dir = tests.join(inside);
    let files = session::walk(&tests, |p| p.extension().is_some_and(|e| e == "java" || e == "kt"));
    let package = package_of(content);
    let fits = |p: &PathBuf| {
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let is_of = stem.strip_prefix(class).is_some_and(|end| ENDS.contains(&end)) || stem.strip_prefix("Test") == Some(class);
        is_of && session::read(p).is_ok_and(|t| package_of(&t) == package)
    };
    let known = files.iter().find(|p| fits(p)).cloned();
    Some(Target { dir, root: tests, package, kotlin, known })
}

/// As `fixes` lists it.
pub fn action(w: &Wanted) -> Value {
    let title = match &w.target.known {
        Some(p) => format!("Add a test for `{}` to {}", w.named, p.file_stem().and_then(|s| s.to_str()).unwrap_or("")),
        None => format!("Create a test for `{}`", w.named),
    };
    let mut data = json!({"newTest": true});
    if w.target.known.is_none() {
        data["newName"] = json!(format!("{}{}", w.of, end_of_names(&w.target)));
    }
    json!({"title": title, "kind": "source.addTest", "data": data})
}

fn others(t: &Target) -> Vec<(PathBuf, String)> {
    let mut files = session::walk(&t.root, |p| p.extension().is_some_and(|e| e == "java" || e == "kt"));
    // The nearest know best.
    files.sort_by_key(|p| (p.extension().is_some_and(|e| e == "kt") != t.kotlin, !p.starts_with(&t.dir), p.clone()));
    files.into_iter().take(60).filter_map(|p| Some((p.clone(), session::read(&p).ok()?))).collect()
}

fn end_of_names(t: &Target) -> &'static str {
    let others = others(t);
    let uses = |end: &str| others.iter().filter(|(p, _)| p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| s.ends_with(end))).count();
    // The first counts when several are as common.
    ["Test", "Tests", "Spec"].into_iter().rev().max_by_key(|e| uses(e)).unwrap_or("Test")
}

fn framework(t: &Target) -> Framework {
    let mut counts: Vec<(Framework, usize)> = Vec::new();
    for f in others(t).iter().filter(|(p, _)| p.extension().is_some_and(|e| e == "kt") == t.kotlin).filter_map(|(_, text)| Framework::of(text)) {
        match counts.iter_mut().find(|(k, _)| *k == f) {
            Some((_, n)) => *n += 1,
            None => counts.push((f, 1)),
        }
    }
    if let Some((f, _)) = counts.into_iter().rev().max_by_key(|(_, n)| *n) {
        return f;
    }
    let builds = t.root.ancestors().skip(1).flat_map(|d| ["build.gradle.kts", "build.gradle", "pom.xml"].map(|f| d.join(f)));
    let of_builds = builds.filter_map(|p| session::read(&p).ok()).find_map(|text| Framework::of_build(&text, t.kotlin));
    // Those of the other language are better than none.
    let of_others = || others(t).iter().filter_map(|(_, text)| Framework::of(text)).find(|f| t.kotlin || !matches!(f, Framework::KotlinTest | Framework::Kotest(_)));
    of_builds.or_else(of_others).unwrap_or(Framework::Jupiter)
}

/// Each once: `add`, `add2` for functions of one name.
fn distinct(functions: &[String]) -> Vec<&str> {
    let mut all: Vec<&str> = Vec::new();
    for f in functions {
        if !all.contains(&f.as_str()) {
            all.push(f);
        }
    }
    all
}

fn indent(content: &str) -> &str {
    let first = content.lines().find(|l| l.starts_with([' ', '\t']) && !l.trim_start().starts_with('*') && !l.trim().is_empty());
    first.map_or("    ", |l| if l.starts_with('\t') { "\t" } else { &l[..l.len() - l.trim_start().len()] }).get(..).filter(|i| i.len() <= 8).unwrap_or("    ")
}

/// The change to files that `action` offers.
pub fn change(w: &Wanted, content: &str, new_name: &str) -> Result<Value> {
    if let Some(known) = &w.target.known {
        return add(w, known);
    }
    let t = &w.target;
    let is_name = new_name.starts_with(|c: char| c.is_alphabetic() || c == '_') && new_name.chars().all(|c| c.is_alphanumeric() || c == '_');
    if !is_name {
        return Err(Error::usage(format!("`{new_name}` is no name of a class")));
    }
    let file = t.dir.join(format!("{new_name}.{}", if t.kotlin { "kt" } else { "java" }));
    let new = written(framework(t), t, new_name, &distinct(&w.functions), indent(content));
    let uri = text::uri(&file);
    let start = json!({"line": 0, "character": 0});
    Ok(json!({"documentChanges": [
        {"kind": "create", "uri": uri},
        {"textDocument": {"uri": uri, "version": null}, "edits": [{"range": {"start": start, "end": start}, "newText": new}]},
    ]}))
}

fn method(f: Framework, kotlin: bool, name: &str, i: &str) -> String {
    let body = if kotlin { "fail(\"not written yet\")" } else { "fail(\"not written yet\");" };
    let head = match (kotlin, f) {
        (true, _) => format!("fun {name}()"),
        (false, Framework::Jupiter) => format!("void {name}()"),
        (false, _) => format!("public void {name}()"),
    };
    format!("{i}@Test\n{i}{head} {{\n{i}{i}{body}\n{i}}}\n")
}

fn written(f: Framework, t: &Target, name: &str, functions: &[&str], i: &str) -> String {
    let end = if t.kotlin { "" } else { ";" };
    let mut out = if t.package.is_empty() { String::new() } else { format!("package {}{end}\n\n", t.package) };
    if let Framework::Kotest(style) = f {
        let test = STYLES.iter().find(|(s, _)| *s == style).map_or("test(\"@\")", |(_, t)| t);
        let tests: Vec<String> = functions.iter().map(|n| format!("{i}{} {{\n{i}{i}fail(\"not written yet\")\n{i}}}\n", test.replace('@', n))).collect();
        let import = if tests.is_empty() { "" } else { "import io.kotest.assertions.fail\n" };
        out += &format!("{import}import io.kotest.core.spec.style.{style}\n\nclass {name} : {style}({{\n{}}})\n", tests.join("\n"));
        return out;
    }
    let (test, fail) = match f {
        Framework::JUnit4 => ("org.junit.Test", "org.junit.Assert.fail"),
        Framework::TestNg => ("org.testng.annotations.Test", "org.testng.Assert.fail"),
        Framework::KotlinTest => ("kotlin.test.Test", "kotlin.test.fail"),
        // The one of `Assertions` has a type parameter that nothing decides in Kotlin.
        _ if t.kotlin => ("org.junit.jupiter.api.Test", "org.junit.jupiter.api.fail"),
        _ => ("org.junit.jupiter.api.Test", "org.junit.jupiter.api.Assertions.fail"),
    };
    let methods: Vec<String> = functions.iter().map(|n| method(f, t.kotlin, n, i)).collect();
    if !methods.is_empty() {
        out += &match (t.kotlin, f) {
            (true, Framework::JUnit4) => format!("import {fail}\nimport {test}\n\n"),
            (true, _) => format!("import {test}\nimport {fail}\n\n"),
            (false, _) => format!("import static {fail};\n\nimport {test};\n\n"),
        };
    }
    let public = if t.kotlin || f == Framework::Jupiter { "" } else { "public " };
    out + &format!("{public}class {name} {{\n{}}}\n", methods.join("\n"))
}

/// One more in a class that is there.
fn add(w: &Wanted, known: &Path) -> Result<Value> {
    let content = session::read(known)?;
    let kotlin = known.extension().is_some_and(|e| e == "kt");
    let f = Framework::of(&content).ok_or_else(|| Error::usage(format!("{} uses a framework for tests that is not known here", known.display())))?;
    let i = indent(&content);
    let function = w.functions.first().map_or("", String::as_str);
    let taken = |n: &str| content.contains(&format!(" {n}(")) || content.contains(&format!("\"{n}\""));
    let name = std::iter::once(function.to_owned()).chain((2..).map(|n| format!("{function}{n}"))).find(|n| !taken(n)).unwrap_or_default();
    let test = match f {
        Framework::Kotest(style) => {
            let head = STYLES.iter().find(|(s, _)| *s == style).map_or("test(\"@\")", |(_, t)| t).replace('@', &name);
            format!("{i}{head} {{\n{i}{i}TODO(\"not written yet\")\n{i}}}\n")
        }
        // Whatever the class imports.
        _ if kotlin => method(f, true, &name, i).replace("fail(", "TODO("),
        _ => method(f, false, &name, i).replace("fail(\"not written yet\")", "throw new UnsupportedOperationException(\"not written yet\")"),
    };
    // Its last brace, which for Kotest ends the lambda.
    let end = content.rfind('}').ok_or_else(|| Error::usage(format!("{} has no class", known.display())))?;
    let start = content[..end].rfind('\n').map_or(end, |n| n + 1);
    let gap = if content[..start].trim_end().ends_with('{') { "" } else { "\n" };
    let row = content[..start].matches('\n').count();
    let at = json!({"line": row, "character": content[content[..start].rfind('\n').map_or(0, |n| n + 1)..start].encode_utf16().count()});
    Ok(json!({"changes": {text::uri(known): [{"range": {"start": at, "end": at}, "newText": format!("{gap}{test}")}]}}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn symbol(name: &str, kind: u64, row: u64, col: u64, children: Vec<Value>) -> Value {
        let end = col + name.len() as u64;
        json!({"name": name, "kind": kind, "children": children,
            "range": {"start": {"line": row, "character": 0}, "end": {"line": row + 9, "character": 0}},
            "selectionRange": {"start": {"line": row, "character": col}, "end": {"line": row, "character": end}}})
    }

    struct Project(tempfile::TempDir);

    impl Project {
        fn new(files: &[(&str, &str)]) -> Project {
            let p = Project(tempfile::tempdir().unwrap());
            for (f, t) in files {
                let f = p.0.path().join(f);
                std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                std::fs::write(f, t).unwrap();
            }
            p
        }

        /// The title, and the change.
        fn ask(&self, file: &str, symbols: Value, at: (u64, u64)) -> Option<(String, Value)> {
            let path = self.0.path().join(file);
            let content = std::fs::read_to_string(&path).unwrap();
            let w = wanted(self.0.path(), &path, &content, &symbols, at)?;
            let a = action(&w);
            let change = change(&w, &content, a["data"]["newName"].as_str().unwrap_or("")).unwrap();
            Some((a["title"].as_str().unwrap().to_owned(), change))
        }
    }

    const CART: &str = "package shop;\nclass Cart {\n  int add(int n) { return n; }\n  private void hide() {}\n  int add(String s) { return 1; }\n}\n";

    fn cart() -> Value {
        json!([symbol("Cart", 5, 1, 6, vec![symbol("add", 6, 2, 6, vec![]), symbol("hide", 6, 3, 15, vec![]), symbol("add", 6, 4, 6, vec![])])])
    }

    #[test]
    fn a_class_gets_a_test_where_the_build_looks_for_it() {
        let p = Project::new(&[("app/src/main/java/shop/Cart.java", CART), ("app/build.gradle", "dependencies { testImplementation 'junit:junit:4.13.2' }")]);
        let (title, change) = p.ask("app/src/main/java/shop/Cart.java", cart(), (1, 0)).unwrap();
        assert_eq!(title, "Create a test for `Cart`");
        let c = &change["documentChanges"];
        assert!(c[0]["uri"].as_str().unwrap().ends_with("/app/src/test/java/shop/CartTest.java"));
        assert_eq!(c[1]["edits"][0]["newText"], "package shop;\n\nimport static org.junit.Assert.fail;\n\nimport org.junit.Test;\n\npublic class CartTest {\n  @Test\n  public void add() {\n    fail(\"not written yet\");\n  }\n}\n");
        // Not for what no test can call.
        assert!(p.ask("app/src/main/java/shop/Cart.java", cart(), (3, 16)).is_none());
    }

    #[test]
    fn a_function_goes_into_the_test_that_is_there() {
        let test = "package shop;\n\nimport org.junit.jupiter.api.Test;\n\nclass CartTests {\n    @Test\n    void add() {}\n}\n";
        let p = Project::new(&[("src/main/java/shop/Cart.java", CART), ("src/test/java/shop/CartTests.java", test)]);
        assert!(p.ask("src/main/java/shop/Cart.java", cart(), (1, 6)).is_none());
        let (title, change) = p.ask("src/main/java/shop/Cart.java", cart(), (2, 6)).unwrap();
        assert_eq!(title, "Add a test for `add` to CartTests");
        let edits = change["changes"].as_object().unwrap().values().next().unwrap();
        assert_eq!(edits[0]["range"]["start"], json!({"line": 7, "character": 0}));
        assert_eq!(edits[0]["newText"], "\n    @Test\n    void add2() {\n        throw new UnsupportedOperationException(\"not written yet\");\n    }\n");
    }

    #[test]
    fn new_tests_look_like_the_others() {
        let kotest = "package shop\nimport io.kotest.core.spec.style.StringSpec\nclass OtherSpec : StringSpec({})\n";
        let prices = "package shop\nfun half(n: Int) = n / 2\n";
        let p = Project::new(&[("src/commonMain/kotlin/shop/Prices.kt", prices), ("src/commonTest/kotlin/shop/OtherSpec.kt", kotest)]);
        let (_, change) = p.ask("src/commonMain/kotlin/shop/Prices.kt", json!([symbol("half", 12, 1, 4, vec![])]), (1, 0)).unwrap();
        let c = &change["documentChanges"];
        assert!(c[0]["uri"].as_str().unwrap().ends_with("/src/commonTest/kotlin/shop/PricesSpec.kt"));
        assert_eq!(c[1]["edits"][0]["newText"], "package shop\n\nimport io.kotest.assertions.fail\nimport io.kotest.core.spec.style.StringSpec\n\nclass PricesSpec : StringSpec({\n    \"half\" {\n        fail(\"not written yet\")\n    }\n})\n");
    }
}

use super::*;
use test_fixture::{fixture, Fixture};

fn shape(pattern: &str) -> Shape {
    let (pattern, types) = match pattern.split_once(" where ") {
        Some((pattern, ty)) => {
            let (name, ty) = ty.split_once('=').unwrap();
            (pattern, vec![(name.to_owned(), ty.to_owned())])
        }
        None => (pattern, Vec::new()),
    };
    Shape {
        pattern: pattern.to_owned(),
        types,
        meanings: Vec::new(),
    }
}

/// The code that has the shape.
#[track_caller]
fn found(fx: &Fixture, pattern: &str) -> Vec<String> {
    check(&shape(pattern).pattern, None).unwrap();
    let file = fx.files[0].source;
    let text: &str = file.text(&fx.db);
    let hits = find(&fx.db, file, &shape(pattern)).into_iter();
    hits.map(|hit| text[hit.range].to_owned()).collect()
}

/// The statements of a method after replacing.
#[track_caller]
fn replaced(body: &str, pattern: &str, new: &str) -> String {
    let fx = fixture(&format!("//- /p/A.java\n{}", around(body)));
    let after = whole(&fx, pattern, new).0;
    let (before, end) = AROUND;
    let inner = after
        .strip_prefix(before)
        .and_then(|text| text.strip_suffix(end));
    inner.unwrap_or(&after).to_owned()
}

const AROUND: (&str, &str) = (
    "package p;\nclass A {\n    int f(int a, int b, String s) {\n        ",
    "\n    }\n}\n",
);

fn around(body: &str) -> String {
    format!("{}{body}{}", AROUND.0, AROUND.1)
}

/// The first file after replacing, and what stayed.
#[track_caller]
fn whole(fx: &Fixture, pattern: &str, new: &str) -> (String, ShapeChange) {
    check(pattern, Some(new)).unwrap();
    let file = fx.files[0].source;
    let change = replace(&fx.db, file, &shape(pattern), new).unwrap();
    let mut text = file.text(&fx.db).to_string();
    let mut edits = change.edits.clone();
    edits.sort_by_key(|edit| edit.range.start());
    for edit in edits.iter().rev() {
        text.replace_range(std::ops::Range::<usize>::from(edit.range), &edit.new_text);
    }
    (text, change)
}

#[test]
fn code_is_found_by_its_shape() {
    let fx = fixture(
        r#"
//- /p/A.java
package p;
import java.util.List;
@Deprecated
class A {
    @Deprecated private int size(List<String> list, Object o) throws Exception {
        if (list.size() == 0) { return 0; }
        if ((list . size( /* none */ )) == 0) return 1; else return 2;
    }
    void loops(int[] a, String s) {
        for (int i = 0; i < a.length; i++) { use(a[i]); }
        for (int i = 0; i < a.length; i += 1) { }
        use(1, 2);
        use();
        Runnable r = () -> use(s);
        String t = (String) (Object) s;
        List<String> x = new java.util.ArrayList<>();
        s = s;
        s = t;
    }
    void use(Object... all) {}
}
"#,
    );
    let found = |pattern| found(&fx, pattern);
    assert_eq!(
        found("$a.size() == 0"),
        ["list.size() == 0", "(list . size( /* none */ )) == 0"]
    );
    assert_eq!(
        found("if ($c) { $$$b }"),
        ["if (list.size() == 0) { return 0; }"]
    );
    assert_eq!(found("if ($c) $a else $b").len(), 1);
    assert_eq!(
        found("use($$$all)"),
        ["use(a[i])", "use(1, 2)", "use()", "use(s)"]
    );
    assert_eq!(found("use($a)"), ["use(a[i])", "use(s)"]);
    assert_eq!(found("use($a, $$$rest)").len(), 3);
    assert_eq!(found("use(1, 2);"), ["use(1, 2);"]);
    assert_eq!(
        found("for (int $i = 0; $i < $a.length; $i++) { $$$body }"),
        ["for (int i = 0; i < a.length; i++) { use(a[i]); }"]
    );
    assert_eq!(found("($t) $a"), ["(String) (Object) s", "(Object) s"]);
    assert_eq!(found("$a = $a"), ["s = s"]);
    assert_eq!(found("new ArrayList<>()"), ["new java.util.ArrayList<>()"]);
    assert_eq!(found("List<$t>"), ["List<String>", "List<String>"]);
    assert_eq!(found("@Deprecated").len(), 2);
    assert_eq!(
        found("void $m($$$parameters) { $$$body }").len(),
        2,
        "modifiers may be left out"
    );
    assert_eq!(found("int $m($$$p) throws $e { $$$b }").len(), 1);
    assert_eq!(found("s = s; $a = t;"), ["s = s;\n        s = t;"]);
    assert_eq!(found("class $C { $$$members }").len(), 1);
}

#[test]
fn names_mean_what_they_mean_in_the_project() {
    let fx = fixture(
        r#"
//- /p/A.java
package p;
import static p.B.make;
import java.util.List;
class A {
    List a;
    p.List b;
    void f(String s, Object o, List<String> all) {
        make(1);
        B.make(2);
        p.B.make(3);
        new C().make(4);
        g(s); g(o); g(all);
    }
    void g(Object o) {}
}
//- /p/B.java
package p;
class B { static void make(int a) {} }
//- /p/C.java
package p;
class C { void make(int a) {} }
//- /p/List.java
package p;
class List {}
"#,
    );
    assert_eq!(
        found(&fx, "B.make($a)"),
        ["make(1)", "B.make(2)", "p.B.make(3)"]
    );
    assert_eq!(found(&fx, "java.util.List $a;"), ["List a;"]);
    assert_eq!(found(&fx, "p.List $a;"), ["p.List b;"]);
    assert_eq!(found(&fx, "g($a) where a=String"), ["g(s)"]);
    assert_eq!(found(&fx, "g($a) where a=CharSequence"), ["g(s)"]);
    assert_eq!(found(&fx, "g($a) where a=List<String>"), ["g(all)"]);
    let hits = find(&fx.db, fx.files[0].source, &shape("List $a;"));
    let meanings: Vec<_> = hits.iter().map(|hit| hit.meanings[0].1.as_str()).collect();
    assert_eq!(meanings, ["java.util.List", "p.List"]);
}

#[test]
fn code_is_replaced() {
    let cases = [
        ("return a + b;", "$a + $b", "$b * $a", "return b * a;"),
        (
            "return (a + b) * 2;",
            "$a * 2",
            "$a << 1",
            "return (a + b) << 1;",
        ),
        (
            "return f(a, b, s) * 2;",
            "f($a, $$$r)",
            "$a - 1",
            "return (a - 1) * 2;",
        ),
        ("return a - b;", "$a - $b", "$b", "return b;"),
        ("return 1 - (a - b);", "$a - b", "$a", "return 1 - (a);"),
        (
            "s.equals(\"a\" + a);",
            "$a.equals($b)",
            "$b.equals($a)",
            "(\"a\" + a).equals(s);",
        ),
        ("return -(a);", "-$a", "0 - $a", "return 0 - (a);"),
        (
            "f(f(a, 1, s), 2, s);",
            "f($a, $b, $c)",
            "g($c, $b, $a)",
            "g(s, 2, g(s, 1, a));",
        ),
        (
            "f(a,\n            b, s);",
            "f($$$all)",
            "g($$$all)",
            "g(a,\n            b, s);",
        ),
        ("f();", "f($$$all)", "g(1, $$$all)", "g(1);"),
        ("f();", "f($$$all)", "g($$$all, 1)", "g(1);"),
        (
            "if (a > b) f(a, b, s);",
            "f($$$x);",
            "g(); h();",
            "if (a > b) { g(); h(); }",
        ),
        (
            "a++;\n        b++;\n        return a;",
            "$x++;",
            "",
            "return a;",
        ),
        ("if (a > b) b++;", "$x++;", "", "if (a > b) {}"),
        (
            "if (a > b) {\n            // more\n            b++;\n        }",
            "if ($c) { $$$body }",
            "while ($c) { $$$body }",
            "while (a > b) {\n            // more\n            b++;\n        }",
        ),
        (
            "return a > b ? a : b;",
            "$a > $b ? $a : $b",
            "Math.max($a, $b)",
            "return Math.max(a, b);",
        ),
    ];
    for (body, pattern, new, after) in cases {
        assert_eq!(replaced(body, pattern, new), after, "{pattern} to {new}");
    }
}

#[test]
fn imports_follow_the_code() {
    let fx = fixture(
        r#"
//- /p/A.java
package p;

import java.util.ArrayList;
import java.util.List;

class A {
    List<String> a = new ArrayList<>();
    List<String> b = new ArrayList</* why */>();
}
"#,
    );
    let (after, change) = whole(&fx, "new ArrayList<>()", "new LinkedList<>()");
    assert!(after.contains("import java.util.ArrayList;\n"), "{after}");
    assert_eq!(change.left.len(), 1);
    let fx = fixture(
        r#"
//- /p/A.java
package p;

import java.util.ArrayList;
import java.util.List;

class A {
    List<String> a = new ArrayList<>();
}
"#,
    );
    let (after, change) = whole(&fx, "new ArrayList<>()", "new HashMap<>()");
    assert_eq!(
        after,
        r#"package p;

import java.util.HashMap;
import java.util.List;

class A {
    List<String> a = new HashMap<>();
}
"#
    );
    assert!(change.unknown.is_empty(), "{:?}", change.unknown);
    let (_, change) = whole(&fx, "new ArrayList<>()", "Nothing.at()");
    assert_eq!(change.unknown, ["Nothing"]);
}

#[test]
fn a_pattern_has_to_be_code() {
    let of = |pattern, new| check(pattern, new).unwrap_err();
    assert!(of("$a", None).contains("everything"));
    assert!(of("if (", None).contains("no expression"));
    assert!(of("$a + 1", Some("$b")).contains("has no `$b`"));
    assert!(of("f($$$a)", Some("f($a)")).contains("has no `$a`"));
    assert_eq!(check("$a.f($b, $$$c)", None).unwrap(), ["a", "b"]);
    let fx = fixture("//- /p/A.java\nclass A { int a = 1 + 2; }\n");
    let change = |new| replace(&fx.db, fx.files[0].source, &shape("$a + $b"), new);
    assert!(change("").is_err());
    assert!(change("f();").unwrap_err().contains("an expression"));
}

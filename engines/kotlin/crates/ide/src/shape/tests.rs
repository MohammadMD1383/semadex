use base_db::fixture::Fixture;

use super::*;

/// `where a=String` after the pattern gives a placeholder a type.
#[track_caller]
fn shape(pattern: &str, new: Option<&str>) -> Shape {
    let (pattern, types) = match pattern.split_once(" where ") {
        Some((pattern, ty)) => {
            let (name, ty) = ty.split_once('=').unwrap();
            (pattern, vec![(name.to_owned(), ty.to_owned())])
        }
        None => (pattern, Vec::new()),
    };
    match Shape::read(pattern, new, types, Vec::new()) {
        Ok(shape) => shape,
        Err(error) => panic!("{error}"),
    }
}

/// The code that has the shape.
#[track_caller]
fn found(fixture: &Fixture, pattern: &str) -> Vec<String> {
    let file = fixture.file("/p/A.kt");
    let text = fixture.vfs.contents(file).unwrap();
    let hits = find(&fixture.database, file, &shape(pattern, None)).into_iter();
    hits.map(|hit| text[hit.range.as_range()].to_owned())
        .collect()
}

/// `/p/A.kt` after replacing, and what stayed.
#[track_caller]
fn whole(fixture: &Fixture, pattern: &str, new: &str) -> (String, ShapeChange) {
    let file = fixture.file("/p/A.kt");
    let change = replace(&fixture.database, file, &shape(pattern, Some(new))).unwrap();
    let mut text = fixture.vfs.contents(file).unwrap().to_string();
    let mut edits = change.edits.clone();
    edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
    for edit in edits.iter().rev() {
        text.replace_range(edit.range.as_range(), &edit.new_text);
    }
    (text, change)
}

const AROUND: (&str, &str) = (
    "package p\nfun f(a: Int, b: Int, s: String): Any? {\n    ",
    "\n}\n",
);

/// The statements of a function after replacing.
#[track_caller]
fn replaced(body: &str, pattern: &str, new: &str) -> String {
    let (before, end) = AROUND;
    let fixture = Fixture::with_mini_stdlib(&format!("//- /p/A.kt\n{before}{body}{end}"));
    let after = whole(&fixture, pattern, new).0;
    let inner = after
        .strip_prefix(before)
        .and_then(|text| text.strip_suffix(end));
    inner.unwrap_or(&after).to_owned()
}

#[test]
fn code_is_found_by_its_shape() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /p/A.kt
package p
@Deprecated("")
class A(val size: Int, other: String?) {
    @Deprecated("") private fun size(list: List<String>, o: Any?): Int {
        if (list.size == 0) { return 0 }
        if ((list . size /* none */ ) == 0) return 1 else return 2
    }
    val twice: Int get() = size * 2
    fun loops(s: String) {
        for (i in 0..3) { use(i) }
        for (c: Int in 0..4) use(c)
        use(1, 2)
        use()
        use(3) { it }
        use { it; it }
        use(all = 4)
        val t = (s as Any) as String
        var x = s
        x = x
        x = t
        this.x.y = 3
        println("$x ${x.length} ${use(5)}")
        when (x) {
            "a" -> 1
            else -> 2
        }
        val z = other?.length ?: 0
        s to t
    }
}
fun use(vararg all: Any) {}
//- /p/B.kt
package p
"#,
    );
    let found = |pattern| found(&fixture, pattern);
    assert_eq!(
        found("$a.size == 0"),
        ["list.size == 0", "(list . size /* none */ ) == 0"]
    );
    assert_eq!(
        found("if ($c) { $$$b }"),
        ["if (list.size == 0) { return 0 }"]
    );
    assert_eq!(found("if ($c) $a else $b").len(), 1);
    assert_eq!(
        found("use($$$all)"),
        [
            "use(i)",
            "use(c)",
            "use(1, 2)",
            "use()",
            "use(3) { it }",
            "use { it; it }",
            "use(all = 4)",
            "use(5)"
        ]
    );
    assert_eq!(
        found("use($a)"),
        ["use(i)", "use(c)", "use { it; it }", "use(5)"]
    );
    assert_eq!(found("use($a, $f)"), ["use(1, 2)", "use(3) { it }"]);
    assert_eq!(found("use(all = $a)"), ["use(all = 4)"]);
    assert_eq!(found("use($a) { $$$b }"), ["use(3) { it }"]);
    assert_eq!(found("for ($i in 0..$n) { $$$body }").len(), 1);
    assert_eq!(found("for ($i: $t in $all) $body").len(), 1);
    assert_eq!(found("$a as $t"), ["(s as Any) as String", "s as Any"]);
    assert_eq!(found("$a = $a"), ["x = x"]);
    assert_eq!(found("$a = $b"), ["x = x", "x = t", "this.x.y = 3"]);
    assert_eq!(found("val $a = $b").len(), 2);
    assert_eq!(found("List<$t>"), ["List<String>"]);
    assert_eq!(found("$t?"), ["String?", "Any?"]);
    assert_eq!(found("String"), ["String", "String", "String", "String"]);
    assert_eq!(found("@Deprecated($a)").len(), 2);
    assert_eq!(
        found("fun $m($$$parameters): $t { $$$body }").len(),
        1,
        "modifiers may be left out"
    );
    assert_eq!(found("fun $m($$$p) { $$$b }").len(), 2);
    assert_eq!(found("fun $m($p) { $$$b }").len(), 1);
    assert_eq!(found("x = x\nx = $b"), ["x = x\n        x = t"]);
    assert_eq!(found("class $C($$$p) { $$$members }").len(), 1);
    assert_eq!(found("when ($a) { $$$entries }").len(), 1);
    assert_eq!(found("when ($a) { \"a\" -> $b; else -> $c }").len(), 1);
    assert_eq!(found("println(\"$x ${$a.length} ${$b}\")").len(), 1);
    assert_eq!(found("$a?.length ?: $b"), ["other?.length ?: 0"]);
    assert_eq!(found("$a to $b"), ["s to t"]);
    assert_eq!(found("{ it }"), ["{ it }"]);
}

#[test]
fn names_mean_what_they_mean_in_the_project() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /p/A.kt
package p
import p.B.make
import q.top
class A {
    val a: List<Int>? = null
    val b: q.List? = null
    fun f(s: String, o: String?, all: List<String>) {
        make(1)
        B.make(2)
        p.B.make(3)
        C().make(4)
        D.make(5)
        g(s); g(o); g(all)
        top(1)
        q.top(2)
    }
    fun g(o: Any?) {}
}
class C { fun make(a: Int) {} }
class D { companion object { fun make(a: Int) {} } }
//- /p/B.kt
package p
object B { fun make(a: Int) {} }
//- /q/List.kt
package q
class List
fun top(a: Int) {}
"#,
    );
    assert_eq!(
        found(&fixture, "B.make($a)"),
        ["make(1)", "B.make(2)", "p.B.make(3)"]
    );
    assert_eq!(found(&fixture, "D.make($a)"), ["D.make(5)"]);
    assert_eq!(found(&fixture, "q.List"), ["q.List"]);
    assert_eq!(found(&fixture, "q.top($a)"), ["top(1)", "q.top(2)"]);
    assert_eq!(found(&fixture, "p.top($a)").len(), 0);
    assert_eq!(found(&fixture, "g($a) where a=String"), ["g(s)"]);
    assert_eq!(found(&fixture, "g($a) where a=String?"), ["g(s)", "g(o)"]);
    assert_eq!(found(&fixture, "g($a) where a=List<String>"), ["g(all)"]);
    assert_eq!(found(&fixture, "g($a) where a=Collection"), ["g(all)"]);
    let file = fixture.file("/p/A.kt");
    let hits = find(&fixture.database, file, &shape("top($a)", None));
    assert_eq!(hits[0].meanings, [("top".to_owned(), "q.top".to_owned())]);
}

#[test]
fn code_is_replaced() {
    let cases = [
        ("return a + b", "$a + $b", "$b * $a", "return b * a"),
        (
            "return (a + b) * 2",
            "$a * 2",
            "$a shl 1",
            "return (a + b) shl 1",
        ),
        (
            "return f(a, b, s) * 2",
            "f($a, $$$r)",
            "$a - 1",
            "return (a - 1) * 2",
        ),
        ("return 1 - (a - b)", "$a - b", "$a", "return 1 - (a)"),
        (
            "s.equals(\"a\" + a)",
            "$a.equals($b)",
            "$b.equals($a)",
            "(\"a\" + a).equals(s)",
        ),
        ("s.equals(\"a\")", "$a.equals($b)", "$a == $b", "s == \"a\""),
        (
            "return !s.equals(\"a\")",
            "$a.equals($b)",
            "$a == $b",
            "return !(s == \"a\")",
        ),
        (
            "f(f(a, 1, s), 2, s)",
            "f($a, $b, $c)",
            "g($c, $b, $a)",
            "g(s, 2, g(s, 1, a))",
        ),
        (
            "f(a,\n        b, s)",
            "f($$$all)",
            "g($$$all)",
            "g(a,\n        b, s)",
        ),
        ("f()", "f($$$all)", "g(1, $$$all)", "g(1)"),
        ("f()", "f($$$all)", "g($$$all, 1)", "g(1)"),
        ("f(1) { it }", "f($$$all)", "g($$$all)", "g(1) { it }"),
        ("f { it }", "f($$$all)", "g($$$all)", "g { it }"),
        ("f { it }", "f($$$all)", "g(1, $$$all)", "g(1) { it }"),
        ("f(1) { it }", "f($a, $b)", "g($b, $a)", "g({ it }, 1)"),
        ("f(1) { it }.x", "f($a, $b)", "$a.g($b)", "1.g { it }.x"),
        (
            "if (a > b) f(a, b, s)",
            "f($$$x)",
            "g(); h()",
            "if (a > b) { g(); h() }",
        ),
        ("a++\n    b++\n    return a", "$x++", "", "return a"),
        ("if (a > b) b++", "$x++", "", "if (a > b) {}"),
        (
            "if (a > b) {\n        // more\n        b++\n    }",
            "if ($c) { $$$body }",
            "while ($c) { $$$body }",
            "while (a > b) {\n        // more\n        b++\n    }",
        ),
        (
            "return if (a > b) a else b",
            "if ($a > $b) $a else $b",
            "maxOf($a, $b)",
            "return maxOf(a, b)",
        ),
        ("val x: Int? = a", "Int?", "Long", "val x: Long = a"),
        (
            "when (a) {\n        1 -> 2\n        else -> 3\n    }",
            "when ($a) { $$$e }",
            "when (val x = $a) { $$$e }",
            "when (val x = a) {\n        1 -> 2\n        else -> 3\n    }",
        ),
        ("return s ?: return 1", "s ?: $b", "$b", "return return 1"),
        ("s.x ?: a", "$a ?: $b", "$b ?: $a", "a ?: s.x"),
    ];
    for (body, pattern, new, after) in cases {
        assert_eq!(replaced(body, pattern, new), after, "{pattern} to {new}");
    }
}

#[test]
fn what_would_be_lost_stays() {
    let stays = |body: &str, pattern: &str, new: &str| {
        let (before, end) = AROUND;
        let fixture = Fixture::with_mini_stdlib(&format!("//- /p/A.kt\n{before}{body}{end}"));
        let (_, change) = whole(&fixture, pattern, new);
        assert_eq!(change.edits.len(), 0, "{body}");
        change.left[0].1.clone()
    };
    assert!(stays("f(1 /* why */ + 2)", "$a + $b", "$b").contains("comment"));
    assert!(stays("g { f() }", "f()", "").contains("value"));
    assert!(stays("val x = if (a > b) { f() } else 1", "f()", "").contains("value"));
    assert!(stays("val x = f()", "f()", "a; b").contains("only an expression"));
    assert_eq!(replaced("g { f(); 1 }", "f()", "h()"), "g { h(); 1 }");
}

#[test]
fn imports_follow_the_code() {
    let text = r#"
//- /p/A.kt
package p

import q.old
import q.oldTwin

fun f(s: String) {
    old(s)
    oldTwin(s)
    s.length
}
//- /q/Q.kt
package q
fun old(s: String) {}
fun oldTwin(s: String) {}
fun String.fresh() {}
fun Int.fresh() {}
class Thing(val s: String)
//- /r/R.kt
package r
fun Int.fresh() {}
fun twice(s: String) {}
//- /t/T.kt
package t
fun twice(s: String) {}
"#;
    let fixture = Fixture::with_mini_stdlib(text);
    let (after, change) = whole(&fixture, "old($a)", "$a.fresh()");
    assert!(
        after.starts_with("package p\n\nimport q.oldTwin\nimport q.fresh\n\nfun"),
        "{after}"
    );
    assert!(change.unknown.is_empty(), "{:?}", change.unknown);
    let (after, _) = whole(&fixture, "old($a)", "Thing($a)");
    assert!(after.contains("import q.Thing\n"), "{after}");
    let (after, _) = whole(&fixture, "old($a)", "q.Thing($a)");
    assert!(!after.contains("import q.Thing\n"), "{after}");
    let (_, change) = whole(&fixture, "old($a)", "twice($a)");
    assert_eq!(change.unknown, ["twice"]);
    let (_, change) = whole(&fixture, "old($a)", "nothing($a)");
    assert_eq!(change.unknown, ["nothing"]);
    let (after, change) = whole(&fixture, "old($a)", "f($a)");
    assert!(!after.contains("import q.old\n") && change.unknown.is_empty());
}

#[test]
fn a_pattern_has_to_be_code() {
    let of = |pattern, new, types| Shape::read(pattern, new, types, Vec::new()).err();
    let wrong = |pattern, new| of(pattern, new, Vec::new()).unwrap();
    assert!(wrong("$a", None).contains("everything"));
    assert!(wrong("if (", None).contains("no expression"));
    assert!(wrong("$a + 1", Some("$b")).contains("has no `$b`"));
    assert!(wrong("f($$$a)", Some("f($a)")).contains("has no `$a`"));
    let of_type = vec![("a".to_owned(), "Int".to_owned())];
    let error = of("f($$$a)", None, of_type.clone());
    assert!(error.unwrap().contains("has no `$a`"));
    assert!(of("f($a)", None, of_type).is_none());
    let pattern = Pattern::read("f(\"$a \\$b ${$c}\", '$', '\"', $d)")
        .ok()
        .unwrap();
    let names: Vec<&str> = pattern
        .placeholders()
        .iter()
        .map(|(name, _)| &name[..])
        .collect();
    assert_eq!(names, ["c", "d"]);
}

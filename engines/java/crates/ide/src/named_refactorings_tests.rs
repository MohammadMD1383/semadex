//! semadex: refactorings that are told what to do by a name.

use test_fixture::{fixture, Fixture};

use crate::{named_refactorings, FilePosition, NamedChange, SourceChange};

fn at(fx: &Fixture) -> FilePosition {
    let (_, file_id, offset) = fx.position();
    FilePosition { file_id, offset }
}

/// The changed and the new files, one after the other.
fn shown(fx: &Fixture, change: &SourceChange) -> String {
    let mut files = Vec::new();
    for (file_id, edits) in &change.edits {
        let file = fx.files.iter().find(|f| f.file_id == *file_id).unwrap();
        let mut text = file.source.text(&fx.db).to_string();
        for edit in edits.iter().rev() {
            let range = usize::from(edit.range.start())..usize::from(edit.range.end());
            text.replace_range(range, &edit.new_text);
        }
        files.push(format!("//- {}\n{text}", file.path));
    }
    files.sort();
    for (_, name, text) in &change.file_creates {
        files.push(format!("//- new {name}\n{text}"));
    }
    for (_, to) in &change.file_renames {
        files.push(format!("//- moved to {to}\n"));
    }
    files.concat()
}

fn told(source: &str, id: &str, name: &str) -> Result<String, String> {
    let fx = fixture(source);
    let name = Some(name).filter(|name| !name.is_empty());
    let change = named_refactorings::change(&fx.db, at(&fx), id, name)?;
    Ok(match change {
        NamedChange::Edit(change) => shown(&fx, &change),
        NamedChange::DeleteFile(_) => "the file is deleted".to_owned(),
    })
}

#[track_caller]
fn check(source: &str, id: &str, name: &str, parts: &[&str]) {
    let after = told(source, id, name).expect("it can be done");
    for part in parts {
        assert!(after.contains(part), "no {part:?} in\n{after}");
    }
}

#[track_caller]
fn refused(source: &str, id: &str, name: &str, why: &str) {
    let reason = told(source, id, name).expect_err("it must be refused");
    assert!(reason.contains(why), "{reason}");
}

fn offers(source: &str) -> Vec<(&'static str, Option<String>)> {
    let fx = fixture(source);
    let all = named_refactorings::offered(&fx.db, at(&fx));
    all.into_iter().map(|o| (o.id, o.name)).collect()
}

const SHOP: &str = r#"
//- /shop/Cart.java
package shop;
class Cart {
    /** The sum. */
    protected int tot$0al(int from, int to) { return from + to; }
    int all() { return total(1, 2); }
}
//- /shop/Special.java
package shop;
class Special extends Cart {
    @Override protected int total(int from, int to) { return super.total(from, to); }
}
"#;

#[test]
fn what_is_offered_shows_how_the_name_is_written() {
    let signature = "protected int total(int from, int to)".to_owned();
    assert_eq!(
        offers(SHOP),
        [
            ("signature", Some(signature)),
            ("parameter_object", Some("TotalParameters".to_owned())),
            ("push_down", None),
            ("delete", None),
        ]
    );
    // Only on the name of a declaration.
    assert_eq!(
        offers("class A { int a() { return b$0(); } int b() { return 1; } }"),
        []
    );
    // An element of an annotation takes no parameters.
    assert_eq!(
        offers("@interface A { int va$0lue(); }"),
        [("delete", None)]
    );
}

#[test]
fn a_signature_changes_with_its_overrides_and_calls() {
    check(
        SHOP,
        "signature",
        "to, from, int count = 1",
        &[
            "protected int total(int to, int from, int count) { return from + to; }",
            "return total(2, 1, 1);",
            // An override hands on what it is given.
            "{ return super.total(to, from, count); }",
        ],
    );
    check(
        SHOP,
        "signature",
        "public long sum(int from, int to) throws java.io.IOException",
        &[
            "public long sum(int from, int to) throws java.io.IOException {",
            "return sum(1, 2);",
        ],
    );
    check(
        "class A { void a$0(int b) { } void c() { a(1); } }",
        "signature",
        "java.util.Map<String, Integer> m = new java.util.HashMap<String, Integer>(), String s = \"a, b\", b",
        &[
            "void a(java.util.Map<String, Integer> m, String s, int b) { }",
            "a(new java.util.HashMap<String, Integer>(), \"a, b\", 1);",
        ],
    );
}

#[test]
fn only_real_overrides_change() {
    let source = r#"
interface Printer {
    <B extends Appendable> B for$0mat(int day, B to);
    StringBuffer format(int day, StringBuffer to);
}
class Fast implements Printer {
    public <B extends Appendable> B format(int day, B to) { return to; }
    public StringBuffer format(int day, StringBuffer to) { return to; }
}
"#;
    check(
        source,
        "signature",
        "day, to, int zone = 0",
        &[
            "<B extends Appendable> B format(int day, B to, int zone);",
            "public <B extends Appendable> B format(int day, B to, int zone) { return to; }",
            "    StringBuffer format(int day, StringBuffer to);",
            "public StringBuffer format(int day, StringBuffer to) { return to; }",
        ],
    );
}

#[test]
fn a_signature_that_makes_no_sense_is_refused() {
    let cases = [
        ("from", "`to` is still used at Cart.java:4"),
        ("from, to, count", "it has no parameter `count`"),
        ("from, to, int count", "say what callers pass"),
        ("from = 1, to", "`from` is there already"),
        (
            "protected int total(int from, int to)",
            "give the new signature",
        ),
        ("static int total(int from)", "leave `static` out"),
        ("int total(int from, int to) while", "can't stand after"),
    ];
    for (name, why) in cases {
        refused(SHOP, "signature", name, why);
    }
}

#[test]
fn parameters_become_an_object() {
    let source = r#"
//- /shop/Cart.java
package shop;
class Cart {
    static int to$0tal(int from, int to, String name) { return from + to; }
    int all() { return total(1, 2, "a"); }
}
"#;
    check(
        source,
        "parameter_object",
        "Range(from, to)",
        &[
            "static int total(Range range, String name) { return range.from() + range.to(); }",
            "return total(new Range(1, 2), \"a\");",
            "public record Range(int from, int to) {",
        ],
    );
}

#[test]
fn a_boolean_is_turned_around() {
    check(
        "class A { boolean isO$0pen() { return true; } int b() { return isOpen() ? 1 : 2; } }",
        "invert_boolean",
        "isClosed",
        &[
            "boolean isClosed() { return false; }",
            "return !isClosed() ? 1 : 2;",
        ],
    );
}

#[test]
fn a_dropped_result_is_not_turned_around() {
    let source = r#"
class A {
    boolean op$0en() { return true; }
    void use() { open(); for (; open(); open()) { } Runnable r = () -> open(); }
}
"#;
    check(
        source,
        "invert_boolean",
        "closed",
        &["{ closed(); for (; !closed(); closed()) { } Runnable r = () -> closed(); }"],
    );
}

#[test]
fn what_is_final_gets_its_value_once() {
    check(
        "class A { final boolean op$0en; A(boolean open) { this.open = open; } }",
        "invert_boolean",
        "closed",
        &["final boolean closed;", "this.closed = !open;"],
    );
}

#[test]
fn a_constructor_that_calls_another_one_gets_no_super_call() {
    let source = r#"
class Base { Ba$0se() { } }
class Cart extends Base { Cart() { this(1); } Cart(int a) { } }
"#;
    check(
        source,
        "signature",
        "int count = 7",
        &["Cart() { this(1); }", "Cart(int a) { super(7);"],
    );
}

#[test]
fn constructor_references_take_the_old_parameters() {
    let source = r#"
interface Maker { Object ma$0ke(); }
class A { Maker maker = A::new; }
"#;
    refused(source, "signature", "int count = 1", "Main.java:2");
}

const STATIC: &str = r#"
//- /shop/Rates.java
package shop;
interface Rates {
    /** The rate. */
    int RA$0TE = 7;
    int DOUBLE = RATE * 2;
}
//- /shop/Cart.java
package shop;
class Cart { }
//- /shop/Use.java
package shop;
/** See {@link Rates#RATE}. */
class Use { int a = Rates.RATE; }
"#;

#[test]
fn a_constant_moves_to_a_class() {
    check(
        STATIC,
        "move",
        "Cart",
        &[
            "public static final int RATE = 7;",
            "int DOUBLE = Cart.RATE * 2;",
            "int a = Cart.RATE;",
            "{@link shop.Cart#RATE}",
        ],
    );
    refused(STATIC, "move", "Basket", "no class `Basket`");
    refused(
        "class A { static final int B$0; static { B = 1; } }\nclass C { }",
        "move",
        "C",
        "gets its value in a static block",
    );
}

#[test]
fn a_type_moves_to_a_package_a_class_or_a_file() {
    let source = r#"
//- /shop/Cart.java
package shop;
public class Ca$0rt { }
//- /shop/Use.java
package shop;
/** Fills a {@link Cart}. */
class Use { Cart cart; }
"#;
    for name in ["shop.basket", "shop.basket.Cart"] {
        check(
            source,
            "move",
            name,
            &[
                "package shop.basket;",
                "import shop.basket.Cart;",
                "moved to basket/Cart.java",
            ],
        );
    }
    let part = r#"
//- /shop/Cart.java
package shop;
public class Ca$0rt { public static class Item { } }
//- /shop/Use.java
package shop;
import shop.Cart.Item;
class Use { Cart cart; Item item; }
"#;
    let imports = ["import other.Cart;", "import other.Cart.Item;"];
    check(part, "move", "other", &imports);
    check(
        source,
        "move",
        "Use",
        &["Use.Cart", "{@link shop.Use.Cart}"],
    );
    refused(source, "move", "Nowhere", "no class or package");

    let nested = r#"
//- /shop/Cart.java
package shop;
class Cart {
    static class It$0em { }
}
//- /other/Use.java
package shop.other;
import static shop.Cart.Item;
class Use { Item item; }
"#;
    check(
        nested,
        "move",
        "Item",
        &["new Item.java", "\nimport shop.Item;"],
    );
    let inner = r#"
class Cart {
    class It$0em { Object next() { return new Other(); } }
    class Other { }
}
"#;
    refused(
        inner,
        "move",
        "Item",
        "`Other` needs the enclosing instance",
    );
}

#[test]
fn what_could_not_be_seen_any_more_stays() {
    let cart = |body: &str, other: &str| {
        format!(
            "//- /shop/Cart.java\npackage shop;\npublic class C$0art {{ {body} }}\n\
             //- /shop/Box.java\npackage shop;\nclass Box {{ {other} }}\n"
        )
    };
    let uses = cart("Box box;", "");
    refused(&uses, "move", "shop.other", "it uses `Box`");
    let used = cart("static int size;", "int size = Cart.size;");
    refused(&used, "move", "shop.other", "`Box` uses `size`");
    let nested = r#"
class Cart {
    static class It$0em { private int size; }
    int size(Item item) { return item.size; }
}
"#;
    refused(nested, "move", "Item", "`Main` uses `size`");
}

#[test]
fn an_enum_gets_a_semicolon_for_a_constant() {
    let source = "class A { static final int B$0 = 1; }\nenum Color { RED, BLUE }";
    check(
        source,
        "move",
        "Color",
        &["enum Color { RED, BLUE;", "    static final int B = 1;"],
    );
}

#[test]
fn others_must_have_a_new_abstract_method() {
    let source = r#"
interface Shape { int a(); int b(); }
class Box implements Shape { public int a() { return 1; } public int b() { return 1; } }
class Cart implements Shape {
    public int a() { return 1; }
    public int b() { return 1; }
    public int si$0ze() { return 1; }
}
"#;
    refused(source, "pull_up", "Shape", "`Box` has no method `size`");
    let source = source.replace("int b();", "");
    refused(&source, "pull_up", "Shape", "a lambda can stand for");
}

#[test]
fn an_instance_method_moves_to_a_parameter() {
    let source = r#"
class Cart {
    int si$0ze(Box box) { return box.width; }
    int all(Box box) { return size(box); }
}
class Box { int width; }
"#;
    check(source, "move", "box", &["return box.size();"]);
    refused(source, "move", "width", "no parameter or field");
    let referred = r#"
class Cart {
    boolean fi$0ts(Box box) { return box.width > 1; }
    java.util.function.Predicate<Box> all = this::fits;
}
class Box { int width; }
"#;
    refused(referred, "move", "box", "Main.java:3");
}

#[test]
fn members_go_up_and_down() {
    let source = r#"
class Base { }
class Cart extends Base { int si$0ze() { return 1; } }
"#;
    check(
        source,
        "pull_up",
        "Base",
        &["class Base { \n    int size() { return 1; }"],
    );
    check(
        source,
        "pull_up",
        "abstract Base",
        &["abstract class Base", "abstract int size();"],
    );
    refused(source, "pull_up", "Box", "no supertype");
    check(
        "class Base { int si$0ze() { return 1; } }\nclass Cart extends Base { }",
        "push_down",
        "",
        &["class Cart extends Base { \n    int size() { return 1; }"],
    );
}

#[test]
fn a_method_that_others_could_not_override_stays() {
    let source = r#"
class Base { }
class Cart extends Base { Cart co$0py() { return null; } }
class Box extends Base { Box copy() { return null; } }
"#;
    refused(
        source,
        "pull_up",
        "Base",
        "`copy` in `Box` could not override it",
    );
}

#[test]
fn a_superclass_takes_the_members_that_are_named() {
    let source = r#"
//- /Cart.java
class Ca$0rt {
    int id = 1;
    /** The sum. */
    public int total() { return 2; }
    int rest() { return 3; }
}
"#;
    check(
        source,
        "extract_superclass",
        "Base(id, abstract total)",
        &[
            "class Cart extends Base {",
            "public abstract class Base {\n    int id = 1;",
            "    /** The sum. */\n    public abstract int total();",
            "int rest() { return 3; }",
        ],
    );
    refused(source, "extract_superclass", "Base(sum)", "no member `sum`");
}

#[test]
fn what_nothing_uses_is_deleted() {
    let source = "class A {\n    int a;\n\n    /** Never. */\n    void b$0(int c) { b(c); }\n}\n";
    let after = told(source, "delete", "").unwrap();
    assert_eq!(after, "//- /Main.java\nclass A {\n    int a;\n}\n");
    check("class A { int a, b$0, c; }", "delete", "", &["int a, c;"]);
    assert_eq!(
        told("class A$0 { }", "delete", "").unwrap(),
        "the file is deleted"
    );
}

#[test]
fn what_may_be_used_stays() {
    let cases = [
        (
            "class A { void b$0() { } void c() { b(); } }",
            "it is used at Main.java:1",
        ),
        (
            "class A { public String toS$0tring() { return \"\"; } }",
            "it overrides another",
        ),
        (
            "class A { public static void ma$0in(String[] a) { } }",
            "the program starts there",
        ),
        (
            "@interface Test { } class A { @Test void b$0() { } }",
            "`@Test` may mean",
        ),
        (
            "@interface Entity { } @Entity class A { int b$0; }",
            "`@Entity` may mean",
        ),
        (
            "class A { int b$0 = c(); static int c() { return 1; } }",
            "its value may do more",
        ),
        (
            "class A { A$0(int b) { } }",
            "a constructor without parameters",
        ),
        (
            "class A$0 { } class B { String c = \"A\"; }",
            "a string names it",
        ),
    ];
    for (source, why) in cases {
        refused(source, "delete", "", why);
    }
}

#[test]
fn uses_find_a_static_member_in_a_class_that_another_engine_makes() {
    let class = "\
//- /src/a/BoxKt.java
package a;
public class BoxKt {
    private BoxKt() {}
    public static int $0top(int n) { return n; }
    REST
}
//- /src/a/Near.java
package a;
class Near { int x = BoxKt.top(1); }
//- /src/b/Far.java
package b;

import a.BoxKt;
import java.util.function.IntUnaryOperator;

class Far {
    IntUnaryOperator all = BoxKt::top;
    int x = a.BoxKt.top(BoxKt.top(1));
}
//- /src/b/Static.java
package b;

import static a.BoxKt.top;

class Static { int x = top(1); }
//- /src/b/Star.java
package b;

import static a.BoxKt.*;

class Star { int x = top(1); }
";
    let alone = class.replace("    REST\n", "");
    let parts = [
        "class Near { int x = OtherKt.top(1); }",
        "package b;\n\nimport c.OtherKt;\nimport java.util.function",
        "all = OtherKt::top;\n    int x = OtherKt.top(OtherKt.top(1));",
        "import static c.OtherKt.top;\n\nclass Static { int x = top(1); }",
        "class Star { int x = OtherKt.top(1); }",
    ];
    check(&alone, "facade", "c.OtherKt", &parts[1..]);
    check(&alone, "facade", "a.OtherKt", &parts[..1]);
    let after = told(&alone, "facade", "c.OtherKt").unwrap();
    assert!(!after.contains("import static a.BoxKt.*"), "{after}");
    let several = class.replace("REST", "public static long top(long n) { return n; }");
    let parts = [
        "import static a.BoxKt.top;\nimport static c.OtherKt.top;",
        "import static a.BoxKt.*;",
    ];
    check(&several, "facade", "c.OtherKt", &parts);
}

const TILL: &str = r#"
//- /shop/Empty.java
package shop;
public class Empty extends Exception {}
//- /shop/Till.java
package shop;
public class Till {
    public Till() {}
    public int cou$0nt() { return 1; }
    int twice() throws java.io.IOException { return count() * 2; }
    int safe() { try { return count(); } catch (Exception e) { return 0; } }
    int ready() throws Exception { return count(); }
    int all() { return twice2() + safe(); }
    int twice2() { return count(); }
}
//- /other/Uses.java
package other;
import shop.Till;
interface Counts { int all(Till t); }
class Uses implements Counts {
    public int all(Till t) {
        try { return 1; } catch (RuntimeException e) { return t.count(); }
    }
    int more(Counts c, Till t) { return c.all(t); }
}
"#;

#[test]
fn a_new_checked_exception_goes_to_the_callers() {
    let after = told(TILL, "signature", "public int count() throws Empty").unwrap();
    for part in [
        "public int count() throws Empty {",
        "int twice() throws java.io.IOException, Empty {",
        "int safe() {",
        "int ready() throws Exception {",
        "int all() throws Empty { return twice2()",
        "int twice2() throws Empty {",
        "import shop.Empty;",
        "interface Counts { int all(Till t) throws Empty; }",
        "public int all(Till t) throws Empty {",
        "int more(Counts c, Till t) throws Empty {",
    ] {
        assert!(after.contains(part), "no {part:?} in\n{after}");
    }
    check(
        TILL,
        "signature",
        "public int count() throws IllegalStateException",
        &["int twice2() {"],
    );
}

#[test]
fn a_checked_exception_needs_a_place_to_go() {
    for user in [
        "int n = new Till().count();",
        "Runnable r = () -> new Till().count();",
        "Runnable r = new Till()::count;",
        "static { new Till().count(); }",
    ] {
        let code = format!("{TILL}//- /shop/More.java\npackage shop;\nclass More {{\n{user}\n}}\n");
        refused(
            &code,
            "signature",
            "public int count() throws Empty",
            "More.java:3",
        );
    }
    let code = TILL
        .replace("cou$0nt", "count")
        .replace("public Till()", "public Ti$0ll()")
        + "//- /shop/Sub.java\npackage shop;\nclass Sub extends Till { }\n";
    refused(
        &code,
        "signature",
        "public Till() throws Empty",
        "Sub.java:2",
    );
}

#[test]
fn an_exception_that_is_gone_can_leave_no_catch_behind() {
    let code = |caller: &str| {
        format!(
            "\n//- /Bad.java\nclass Bad extends Exception {{}}\n//- /A.java\nclass A {{\n    \
             void a$0() throws Bad {{}}\n    void b() throws Bad {{}}\n    {caller}\n}}\n"
        )
    };
    let alone = code("void c() { try { a(); } catch (Bad e) {} }");
    refused(&alone, "signature", "void a()", "A.java:4");
    let both = code("void c() { try { a(); b(); } catch (Bad e) {} }");
    check(&both, "signature", "void a()", &["void a() {}"]);
    let general = code("void c() { try { a(); } catch (Exception e) {} }");
    check(&general, "signature", "void a()", &["void a() {}"]);
}

#[test]
fn a_method_that_calls_itself_moves() {
    let tree = |more: &str| {
        format!(
            r#"
//- /Main.java
class Tree {{
    Tree left;
    Tree right;
    boolean leaf;
}}
class Printer {{
    int depth;
    int si$0ze(int n, Tree tree) {{
        {more}
        if (tree.leaf) return n;
        return this.size(size(n + 1, tree.left), tree.right) + (tree.leaf ? 1 : size(0, tree));
    }}
    int all(Tree t) {{ return size(1, t); }}
}}
"#
        )
    };
    check(
        &tree("n++;"),
        "move",
        "tree",
        &[
            "int size(int n) {\n        n++;\n        if (leaf) return n;",
            "return right.size(left.size(n + 1)) + (leaf ? 1 : this.size(0));",
            "int all(Tree t) { return t.size(1); }",
        ],
    );
    check(
        &tree("depth++;"),
        "move",
        "tree",
        &[
            "int size(int n, Printer printer) {\n        printer.depth++;",
            "return right.size(left.size(n + 1, printer), printer) + (leaf ? 1 : this.size(0, printer));",
            "return t.size(1, this);",
        ],
    );
    let field = "\n//- /Main.java\nclass Pen { int ink; }\nclass Printer {\n    Pen pen;\n    \
                 int use$0(int n) { pen.ink--; return n == 0 ? 0 : use(n - 1); }\n}\n";
    check(
        field,
        "move",
        "pen",
        &["int use(int n) { ink--; return n == 0 ? 0 : this.use(n - 1); }"],
    );
}

#[test]
fn moves_with_generic_classes() {
    let code = |body: &str| {
        format!(
            "\n//- /Main.java\nclass Box<T> {{\n    static int size() {{ return 1; }}\n    T value;\n    \
             {body}\n}}\nclass Other<K, Main> {{ }}\nclass Main {{ int a() {{ return Box.size(); }} }}\n"
        )
    };
    let text = code("").replace("int size()", "int si$0ze()");
    check(
        &text,
        "move",
        "Other",
        &[
            "return Other.size();",
            "class Other<K, Main> { \n    static int size()",
        ],
    );
    let hides = code("static Main m$0ain(Main main) { return main; }");
    refused(&hides, "move", "Other", "Main");
    let free = code("int ne$0xt(Main main) { return main.a(); }");
    check(&free, "move", "main", &["int next() { return a(); }"]);
    let uses = code("Object g$0et(Main main) { return value; }");
    refused(&uses, "move", "main", "泛型");
    let named = code("void s$0et(T value, Main main) { }");
    refused(&named, "move", "main", "`T`");
}

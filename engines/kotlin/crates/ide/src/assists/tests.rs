//! Each test selects some code of `/app/a/Main.kt` and compares all files after the change.

use base_db::fixture::Fixture;
use syntax::TextRange;

use crate::{Analysis, JavaChange, JavaParameter};

/// The files after the assist `id` on the first place that has the text `selected`; or why not.
fn after(files: &str, selected: &str, id: &str, name: Option<&str>) -> String {
    let fixture = Fixture::with_mini_stdlib(files);
    let analysis = Analysis {
        db: fixture.database.clone(),
    };
    let file = fixture.file("/app/a/Main.kt");
    let text = fixture.vfs.contents(file).unwrap();
    let start = text.find(selected).expect("the selected text is there");
    let range = TextRange::new(start, start + selected.len());
    let offered = analysis.assists(file, range, false).unwrap();
    assert!(offered.iter().any(|a| a.id == id), "offered: {offered:?}");
    let change = match analysis
        .resolve_assist(file, range, id, name, false)
        .unwrap()
    {
        Ok((change, _)) => change,
        Err(why) => return format!("refused: {why}"),
    };
    applied(&fixture, change)
}

fn applied(fixture: &Fixture, change: crate::SourceChange) -> String {
    let mut changes = change.edits;
    changes.sort_by_key(|(file, _)| fixture.vfs.path(*file).to_owned());
    let mut out = String::new();
    for (file, mut edits) in changes {
        let mut text = fixture.vfs.contents(file).unwrap().to_string();
        edits.sort_by_key(|e| (e.range.start, e.range.end));
        for edit in edits.iter().rev() {
            text.replace_range(edit.range.as_range(), &edit.new_text);
        }
        let parse = syntax::parse(text.as_str().into(), syntax::Language::Kotlin);
        assert!(parse.errors().is_empty(), "syntax errors in:\n{text}");
        out.push_str(&text);
    }
    out
}

fn one(code: &str, selected: &str, id: &str) -> String {
    let files = format!("//- /app/a/Main.kt\npackage a\n{code}");
    let text = after(&files, selected, id, None);
    text.trim_start_matches("package a\n").to_owned()
}

#[test]
fn a_variable_is_declared_before_its_statement() {
    let code = "fun f(a: String): Int {\n    println(1)\n    return a.length + 2\n}\n";
    assert_eq!(
        one(code, "a.length", "extract.variable"),
        "fun f(a: String): Int {\n    println(1)\n    val length = a.length\n    return length + 2\n}\n"
    );
    let code = "fun f(a: String) = a.length + 2\n";
    assert_eq!(
        one(code, "a.length", "extract.variable"),
        "fun f(a: String): Int {\n    val length = a.length\n    return length + 2\n}\n"
    );
}

#[test]
fn a_constant_replaces_every_place() {
    let code = "fun f(): Int = 40 + 1\n\nfun g(): Int = 40\n";
    assert_eq!(
        one(code, "40", "extract.constant"),
        "private const val VALUE = 40\n\nfun f(): Int = VALUE + 1\n\nfun g(): Int = VALUE\n"
    );
}

#[test]
fn a_function_takes_what_it_needs_and_returns_what_is_needed() {
    let code = "\
class Cart(val factor: Int) {
    fun total(prices: List<Int>): Int {
        var sum = 0
        for (price: Int in prices) {
            sum += price * factor
        }
        println(sum)
        return sum
    }
}
";
    let selected = "for (price: Int in prices) {\n            sum += price * factor\n        }";
    assert_eq!(
        one(code, selected, "extract.function"),
        "\
class Cart(val factor: Int) {
    fun total(prices: List<Int>): Int {
        var sum = 0
        sum = extracted(prices, sum)
        println(sum)
        return sum
    }

    private fun extracted(prices: List<Int>, sum: Int): Int {
        var sum = sum
        for (price: Int in prices) {
            sum += price * factor
        }
        return sum
    }
}
"
    );
    assert_eq!(
        one(code, "price * factor", "extract.function"),
        "\
class Cart(val factor: Int) {
    fun total(prices: List<Int>): Int {
        var sum = 0
        for (price: Int in prices) {
            sum += extracted(price)
        }
        println(sum)
        return sum
    }

    private fun extracted(price: Int) = price * factor
}
"
    );
    let selected = "println(sum)\n        return sum";
    assert!(one(code, selected, "extract.function").contains("        return extracted(sum)\n"));
}

#[test]
fn a_function_is_refused_where_it_would_change_the_program() {
    let code = "\
fun f(list: List<Int>): Int {
    for (x in list) {
        if (x == 1) return x
        if (x == 2) break
        println(x)
    }
    val a = 1
    val b = 2
    return a + b
}
fun g(s: String?): Int {
    if (s != null) {
        println(s.length)
    }
    return 0
}
";
    let refused = |selected: &str| one(code, selected, "extract.function");
    assert!(refused("if (x == 1) return x").contains("can return from the function"));
    assert!(refused("if (x == 2) break").contains("`break` of a loop"));
    assert!(refused("val a = 1\n    val b = 2").contains("`a` and `b`"));
    // The type is the one after the check.
    let text = one(code, "println(s.length)", "extract.function");
    let function = "private fun extracted(s: String) {\n    println(s.length)\n}";
    assert!(text.contains(function), "{text}");
}

#[test]
fn a_variable_is_replaced_by_its_value() {
    let code = "fun f(a: Int, b: Int): Int {\n    val sum = a + b\n    println(\"is $sum\")\n    return sum.plus(sum)\n}\n";
    let expected = "fun f(a: Int, b: Int): Int {\n    println(\"is ${a + b}\")\n    return (a + b).plus(a + b)\n}\n";
    assert_eq!(one(code, "sum", "inline"), expected);
    assert_eq!(one(code, "val sum = a + b", "inline"), expected);
    let code = "fun f(a: String) {\n    val x = a.toString()\n    println(x)\n    println(x)\n}\n";
    assert!(one(code, "x", "inline").contains("happen 2 times"));
    let code = "fun f() {\n    var i = 1\n    val x = i\n    i = 2\n    println(x)\n}\n";
    assert!(one(code, "x", "inline").contains("`i`, which changes later"));
}

#[test]
fn a_function_is_replaced_by_what_it_does() {
    let files = "\
//- /app/a/Main.kt
package a

/** Doubles. */
fun twice(n: Int, more: Int = 1): Int = n + n + more

fun use() = twice(3).plus(1)
//- /app/b/Other.kt
package b
import a.twice

fun use(x: Int) {
    println(twice(more = 2, n = x))
}
";
    assert_eq!(
        after(files, "twice", "inline", None),
        "package a\n\nfun use() = (3 + 3 + 1).plus(1)\npackage b\n\nfun use(x: Int) {\n    println(x + x + 2)\n}\n"
    );
    let code = "\
class Box(val n: Int) {
    fun show(text: String) {
        val all = text.plus(n)
        println(all)
    }
}
fun use(box: Box) {
    println(1)
    box.show(\"a\".plus(1))
}
";
    assert_eq!(
        one(code, "show", "inline"),
        "\
class Box(val n: Int) {
}
fun use(box: Box) {
    println(1)
    val all = \"a\".plus(1).plus(box.n)
    println(all)
}
"
    );
}

#[test]
fn callers_pass_the_new_parameters() {
    let files = "\
//- /app/a/Main.kt
package a
interface Shop {
    fun buy(name: String, count: Int = 1, done: () -> Unit)
}
class Small : Shop {
    override fun buy(name: String, count: Int, done: () -> Unit) {
        println(count)
    }
}
fun use(shop: Shop, small: Small) {
    shop.buy(\"a\", 2) { println(1) }
    small.buy(\"b\") {}
}
class Box(val a: Int, b: String)
val box = Box(1, b = \"x\")
";
    let text = after(
        files,
        "buy",
        "signature",
        Some("fast: Boolean = true, count, done"),
    );
    assert!(
        text.contains("    fun buy(fast: Boolean, count: Int = 1, done: () -> Unit)\n"),
        "{text}"
    );
    assert!(
        text.contains("override fun buy(fast: Boolean, count: Int, done: () -> Unit) {"),
        "{text}"
    );
    assert!(text.contains("shop.buy(true, 2) { println(1) }"), "{text}");
    assert!(text.contains("small.buy(true) {}"), "{text}");
    let text = after(files, "buy", "signature", Some("done, name, count"));
    assert!(
        text.contains("shop.buy({ println(1) }, \"a\", 2)"),
        "{text}"
    );
    let text = after(files, "buy", "signature", Some("name, done"));
    assert_eq!(text, "refused: `count` is used in the code of the function");
    let text = after(files, "Box", "signature", Some("b, a"));
    assert!(
        text.contains("class Box(b: String, val a: Int)\nval box = Box(b = \"x\", a = 1)"),
        "{text}"
    );
}

#[test]
fn only_what_nothing_uses_is_deleted() {
    let code = "fun used() = 1\n\n/** Old. */\nfun old() = used()\n\nfun last() = used()\n";
    assert_eq!(
        one(code, "old", "delete"),
        "fun used() = 1\n\nfun last() = used()\n"
    );
    assert!(one(code, "used", "delete").contains("used 2 times in 1 files"));
}

#[test]
fn a_declaration_moves_with_its_imports() {
    let files = "\
//- /app/a/Main.kt
package a
import b.Helper

/** Sells. */
class Shop(val helper: Helper, val kind: Kind)

class Kind
fun use() = Shop(Helper(), Kind())
//- /app/b/Helper.kt
package b
class Helper
//- /app/c/Other.kt
package c
import a.Shop

fun price(shop: Shop) = 1
//- /app/d/Target.kt
package d

val x = 1
";
    let fixture = Fixture::with_mini_stdlib(files);
    let analysis = Analysis {
        db: fixture.database.clone(),
    };
    let file = fixture.file("/app/a/Main.kt");
    let start = fixture.vfs.contents(file).unwrap().find("Shop").unwrap();
    let range = TextRange::new(start, start);
    assert_eq!(
        analysis.movable(file, range).unwrap().as_deref(),
        Some("Shop.kt")
    );
    let to = fixture.file("/app/d/Target.kt");
    let path = std::path::Path::new("/app/d/Target.kt");
    let change = analysis
        .relocated(
            file,
            range,
            std::path::Path::new("/app/a/Main.kt"),
            path,
            Some(to),
            false,
        )
        .unwrap()
        .unwrap()
        .0;
    assert_eq!(
        applied(&fixture, change),
        "\
package a
import b.Helper
import d.Shop

class Kind
fun use() = Shop(Helper(), Kind())
package c
import d.Shop

fun price(shop: Shop) = 1
package d

import a.Kind
import b.Helper

val x = 1

/** Sells. */
class Shop(val helper: Helper, val kind: Kind)
"
    );
    let path = std::path::Path::new("/app/a/Shop.kt");
    let change = analysis
        .relocated(
            file,
            range,
            std::path::Path::new("/app/a/Main.kt"),
            path,
            None,
            false,
        )
        .unwrap()
        .unwrap()
        .0;
    let expected = "package a\n\nimport b.Helper\n\n/** Sells. */\nclass Shop(val helper: Helper, val kind: Kind)\n";
    assert_eq!(change.created[0].1, expected);
    assert_eq!(change.edits.len(), 1);
}

#[test]
fn an_import_of_several_functions_stays_when_one_moves() {
    let files = "\
//- /app/a/One.kt
package a
fun put(x: Int) = x
//- /app/a/Two.kt
package a
fun put(x: String) = x
//- /app/c/Other.kt
package c
import a.put

fun all() { put(1); put(\"\") }
//- /app/d/Target.kt
package d

val x = 1
";
    let fixture = Fixture::with_mini_stdlib(files);
    let analysis = Analysis {
        db: fixture.database.clone(),
    };
    let file = fixture.file("/app/a/One.kt");
    let start = fixture.vfs.contents(file).unwrap().find("put").unwrap();
    let range = TextRange::new(start, start);
    let to = Some(fixture.file("/app/d/Target.kt"));
    let [from, path] = ["/app/a/One.kt", "/app/d/Target.kt"].map(std::path::Path::new);
    let change = analysis.relocated(file, range, from, path, to, false);
    let after = applied(&fixture, change.unwrap().unwrap().0);
    assert!(after.contains("import a.put\nimport d.put\n"), "{after}");
}

#[test]
fn a_lambda_that_becomes_an_argument_is_no_longer_after_the_call() {
    let code = "fun put(a: Int, make: () -> Int) = a\nfun use() { put(1) { 2 } }\n";
    let files = format!("//- /app/a/Main.kt\npackage a\n{code}");
    let after = after(&files, "put", "signature", Some("a, make, b: Int = 7"));
    assert!(after.contains("put(1, { 2 }, 7) }"), "{after}");
}

#[test]
fn what_an_assignment_writes_is_no_value_and_no_changed_variable() {
    let code = "class Box { var x = 1 }\nfun use(box: Box) {\n    box.x = 2\n    print(box)\n}\n";
    let after = one(code, "box.x = 2", "extract.function");
    assert!(after.contains("\n    extracted(box)\n"), "{after}");
    let fixture =
        Fixture::with_mini_stdlib("//- /app/a/Main.kt\nfun use() {\n    var x = 1\n    x = 2\n}\n");
    let analysis = Analysis {
        db: fixture.database.clone(),
    };
    let offered = analysis.assists(
        fixture.file("/app/a/Main.kt"),
        TextRange::new(30, 31),
        false,
    );
    let offered = offered.unwrap();
    assert!(
        offered.iter().all(|a| a.id != "extract.variable"),
        "{offered:?}"
    );
}

#[test]
fn a_changed_variable_is_the_one_value_of_a_function() {
    let code = "fun f(a: Int): Int {\n    var i = a\n    i++\n    return i\n}\n";
    assert_eq!(
        one(code, "i++", "extract.function"),
        "fun f(a: Int): Int {\n    var i = a\n    i = extracted(i)\n    return i\n}\n\n\
         private fun extracted(i: Int): Int {\n    var i = i\n    i++\n    return i\n}\n"
    );
    let code =
        "fun f(a: Int): Int {\n    var i = a\n    return g(i++) + i\n}\nfun g(a: Int): Int = a\n";
    assert_eq!(
        one(code, "g(i++)", "extract.function"),
        "refused: it changes `i` and gives a value too"
    );
}

#[test]
fn this_is_not_moved_to_where_it_is_another_object() {
    let code = "\
interface Run { fun run(): Int }
class A {
    fun size(): Int = 1
    fun f(): Run {
        val me = this
        return object : Run { override fun run(): Int = me.size() }
    }
}
";
    assert_eq!(
        one(code, "me", "inline"),
        "refused: its value uses `this`, which is another object at a use"
    );
}

#[test]
fn a_value_that_is_compared_with_null_stays_a_variable() {
    let code = "\
class B(val next: B?)
fun f(b: B): B? {
    val after = b.next
    if (after != null) return after.next
    return null
}
";
    assert!(one(code, "after", "inline").starts_with("refused: it is compared with `null`"));
}

#[test]
fn a_property_that_can_change_is_checked_in_a_variable() {
    let code = "\
class B(var next: B?, val last: B?) {
    fun f(): B? {
        val after = next
        if (after != null) return g(after)
        val end = last
        if (end != null) return g(end)
        return null
    }
    fun h(): B? {
        val old = next
        next = null
        return old
    }
    fun g(b: B) = b
}
";
    assert!(one(code, "after", "inline").starts_with("refused: it is compared with `null`"));
    assert!(one(code, "end", "inline").contains("if (last != null) return g(last)"));
    assert!(one(code, "old", "inline").contains("`next`, which changes later"));
}

#[test]
fn what_an_object_names_is_named_with_it_outside() {
    let files = "\
//- /app/a/Main.kt
package a

object Limits {
    const val LEAST = 8
    fun tell(n: Int): String = \"$n is not $LEAST\"
    fun own() = tell(1)
}
//- /app/b/Other.kt
package b
import a.Limits

fun use(x: Int) = Limits.tell(x)
";
    assert_eq!(
        after(files, "tell", "inline", None),
        "package a\n\nobject Limits {\n    const val LEAST = 8\n    fun own() = \"${1} is not $LEAST\"\n}\npackage b\nimport a.Limits\n\nfun use(x: Int) = \"${x} is not ${Limits.LEAST}\"\n"
    );
}

#[test]
fn an_interface_names_the_classes_inside_of_the_class() {
    let code = "\
class Store {
    class Row(val n: Int)
    fun first(rows: List<Row>): Row = rows.first()
    val last = Row(1)
}
";
    let after = one(code, "Store", "extract.interface");
    let interface = "\
interface StoreApi {
    fun first(rows: List<Store.Row>): Store.Row
    val last: Store.Row
}";
    assert!(after.contains(interface), "{after}");
}

#[test]
fn a_type_whose_name_is_taken_is_written_in_full() {
    let files = "\
//- /app/a/Reply.kt
package a
class Reply
//- /app/b/Reply.kt
package b
class Reply { class Builder }
//- /app/a/Main.kt
package a
fun wrap(reply: Reply) {
    val result = b.Reply.Builder()
}
";
    let after = after(files, "result", "type.add", None);
    assert!(
        after.contains("package a\nfun wrap(reply: Reply) {\n    val result: b.Reply.Builder = "),
        "{after}"
    );
}

#[test]
fn an_import_of_several_functions_stays_when_one_is_replaced() {
    let files = "\
//- /app/a/Main.kt
package a
object All {
    fun make(x: Int) = x
    fun make(x: String) = x
}
//- /app/c/Other.kt
package c
import a.All.make

fun use() { make(1); make(\"\") }
";
    let after = after(files, "make", "inline", None);
    assert!(
        after.contains("import a.All.make\n\nfun use() { 1; make("),
        "{after}"
    );
}

#[test]
fn a_member_called_without_its_object_has_a_type() {
    let code = "\
class Lines {
    fun next(): String = \"\"
    fun all() {
        val line = next()
        val more = line
    }
}
";
    assert!(one(code, "val line", "type.add").contains("val line: String = next()"));
}

#[test]
fn a_function_stays_where_its_names_mean_something_else() {
    let code = "\
class Tool(val params: List<String>)
fun Tool.has(key: String): Boolean = params.contains(key)
fun Tool.use(params: Int): Boolean = has(\"\")
";
    let why = one(code, "has", "inline");
    assert!(why.contains("`params` has another meaning"), "{why}");
    let code = "\
enum class Code {
    A;
    companion object {
        fun first() = values()
    }
}
fun use() = Code.first()
";
    let why = one(code, "first", "inline");
    assert!(why.contains("`values` of the enum"), "{why}");
}

#[test]
fn a_function_of_two_interfaces_binds_all_of_both() {
    let files = "\
//- /app/a/Main.kt
package a
interface One { fun stop() }
interface Two { fun stop() }
class Both : One, Two { override fun stop() {} }
class First : One { override fun stop() {} }
class Second : Two { override fun stop() {} }
";
    let after = after(files, "stop", "signature", Some("n: Int = 7"));
    assert_eq!(after.matches("stop(n: Int)").count(), 5, "{after}");
}

#[test]
fn an_import_with_another_name_goes_along() {
    let line = crate::diagnostics::imports::import_line("a.in.B as C");
    assert_eq!(line, "import a.`in`.B as C\n");
}

#[test]
fn a_member_stays_below_a_class_that_can_not_see_its_type() {
    let files = "\
//- /app/a/Main.kt module=:app deps=:base
package a
import b.Base
class Low : Base() {
    fun me() = this
}
//- /base/b/Base.kt module=:base
package b
abstract class Base
";
    let why = after(files, "me", "pull.up", Some("abstract Base"));
    assert!(why.contains("a module that can't be used there"), "{why}");
}

#[test]
fn a_named_argument_keeps_its_name() {
    let code = "\
object Search {
    val exact = true
    fun has(text: String): Boolean = same(text, exact = exact) || same(text, exact = true)
    fun same(text: String, exact: Boolean) = exact
}
fun use() = Search.has(\"\")
";
    let after = one(code, "has", "inline");
    assert!(
        after.contains("same(\"\", exact = Search.exact) || Search.same(\"\", exact = true)"),
        "{after}"
    );
}

#[test]
fn an_argument_after_any_number_of_others_is_named() {
    let files = "\
//- /app/a/Main.kt
package a
fun put(vararg names: String) {}
fun use() = put(\"a\", \"b\")
";
    let after = after(files, "put", "signature", Some("names, n: Int = 7"));
    assert!(after.contains("put(\"a\", \"b\", n = 7)"), "{after}");
}

#[test]
fn an_override_of_something_unknown_stays() {
    let code = "class A : Missing() {\n    override fun made(a: Int): Int = a\n}\n";
    assert_eq!(
        one(code, "made", "delete"),
        "refused: it overrides something that isn't found"
    );
}

#[test]
fn missing_members_are_written() {
    let code = "\
interface Shape {
    val name: String
    fun area(scale: Int): Int
}
class Square : Shape
";
    let text = one(code, "Square", "implement");
    assert!(
        text.contains("class Square : Shape {\n    override val name: String")
            && text.contains("    override fun area(scale: Int): Int {\n"),
        "{text}"
    );
}

#[test]
fn members_of_an_enum_come_after_its_entries() {
    let code =
        "interface Named { fun title(): String }\nenum class E : Named {\n    A,\n    B\n}\n";
    let text = one(code, "E ", "implement");
    assert!(
        text.contains("    A,\n    B;\n\n    override fun title(): String {\n"),
        "{text}"
    );
}

#[test]
fn problems_are_fixed() {
    let code = "class B {\n    val size: Int = 1\n}\nfun f(a: B?): Int = a.size\n";
    assert_eq!(
        one(code, "size\n", "fix.safe-call"),
        "class B {\n    val size: Int = 1\n}\nfun f(a: B?): Int = a?.size\n"
    );
    assert_eq!(
        one(code, "size\n", "fix.not-null"),
        "class B {\n    val size: Int = 1\n}\nfun f(a: B?): Int = a!!.size\n"
    );
    let code = "fun f(): Int {\n    val i = 1\n    i = 2\n    return i\n}\n";
    assert_eq!(
        one(code, "i = 2", "fix.var"),
        "fun f(): Int {\n    var i = 1\n    i = 2\n    return i\n}\n"
    );
    let code = "fun f(): Int {\n    return g(1, \"\")\n}\n";
    let text = one(code, "g(1", "create.function");
    assert!(text.contains("fun g("), "{text}");
}

#[test]
fn code_is_written_another_way() {
    let code = "fun f(a: Int): Int = a + 1\n";
    let block = "fun f(a: Int): Int {\n    return a + 1\n}\n";
    assert_eq!(one(code, "f", "body.block"), block);
    assert_eq!(one(block, "f", "body.expression"), code);
    let code = "fun f(a: Int): String = if (a == 1) \"one\" else \"more\"\n";
    assert_eq!(
        one(code, "if", "if.invert"),
        "fun f(a: Int): String = if (a != 1) \"more\" else \"one\"\n"
    );
    let code = "fun g(a: Int, b: Int): Int = a\nfun f(): Int = g(1, 2)\n";
    assert_eq!(
        one(code, "g(1", "arguments.named"),
        "fun g(a: Int, b: Int): Int = a\nfun f(): Int = g(a = 1, b = 2)\n"
    );
    let code = "fun f(): Int {\n    val a = 1\n    return a\n}\n";
    assert_eq!(
        one(code, "a =", "type.add"),
        "fun f(): Int {\n    val a: Int = 1\n    return a\n}\n"
    );
}

#[test]
fn an_unknown_type_is_not_written() {
    let code = "fun f() {\n    val a = missing()\n    println(a)\n}\n";
    assert_eq!(
        one(code, "val a = missing()", "extract.function"),
        "refused: a type it has to write isn't known"
    );
}

#[test]
fn the_start_of_a_program_is_used() {
    assert_eq!(
        one("fun main() {}\n", "main", "delete"),
        "refused: the program starts there"
    );
}
#[test]
fn an_interface_has_what_a_class_shows() {
    let code = "\
class Store<T>(val name: String, private val code: Int) {
    fun load(key: String, tries: Int = 3): T? = null
    fun size() = code
    private fun hidden() {}
}
";
    assert_eq!(
        one(code, "Store", "extract.interface"),
        "\
interface StoreApi<T> {
    val name: String
    fun load(key: String, tries: Int = 3): T?
    fun size(): Int
}

class Store<T>(override val name: String, private val code: Int) : StoreApi<T> {
    override fun load(key: String, tries: Int): T? = null
    override fun size() = code
    private fun hidden() {}
}
"
    );
    let files = format!("//- /app/a/Main.kt\npackage a\n{code}");
    let text = after(&files, "Store", "extract.interface", Some("Sized(size)"));
    assert!(
        text.contains("interface Sized {\n    fun size(): Int\n}\n")
            && text.contains("private val code: Int) : Sized {"),
        "{text}"
    );
}

#[test]
fn a_member_moves_up_with_what_it_needs() {
    let files = "\
//- /app/a/Base.kt
package a
open class Base
//- /app/a/Main.kt
package b
import a.Base
class Low : Base() {
    /** Twice. */
    fun twice(): Int = two() * factor
    private fun two(): Int = 2
    private val factor = 1
    fun other(): Int = factor
}
";
    assert_eq!(
        after(files, "twice", "pull.up", None),
        "\
package a
open class Base {
    /** Twice. */
    fun twice(): Int = two() * factor

    private fun two(): Int = 2

    protected val factor = 1
}
package b
import a.Base
class Low : Base() {
    fun other(): Int = factor
}
"
    );
}

#[test]
fn an_interface_gets_only_the_declaration() {
    let code = "interface Base\nclass Low : Base {\n    fun one(): Int = 1\n}\n";
    assert_eq!(
        one(code, "one", "pull.up"),
        "interface Base {\n    fun one(): Int\n}\nclass Low : Base {\n    override fun one(): Int = 1\n}\n"
    );
    let code = "interface Base\nclass B : Base\nclass Low : Base {\n    fun one(): Int = 1\n}\n";
    assert_eq!(
        one(code, "one", "pull.up"),
        "refused: `B` would have to implement it too"
    );
}

#[test]
fn a_member_moves_down_to_every_class_below() {
    let code = "\
open class Base {
    fun one(): Int = 1
}
class A : Base() {
    fun two(): Int = one() + 1
}
class B : Base()
";
    assert_eq!(
        one(code, "one", "push.down"),
        "\
open class Base {
}
class A : Base() {
    fun two(): Int = one() + 1

    fun one(): Int = 1
}
class B : Base() {
    fun one(): Int = 1
}
"
    );
    let code = format!("{code}fun f(base: Base): Int = base.one()\n");
    assert_eq!(
        one(&code, "one", "push.down"),
        "refused: line 9 uses it on the class above, not on one below"
    );
}

#[test]
fn a_boolean_says_the_opposite_everywhere() {
    let files = r#"
//- /app/a/Main.kt
package a
interface Door { fun isOpen(): Boolean }
class Front(var locked: Boolean) : Door {
    override fun isOpen() = !locked && 1 == 1
}
class Back(private val door: Door) : Door {
    override fun isOpen(): Boolean {
        if (door.isOpen()) return door.isOpen()
        listOf(1).forEach { return@forEach }
        return false
    }
}
//- /app/b/Use.kt
package b
import a.*
fun use(door: Door, front: Front): String {
    front.locked = !door.isOpen()
    front.locked = front.locked == true
    val made = Front(locked = 1 == 2)
    if (!door.isOpen()) return "${door.isOpen()}"
    return door.isOpen().toString() + front.locked
}
"#;
    assert_eq!(
        after(files, "isOpen", "invert", Some("isClosed")),
        r#"package a
interface Door { fun isClosed(): Boolean }
class Front(var locked: Boolean) : Door {
    override fun isClosed() = !(!locked && 1 == 1)
}
class Back(private val door: Door) : Door {
    override fun isClosed(): Boolean {
        if (!door.isClosed()) return door.isClosed()
        listOf(1).forEach { return@forEach }
        return true
    }
}
package b
import a.*
fun use(door: Door, front: Front): String {
    front.locked = door.isClosed()
    front.locked = front.locked == true
    val made = Front(locked = 1 == 2)
    if (door.isClosed()) return "${!door.isClosed()}"
    return (!door.isClosed()).toString() + front.locked
}
"#
    );
    assert_eq!(
        after(files, "locked", "invert", None),
        r#"package a
interface Door { fun isOpen(): Boolean }
class Front(var notLocked: Boolean) : Door {
    override fun isOpen() = notLocked && 1 == 1
}
class Back(private val door: Door) : Door {
    override fun isOpen(): Boolean {
        if (door.isOpen()) return door.isOpen()
        listOf(1).forEach { return@forEach }
        return false
    }
}
package b
import a.*
fun use(door: Door, front: Front): String {
    front.notLocked = door.isOpen()
    front.notLocked = !front.notLocked != true
    val made = Front(notLocked = 1 != 2)
    if (!door.isOpen()) return "${door.isOpen()}"
    return door.isOpen().toString() + !front.notLocked
}
"#
    );
    let code = "fun f(open: Boolean = true) = \"$open\"\nfun g() = f(open = 1 < 2)\n";
    assert_eq!(
        one(code, "open", "invert"),
        "fun f(notOpen: Boolean = false) = \"${!notOpen}\"\nfun g() = f(notOpen = !(1 < 2))\n"
    );
    let code = "class A { val open: Boolean = true }\nfun g(a: A?) = a?.open\n";
    let why = one(code, "open", "invert");
    assert!(why.contains("line 3 uses it after `?.`"), "{why}");
}

#[test]
fn parameters_become_one_object() {
    let files = r#"
//- /app/a/Main.kt
package a
/** What is there. */
open class Shop {
    class Item
    open fun find(name: String, from: Int, to: Int = 9, item: Item?): Int = from + to + name.length
    fun all() = find("a", 1, 2, null) + find("b", find("c", 3, item = null), to = 4, null)
}
//- /app/b/Use.kt
package b
import a.Shop
class Small : Shop() {
    override fun find(name: String, from: Int, to: Int, item: Item?): Int {
        println("$from")
        return super.find(name, from - 1, to, item)
    }
}
"#;
    assert_eq!(
        after(
            files,
            "find",
            "parameter.object",
            Some("Range(from, to, item)")
        ),
        r#"package a
data class Range(val from: Int, val to: Int = 9, val item: Shop.Item?)

/** What is there. */
open class Shop {
    class Item
    open fun find(name: String, range: Range): Int = range.from + range.to + name.length
    fun all() = find("a", Range(1, 2, null)) + find("b", Range(find("c", Range(3, item = null)), 4, null))
}
package b
import a.Shop
import a.Range
class Small : Shop() {
    override fun find(name: String, range: Range): Int {
        println("${range.from}")
        return super.find(name, Range(range.from - 1, range.to, range.item))
    }
}
"#
    );
    let code = "fun <T> f(a: T, b: Int) = b\n";
    let why = one(code, "f", "parameter.object");
    assert!(why.contains("`T` is a type parameter"), "{why}");
    let code = "fun f(a: Int, b: () -> Int) = b() + a\nfun g() = f(1) { 2 }\n";
    assert_eq!(
        one(code, "f", "parameter.object"),
        "data class FOptions(val a: Int, val b: () -> Int)\n\nfun f(fOptions: FOptions) = fOptions.b() + fOptions.a\nfun g() = f(FOptions(1, { 2 }))\n"
    );
}

#[test]
fn a_type_gets_a_name() {
    let code = "\
class Shop {
    class Item
    val items: Map<String, List<Item>> = mapOf()
    fun same(): Map<String, List<Item>>? = items
}
";
    assert_eq!(
        one(code, "Map<String, List<Item>>", "extract.typealias"),
        "\
typealias StringListItemMap = Map<String, List<Shop.Item>>

class Shop {
    class Item
    val items: StringListItemMap = mapOf()
    fun same(): StringListItemMap? = items
}
"
    );
}

#[test]
fn a_class_gets_a_superclass() {
    let code = r#"
interface Named
class Store<T>(private val code: Int, val name: String) : Named {
    private val rows: MutableList<T> = mutableListOf()
    val half: Int
        get() = code / 2

    /** All of them. */
    fun load(key: String): T? {
        log(key)
        return rows.first()
    }

    fun size() = code
    private fun log(text: String) = println(text)
    fun total(): Int = size() + rows.size
}
"#;
    assert_eq!(
        one(code, "Store", "extract.superclass"),
        r#"
interface Named
abstract class BaseStore<T> {
    protected abstract val code: Int
    abstract val name: String

    private val rows: MutableList<T> = mutableListOf()

    val half: Int
        get() = code / 2

    /** All of them. */
    fun load(key: String): T? {
        log(key)
        return rows.first()
    }

    fun size() = code

    private fun log(text: String) = println(text)

    fun total(): Int = size() + rows.size
}

class Store<T>(protected override val code: Int, override val name: String) : BaseStore<T>(), Named
"#
    );
    let files = format!("//- /app/a/Main.kt\npackage a\n{code}");
    assert_eq!(
        after(
            &files,
            "Store",
            "extract.superclass",
            Some("Base(load, abstract size)")
        ),
        r#"package a

interface Named
abstract class Base<T> {
    abstract fun size(): Int

    protected val rows: MutableList<T> = mutableListOf()

    /** All of them. */
    fun load(key: String): T? {
        log(key)
        return rows.first()
    }

    private fun log(text: String) = println(text)
}

class Store<T>(private val code: Int, val name: String) : Base<T>(), Named {
    val half: Int
        get() = code / 2

    override fun size() = code
    fun total(): Int = size() + rows.size
}
"#
    );
    let code = "open class A\nclass B : A() { fun f() = 1 }\n";
    let why = one(code, "B", "extract.superclass");
    assert!(why.contains("extends `A` already"), "{why}");
    let code = "class B(n: Int) { val twice = n * 2 }\n";
    let why = one(code, "B", "extract.superclass");
    assert!(
        why.contains("uses `n`, which only the constructor"),
        "{why}"
    );
}

#[test]
fn a_property_goes_with_its_accessors() {
    let code = "\
open class Base
class Store(var code: Int) : Base() {
    /** Half of it. */
    var half: Int
        get() = 2
        set(value) {
            println(value)
        }

    fun size() = 1
}
";
    let after = one(code, "half", "pull.up");
    let expected = "\
open class Base {
    /** Half of it. */
    var half: Int
        get() = 2
        set(value) {
            println(value)
        }
}
class Store(var code: Int) : Base() {
    fun size() = 1
}
";
    assert_eq!(after, expected);
    assert_eq!(
        one(code, "half", "delete"),
        "open class Base\nclass Store(var code: Int) : Base() {\n    fun size() = 1\n}\n"
    );
}

#[test]
fn a_parameter_is_renamed_where_its_arguments_are_named() {
    let files = r#"
//- /app/a/Main.kt
package a
fun find(open: Boolean, size: Int = 1) = open
fun other(open: Boolean) = open
class Box(open: Boolean) { val shut = open }
fun use() = find(open = true) || other(open = false)
//- /app/b/Use.kt
package b
import a.*
fun use(open: Boolean) = find(size = 2, open = open) || other(open = open)
fun box() = Box(open = true)
"#;
    let fixture = Fixture::with_mini_stdlib(files);
    let analysis = Analysis {
        db: fixture.database.clone(),
    };
    let file = fixture.file("/app/a/Main.kt");
    let text = fixture.vfs.contents(file).unwrap();
    let label = text.find("find(open =").unwrap() + "find(".len();
    let change = analysis.rename(file, label, "shown").unwrap().unwrap();
    assert_eq!(
        applied(&fixture, change),
        r#"package a
fun find(shown: Boolean, size: Int = 1) = shown
fun other(open: Boolean) = open
class Box(open: Boolean) { val shut = open }
fun use() = find(shown = true) || other(open = false)
package b
import a.*
fun use(open: Boolean) = find(size = 2, shown = open) || other(open = open)
fun box() = Box(open = true)
"#
    );
    let parameter = text.find("Box(open").unwrap() + "Box(".len();
    let change = analysis.rename(file, parameter, "shown").unwrap().unwrap();
    let after = applied(&fixture, change);
    assert!(after.contains("fun box() = Box(shown = true)"), "{after}");
}

#[test]
fn a_member_changes_where_an_object_overrides_it() {
    let files = r#"
//- /app/a/Main.kt
package a
interface Door { fun isOpen(level: Int): Boolean; val high: Boolean }
//- /app/b/Use.kt
package b
import a.Door
val door = object : Door {
    override fun isOpen(level: Int) = level == 1
    override val high = true
    fun other() = isOpen(2)
}
fun use(): Door {
    class Local : Door {
        override fun isOpen(level: Int): Boolean = high
        override val high = false
    }
    return Local()
}
"#;
    let renamed = r#"package a
interface Door { fun shut(level: Int): Boolean; val high: Boolean }
package b
import a.Door
val door = object : Door {
    override fun shut(level: Int) = level == 1
    override val high = true
    fun other() = shut(2)
}
fun use(): Door {
    class Local : Door {
        override fun shut(level: Int): Boolean = high
        override val high = false
    }
    return Local()
}
"#;
    let fixture = Fixture::with_mini_stdlib(files);
    let analysis = Analysis {
        db: fixture.database.clone(),
    };
    for path in ["/app/a/Main.kt", "/app/b/Use.kt"] {
        let file = fixture.file(path);
        let text = fixture.vfs.contents(file).unwrap();
        let at = text.find("isOpen").unwrap();
        let change = analysis.rename(file, at, "shut").unwrap().unwrap();
        assert_eq!(applied(&fixture, change), renamed);
    }
    let changed = after(
        files,
        "isOpen",
        "signature",
        Some("name: String = \"a\", level"),
    );
    assert_eq!(
        changed.matches("(name: String, level: Int)").count(),
        3,
        "{changed}"
    );
    let inverted = after(files, "high", "invert", Some("low"));
    assert!(inverted.contains("override val low = false"), "{inverted}");
    assert!(inverted.contains("override val low = true"), "{inverted}");
    assert!(inverted.contains(": Boolean = !low"), "{inverted}");
}

#[test]
fn an_import_stays_for_the_others_of_its_name() {
    let files = r#"
//- /app/a/Main.kt
package a
fun String.read() = 1
fun Int.read() = 2
//- /app/b/Use.kt
package b
import a.read
fun use() = "".read() + 1.read()
//- /app/c/Use.kt
package c
import a.read
fun use() = 1.read()
"#;
    let fixture = Fixture::with_mini_stdlib(files);
    let analysis = Analysis {
        db: fixture.database.clone(),
    };
    let file = fixture.file("/app/a/Main.kt");
    let at = fixture.vfs.contents(file).unwrap().find("read").unwrap();
    let change = analysis.rename(file, at, "load").unwrap().unwrap();
    assert_eq!(
        applied(&fixture, change),
        r#"package a
fun String.load() = 1
fun Int.read() = 2
package b
import a.read
import a.load
fun use() = "".load() + 1.read()
"#
    );
}

/// What the client is told to change in Java code.
fn in_java(files: &str, at: &str, id: &str, name: Option<&str>) -> Vec<JavaChange> {
    let fixture = Fixture::with_mini_stdlib(files);
    let analysis = Analysis {
        db: fixture.database.clone(),
    };
    let file = fixture.file("/app/a/Main.kt");
    let start = fixture.vfs.contents(file).unwrap().find(at).unwrap();
    let range = TextRange::new(start, start + at.len());
    let [from, path] = ["/app/a/Main.kt", name.unwrap_or("")].map(std::path::Path::new);
    let change = match id {
        "move" => analysis.relocated(file, range, from, path, None, true),
        _ => analysis.resolve_assist(file, range, id, name, true),
    };
    let all = change.unwrap().unwrap().1;
    assert!(all.iter().all(|part| part.file == file));
    all.into_iter().map(|part| part.change).collect()
}

#[test]
fn a_client_that_changes_java_is_told_how() {
    let files = "\
//- /app/a/Main.kt
package a
interface Door {
    fun isOpen(level: Int, name: String): Boolean
}
fun twice(n: Int): Int = n * 2
private fun hidden(n: Int): Int = n
//- /app/a/Front.java
package a;
class Front implements Door {
    public boolean isOpen(int level, String name) { return UtilsKt.twice(1) > level; }
}
";
    let signature = |new| in_java(files, "isOpen", "signature", Some(new));
    let parameter = |name: &str, declared: Option<&str>| JavaParameter {
        name: name.to_owned(),
        declared: declared.map(str::to_owned),
    };
    let expected = JavaChange::Parameters {
        old: vec!["level".to_owned(), "name".to_owned()],
        new: vec![
            parameter("name", None),
            parameter("level", Some("long level")),
            parameter("deep", Some("Integer deep = null")),
        ],
        is_overridden: true,
        has_overloads: false,
    };
    assert_eq!(
        signature("name, level: Long, deep: Int? = null"),
        [expected]
    );
    for new in [
        "name, level, all: List<Int> = emptyList()",
        "name, level, n: Int = twice(1)",
    ] {
        assert!(
            matches!(signature(new)[..], [JavaChange::Refused(_)]),
            "{new}"
        );
    }
    let inverted = JavaChange::Invert {
        from: "isOpen".to_owned(),
        to: "isShut".to_owned(),
    };
    assert_eq!(
        in_java(files, "isOpen", "invert", Some("isShut")),
        [inverted]
    );
    let to = |path| in_java(files, "twice", "move", Some(path));
    assert_eq!(
        to("/app/a/math.kt"),
        [JavaChange::Facade("a.MathKt".to_owned())]
    );
    assert_eq!(
        in_java(files, "hidden", "signature", Some("n, m: Int = 1")),
        []
    );
}

#[test]
fn members_in_one_line_and_of_an_objects_class_move_right() {
    let code = "open class Shape(val w: Int) { fun area(): Int = 1; private fun half() = 2 }\nobject Single { fun go(): Int = 1; @JvmField val x = 2 }\n";
    let files = format!("//- /app/a/Main.kt\npackage a\n{code}");
    let text = after(&files, "Shape", "extract.superclass", Some("Base"));
    assert!(
        text.contains("open class Shape(override val w: Int) : Base() { private fun half() = 2 }"),
        "{text}"
    );
    let text = after(&files, "Single", "extract.superclass", Some("Base"));
    assert!(
        text.contains("object Single : Base() { @JvmField val x = 2 }"),
        "{text}"
    );
    let text = after(&files, "Single", "extract.superclass", Some("Base(x)"));
    assert!(text.starts_with("refused: `JvmField` makes it"), "{text}");
}

#[test]
fn calls_among_the_arguments_of_a_changed_call_are_changed_too() {
    let code = "fun first(a: Int, b: Int) = a + b\nfun second(done: () -> Int, n: Int) = done() + n\nval x = first(first(1, 2), first(3, first(4, 5)))\nval y = second({ second({ 1 }, 2) }, 3)\n";
    let files = format!("//- /app/a/Main.kt\npackage a\n{code}");
    let text = after(&files, "first", "signature", Some("b, a, c: Int = 0"));
    assert!(
        text.contains("val x = first(a = first(2, 1, 0), b = first(first(5, 4, 0), 3, 0), c = 0)"),
        "{text}"
    );
    let text = after(&files, "second", "signature", Some("n, done"));
    assert!(
        text.contains("val y = second(3, { second(2, { 1 }) })"),
        "{text}"
    );
}

#[test]
fn lambdas_and_the_order_of_arguments_follow_a_changed_signature() {
    let code = "\
fun interface Sender { fun go(a: String, b: String): String }
val s = Sender { a, b -> a + b }
fun take(sender: Sender) = sender.go(x(), y())
fun x() = \"x\"
fun y() = \"y\"
val t = take { p, q -> p + q }
val u = take { _, q -> s.go(\"1\", q) }
";
    let files = format!("//- /app/a/Main.kt\npackage a\n{code}");
    let text = after(&files, "go", "signature", Some("b, a, c: Int = 0"));
    assert_eq!(
        text.trim_start_matches("package a\n"),
        "\
fun interface Sender { fun go(b: String, a: String, c: Int): String }
val s = Sender { b, a, _ -> a + b }
fun take(sender: Sender) = sender.go(a = x(), b = y(), c = 0)
fun x() = \"x\"
fun y() = \"y\"
val t = take { q, p, _ -> p + q }
val u = take { q, _, _ -> s.go(q, \"1\", 0) }
"
    );
    let text = after(&files, "go", "signature", Some("b"));
    assert_eq!(text, "refused: the function in line 3 uses `a`");
    let one = "\
fun interface Op { fun run(n: Int): Int }
val a = Op { it + 1 }
val b = Op { 2 }
fun with(op: Op) = op.run(1)
fun plain(n: Int) = n
";
    let files = format!("//- /app/a/Main.kt\npackage a\n{one}");
    let text = after(&files, "run", "signature", Some("s: String = \"\", n"));
    assert!(text.contains("val a = Op { _, it -> it + 1 }"), "{text}");
    assert!(text.contains("val b = Op { _, _ -> 2 }"), "{text}");
    let files = format!("{files}val c = with(::plain)\n");
    let text = after(&files, "run", "signature", Some("s: String = \"\", n"));
    assert!(
        text.starts_with("refused: the function in line 7 is no lambda"),
        "{text}"
    );
}

/// The engine of Java changes the Java code, and says what the parameters are then.
#[test]
fn kotlin_code_follows_a_java_method_with_other_parameters() {
    let files = "\
//- /app/a/Main.kt
package a
class Local : Base(1) {
    override fun run(count: Int, then: Then): Int = super.run(count, then) + count
}
fun use(base: Base) {
    base.run(1) { println(it) }
    object : Base(2) { override fun run(n: Int, t: Then) = n }.run(3, { })
}
//- /app/a/Base.java
package a;
public class Base {
    public Base(int size) {}
    public int run(int n, Then then) { return n; }
}
//- /app/a/Then.java
package a;
public interface Then { void go(int n); }
";
    let follow = |name: &str, old: &[&str], new: &[(&str, Option<usize>, &str, &str)]| {
        let fixture = Fixture::with_mini_stdlib(files);
        let analysis = Analysis {
            db: fixture.database.clone(),
        };
        let file = fixture.file("/app/a/Base.java");
        let offset = fixture.vfs.contents(file).unwrap().find(name).unwrap();
        let old: Vec<_> = old.iter().map(|it| ((*it).to_owned(), false)).collect();
        let written = |text: &str| (!text.is_empty()).then(|| text.to_owned());
        let new: Vec<_> = new
            .iter()
            .map(|(name, old, ty, value)| crate::FromJava {
                name: (*name).to_owned(),
                old: *old,
                ty: written(ty),
                value: written(value),
            })
            .collect();
        let change = analysis.follow_java_signature(file, offset, &old, &new);
        match change.unwrap() {
            Ok(change) => applied(&fixture, change),
            Err(why) => why,
        }
    };
    let text = follow(
        "run",
        &["n", "then"],
        &[
            ("s", None, "String", "\"a\""),
            ("n", Some(0), "long", ""),
            ("then", Some(1), "", ""),
        ],
    );
    assert_eq!(
        text,
        "\
package a
class Local : Base(1) {
    override fun run(s: String?, count: Long, then: Then): Int = super.run(\"a\", count, then) + count
}
fun use(base: Base) {
    base.run(\"a\", 1) { println(it) }
    object : Base(2) { override fun run(s: String?, n: Long, t: Then) = n }.run(\"a\", 3, { })
}
"
    );
    let text = follow(
        "Base(int",
        &["size"],
        &[("size", Some(0), "", ""), ("wide", None, "boolean", "true")],
    );
    assert!(text.contains("class Local : Base(1, true) {"), "{text}");
    assert!(text.contains("object : Base(2, true) {"), "{text}");
    let list = [
        ("all", None, "List<String>", "null"),
        ("n", Some(0), "", ""),
        ("then", Some(1), "", ""),
    ];
    assert_eq!(
        follow("run", &["n", "then"], &list),
        "Kotlin has another word for `List<String>`"
    );
}

#[test]
fn what_would_not_compile_is_refused() {
    let files = "\
//- /app/a/Main.kt
package a
class Box(private val size: Int) {
    fun total() = size
    fun put(x: Int) = x
    fun put(x: Int, y: String) = x
}
data class Row(val id: Int)
fun use(box: Box) = box.total()
interface Shape { fun area(): Int }
val square = object : Shape { override fun area() = 1 }
fun open(x: Shape) = true
fun open(x: Box) = true
val both = open(missing())
";
    let check = |at, id, name, why: &str| {
        let after = after(files, at, id, name);
        assert!(after.contains(why), "{after}");
    };
    check("total", "inline", None, "`size`, which is private");
    let twin = Some("x, y: String = \"\"");
    check("put", "signature", twin, "line 5 has a `put`");
    let plain = Some("id, n: Int = 1");
    check("Row", "signature", plain, "write `val n: Int`");
    let unsure = "line 13 can be of another `open`";
    let other = Some("x, n: Int = 1");
    check("open", "signature", other, unsure);
    check("open", "invert", None, unsure);
    let area = "override fun area() = 1";
    check(area, "delete", None, "it overrides another");
    check(area, "signature", Some("n: Int = 1"), "it overrides");
}

/// Which refactorings are offered on the text `selected`.
fn offered(code: &str, selected: &str) -> Vec<&'static str> {
    let fixture = Fixture::with_mini_stdlib(&format!("//- /app/a/Main.kt\npackage a\n{code}"));
    let analysis = Analysis {
        db: fixture.database.clone(),
    };
    let file = fixture.file("/app/a/Main.kt");
    let text = fixture.vfs.contents(file).unwrap();
    let start = text.find(selected).unwrap();
    let range = TextRange::new(start, start + selected.len());
    let all = analysis.assists(file, range, false).unwrap();
    all.into_iter().map(|a| a.id).collect()
}

#[test]
fn only_what_a_class_may_override_is_offered() {
    let code = "\
interface Plain
interface Named { fun name(): String }
interface Both : Named
data object Only
annotation class Mark
class Usual
";
    let overrides = |class: &str| offered(code, class).contains(&"override");
    assert!(!overrides("Plain"));
    assert!(overrides("Both"));
    assert!(!overrides("Mark"));
    assert!(overrides("Usual"));
    let files = format!("//- /app/a/Main.kt\npackage a\n{code}");
    let refused = after(&files, "Only", "override", Some("equals"));
    assert!(refused.contains("no `equals`"), "{refused}");
}

#[test]
fn a_new_function_takes_an_array_as_it_was_declared() {
    let code =
        "fun f(a: Array<out String>): Int { return g(a) + 1 }\nfun g(a: Array<out String>) = 1\n";
    let text = one(code, "g(a)", "extract.function");
    assert!(text.contains("(a: Array<out String>): Int"), "{text}");
    let code = code.replace("a: Array<out String>): Int", "vararg a: String): Int");
    let text = one(&code, "g(a)", "extract.function");
    assert!(text.contains("(a: Array<out String>): Int"), "{text}");
}

#[test]
fn a_property_cant_have_the_object_of_an_extension() {
    let code = "\
class Text { val size = 1; fun each(use: () -> Int) = use() }
class Other { fun own() = 2; fun f() = own() + 1 }
fun Text.twice() = each({ size }) * 2
";
    let refused = one(code, "each({ size })", "extract.property");
    assert!(
        refused.starts_with("refused: it uses `each` of the object"),
        "{refused}"
    );
    let text = one(code, "own() + 1", "extract.property");
    assert!(text.contains("= own() + 1\n"), "{text}");
}

#[test]
fn a_property_named_as_a_word_of_the_language_isnt_inlined_when_it_changes() {
    let code = "class A {\n    private var value: Int = 1\n    fun set(new: Int) { this.value = new }\n}\n";
    assert_eq!(
        one(code, "value", "inline"),
        "refused: it is assigned again"
    );
}

#[test]
fn a_lambda_that_an_inlined_function_calls_becomes_its_code() {
    let code = "\
fun show(x: Int, text: (Int) -> String, last: () -> Int) = pass(x, { text(it) }) + last()
fun pass(x: Int, text: (Int) -> String) = x
fun use(m: String) = show(1, { m }) { 5 }
fun other(m: String) = show(1, { \"$m $it\" }, { 6 })
";
    let text = one(code, "show", "inline");
    assert!(
        text.contains("fun use(m: String) = pass(1, { m }) + 5\n"),
        "{text}"
    );
    assert!(text.contains("= pass(1, { \"$m ${it}\" }) + 6\n"), "{text}");
    let kept = "fun show(text: (Int) -> String) = text(1 + 1)\nfun use(m: String) = show { it.toString() }\n";
    let refused = one(kept, "show", "inline");
    assert!(
        refused.contains("a lambda that is called with something else"),
        "{refused}"
    );
}

#[test]
fn a_public_type_stays_written_in_a_library() {
    let offers = |words: &str, line: &str| {
        let files = format!("//- /app/a/Main.kt{words}\npackage a\n{line}\n");
        let fixture = Fixture::with_mini_stdlib(&files);
        let analysis = Analysis {
            db: fixture.database.clone(),
        };
        let start = files.find("size").unwrap() - files.find("package").unwrap();
        let range = TextRange::new(start, start + 4);
        let offered = analysis.assists(fixture.file("/app/a/Main.kt"), range, false);
        offered.unwrap().iter().any(|a| a.id == "type.remove")
    };
    let public = "class Box { public fun size(): Int = 1 }";
    assert!(offers("", public));
    assert!(!offers(" explicit-api", public));
    assert!(offers(
        " explicit-api",
        "class Box { private fun size(): Int = 1 }"
    ));
}

#[test]
fn a_property_goes_into_no_function_that_sees_or_does_something_else() {
    let code = "\
fun make(): Int = 1
class Box(size: Int, val end: Int) {
    val twice = size + size
    val made = make()
    val last = end + 1
    fun use(): Int {
        print(twice)
        print(made)
        return last
    }
}
";
    let refused = one(code, "twice", "inline");
    assert!(refused.contains("`size`, which isn't known"), "{refused}");
    let refused = one(code, "made", "inline");
    assert!(refused.contains("happen at another time"), "{refused}");
    assert!(one(code, "last", "inline").contains("return end + 1"));
}

#[test]
fn what_is_added_to_a_library_is_public_in_words() {
    let code = "\
package a
public class Box { public fun put(width: Int, height: Int): Int = width * height }
public fun use(box: Box): Int = box.put(1, 2)
";
    let of = |words: &str| {
        let files = format!("//- /app/a/Main.kt{words}\n{code}");
        after(
            &files,
            "put",
            "parameter.object",
            Some("Size(width, height)"),
        )
    };
    let added = of(" explicit-api");
    assert!(added.contains("public data class Size("), "{added}");
    assert!(!of("").contains("public data class"));
}

#[test]
fn a_list_that_gets_an_element_is_no_changed_variable() {
    let code =
        "fun f(list: MutableList<Int>) {\n    val all = list\n    all += 1\n    println(all)\n}\n";
    assert_eq!(
        one(code, "all += 1", "extract.function"),
        "fun f(list: MutableList<Int>) {\n    val all = list\n    extracted(all)\n    println(all)\n}\n\n\
         private fun extracted(all: MutableList<Int>) {\n    all += 1\n}\n"
    );
}

#[test]
fn a_new_parameter_has_a_call_as_its_value() {
    let files = "//- /app/a/Main.kt\npackage a\nfun give(): Int = 1\nval b = give()\n";
    assert_eq!(
        after(files, "give", "signature", Some("c: Int = give()")),
        "package a\nfun give(c: Int): Int = 1\nval b = give(give())\n"
    );
}

#[test]
fn an_inlined_variable_keeps_the_order_of_what_happens() {
    let start = "fun tick(n: Int): Int { println(n); return n }\n";
    let refused = |code: &str, why: &str| {
        let line = code.lines().find(|it| it.contains("val a = ")).unwrap();
        let text = one(&format!("{start}{code}"), line.trim(), "inline");
        assert!(text.contains(why), "{text}");
    };
    refused(
        "fun f(): Int {\n    val a = tick(1)\n    val b = tick(2)\n    return b - a\n}\n",
        "happen after others",
    );
    refused(
        "fun f(): Int {\n    val a = tick(1)\n    return tick(2) - a\n}\n",
        "happen after others",
    );
    refused(
        "fun f(c: Boolean): Int {\n    val a = tick(1)\n    return if (c) a else 0\n}\n",
        "not always happen",
    );
    refused(
        "class T {\n    val w: Int get() = tick(9)\n    fun f(): Int {\n        val a = w\n        return a + a\n    }\n}\n",
        "happen 2 times",
    );
    refused(
        "class T {\n    var w = 1\n    fun f(): Int {\n        val a = w\n        tick(1)\n        return a\n    }\n}\n",
        "can change",
    );
    let kept = one(
        &format!("{start}fun f(): Int {{\n    val a = tick(1)\n    return tick(a) - tick(2)\n}}\n"),
        "val a = tick(1)",
        "inline",
    );
    assert!(kept.contains("return tick(tick(1)) - tick(2)"), "{kept}");
}

#[test]
fn type_parameters_of_an_inlined_function_are_what_they_are_there() {
    let head = "\
class Bag<E>
class Box<T>(val any: Any?) {
    fun put(value: Any?) {
        val it = value as T
        val same: T? = it
    }
}
";
    let used = |use_: &str| one(&format!("{head}{use_}"), "put", "inline");
    let known = used("fun use(b: Box<Bag<String?>>) {\n    b.put(1)\n}\n");
    assert!(
        known.contains("val it = 1 as Bag<String?>\n    val same: Bag<String?>? = it"),
        "{known}"
    );
    let nullable = used("fun use(b: Box<String?>) {\n    b.put(1)\n}\n");
    assert!(
        nullable.contains("val it = 1 as String?\n    val same: String? = it"),
        "{nullable}"
    );
    let own = used("class A<T>(val b: Box<T>) {\n    fun use() {\n        b.put(1)\n    }\n}\n");
    assert!(
        own.contains("val it = 1 as T\n        val same: T? = it"),
        "{own}"
    );
    let inherited = used("class A : Box<Int>(1) {\n    fun use() {\n        put(1)\n    }\n}\n");
    assert!(inherited.contains("val it = 1 as Int\n"), "{inherited}");
    assert_eq!(
        used("class A<T> {\n    fun use(b: Box<*>, t: T) {\n        b.put(t)\n    }\n}\n"),
        "refused: the use in line 11 is where it isn't known what `T` is"
    );
    let function = "\
class Bag<E> { fun get(at: Int): E = TODO() }
inline fun <reified K, V> Bag<V>.pick(value: Any?): V {
    val it = value as K
    val first: V = get(0)
    return first
}
fun use(all: Bag<Int>) {
    val picked = all.pick<String, Int>(1)
}
";
    let explicit = one(function, "pick", "inline");
    assert!(
        explicit.contains("val it = 1 as String\n    val first: Int = all.get(0)\n"),
        "{explicit}"
    );
    let inferred = "\
class Pair2<A, B>
fun <V> show(value: V, other: Any?) {
    val it: V = value
    println(it)
}
fun use(all: Pair2<Int, String>) {
    show(all, 1)
}
";
    let inferred = one(inferred, "show", "inline");
    assert!(
        inferred.contains("val it: Pair2<Int, String> = all\n"),
        "{inferred}"
    );
}

#[test]
fn missing_members_have_the_bounds_of_their_type_parameters() {
    let files = "\
//- /app/a/Main.kt
package a
class Here : Base<Int>
//- /app/b/Base.kt
package b
class Other
interface Bag<E>
interface Base<E> {
    fun <T : Other> one(value: T): T
    fun <T : Comparable<T>, R> two(value: T): R where T : Bag<E>
}
";
    let files = files.replace(
        "class Here : Base<Int>",
        "import b.Base\nclass Here : Base<Int>",
    );
    let text = after(&files, "Here", "implement", None);
    assert!(text.contains("import b.Other"), "{text}");
    assert!(
        text.contains("override fun <T : Other> one(value: T): T {"),
        "{text}"
    );
    assert!(
        text.contains(
            "override fun <T, R> two(value: T): R where T : Comparable<T>, T : Bag<Int> {"
        ),
        "{text}"
    );
}

#[test]
fn an_inverted_member_of_java_is_inverted_where_kotlin_calls_the_one_of_java() {
    let files = "\
//- /app/a/Main.kt
package a
class Own : Op { override fun ready(): Boolean = false }
fun use(op: Op, own: Own) = if (op.ready()) 1 else if (!own.ready()) 2 else 3
//- /app/a/Op.java
package a;
public interface Op { default boolean ready() { return true; } }
";
    let fixture = Fixture::with_mini_stdlib(files);
    let analysis = Analysis {
        db: fixture.database.clone(),
    };
    let file = fixture.file("/app/a/Main.kt");
    let start = fixture.vfs.contents(file).unwrap().find("ready").unwrap();
    let range = TextRange::new(start, start + "ready".len());
    let change = analysis
        .resolve_assist(file, range, "invert", Some("busy"), true)
        .unwrap();
    let text = applied(&fixture, change.unwrap().0);
    assert!(
        text.contains("override fun busy(): Boolean = true"),
        "{text}"
    );
    assert!(
        text.contains("if (!op.busy()) 1 else if (own.busy()) 2 else 3"),
        "{text}"
    );
}

#[test]
fn a_name_that_means_something_else_in_the_other_file_keeps_a_function_where_it_is() {
    let files = "\
//- /app/p/D.kt
package p
val k = 5
//- /app/q/E.kt
package q
val k = 7
val other = 1
//- /app/a/Main.kt
package a
import p.k

fun f2() = k
fun q() = listOf(1)
fun fine() = q.other
//- /app/a/T.kt
package a
import q.k

val z = k
//- /app/q/W.kt
package q
fun listOf(s: Int) = 0
val zz = listOf(1)
";
    let fixture = Fixture::with_mini_stdlib(files);
    let analysis = Analysis {
        db: fixture.database.clone(),
    };
    let moved = |name: &str, path: &str| {
        let file = fixture.file("/app/a/Main.kt");
        let start = fixture.vfs.contents(file).unwrap().find(name).unwrap() + 4;
        let range = TextRange::new(start, start);
        let to = Some(fixture.file(path));
        let [from, path] = ["/app/a/Main.kt", path].map(std::path::Path::new);
        let change = analysis.relocated(file, range, from, path, to, false);
        change.unwrap().map(|_| ())
    };
    let refused = |name: &str, path: &str| moved(name, path).unwrap_err();
    let why = refused("fun f2", "/app/a/T.kt");
    assert!(why.starts_with("it uses `p.k`, and `k` is `q.k`"), "{why}");
    let why = refused("fun q()", "/app/q/W.kt");
    assert!(why.contains("and `listOf` is `q.listOf`"), "{why}");
    assert_eq!(moved("fun q()", "/app/a/T.kt"), Ok(()));
    assert_eq!(moved("fun fine", "/app/a/T.kt"), Ok(()));
}

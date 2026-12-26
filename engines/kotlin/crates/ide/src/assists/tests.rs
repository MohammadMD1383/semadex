//! Each test selects some code of `/app/a/Main.kt` and compares all files after the change.

use base_db::fixture::Fixture;
use syntax::TextRange;

use crate::Analysis;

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
    let offered = analysis.assists(file, range).unwrap();
    assert!(offered.iter().any(|a| a.id == id), "offered: {offered:?}");
    let change = match analysis.resolve_assist(file, range, id, name).unwrap() {
        Ok(change) => change,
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
        )
        .unwrap()
        .unwrap();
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
        )
        .unwrap()
        .unwrap();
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
    let change = analysis.relocated(file, range, from, path, to);
    let after = applied(&fixture, change.unwrap().unwrap());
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
    let offered = analysis.assists(fixture.file("/app/a/Main.kt"), TextRange::new(30, 31));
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

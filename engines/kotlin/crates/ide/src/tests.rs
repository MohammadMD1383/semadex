use base_db::fixture::Fixture;
use expect_test::{Expect, expect};
use hir::FileId;

use crate::{Analysis, DocumentSymbol};

fn analysis(fixture: &Fixture) -> Analysis {
    Analysis {
        db: fixture.database.clone(),
    }
}

/// `path:line:Name` for each definition of what's under `$0`.
fn check_definition(fixture: &str, expected: Expect) {
    let fixture = Fixture::parse(fixture);
    let (file, offset) = fixture.cursor();
    let targets = analysis(&fixture).goto_definition(file, offset).unwrap();
    let described: Vec<String> = targets
        .iter()
        .map(|target| {
            let crate::NavigationFile::Workspace(file) = target.file else {
                return format!("library:{}", target.name);
            };
            let text = fixture.vfs.contents(file).unwrap();
            let line = text[..target.focus_range.start as usize]
                .matches('\n')
                .count()
                + 1;
            format!(
                "{}:{line}:{}",
                fixture.vfs.path(file).display(),
                target.name
            )
        })
        .collect();
    expected.assert_eq(&described.join("\n"));
}

#[test]
fn definition_of_a_type_in_a_signature_skips_the_unrelated_namesake() {
    check_definition(
        r#"
//- /common/a/Money.kt module=:common
package a
class Money
//- /other/a/Money.kt module=:other
package a
class Money
//- /api/b/Use.kt module=:api deps=:common
package b
import a.Money
fun price(): Mo$0ney? = null
"#,
        expect!["/common/a/Money.kt:2:Money"],
    );
}

#[test]
fn a_class_extends_one_named_with_its_package() {
    check_definition(
        r#"
//- /app/a/b/Base.kt
package a.b
abstract class Base { fun more() = 1 }
//- /app/c/Low.kt
package c
class Low : a.b.Base() {
    fun all() = mo$0re()
}
"#,
        expect!["/app/a/b/Base.kt:2:more"],
    );
}

#[test]
fn definition_in_annotation_arguments_on_every_declaration() {
    let fixture = r#"
//- /app/a/Props.kt
package a
annotation class Enable(val value: Any)
class Props
const val PREFIX = "p"
//- /app/c/Props.kt
package c
class Props
const val PREFIX = "q"
//- /app/b/Config.kt
package b
import a.Enable
import a.Props
import a.PREFIX
@Enable(Props::class)
class Config
@Enable(PREFIX)
class Prefixed
class Holder(@param:Enable(Props::class) val x: Int) {
    @Enable(Props::class) fun method() {}
    @Enable(Props::class) val property = 1
}
@Enable(Props::class) fun top() {}
"#;
    let mut found = Vec::new();
    let cursors = [
        ("Props", 2),
        ("PREFIX", 2),
        ("Props", 3),
        ("Props", 4),
        ("Props", 5),
        ("Props", 6),
    ];
    for (word, nth) in cursors {
        let marked = Fixture::with_mini_stdlib(&mark_nth(fixture, "/app/b/Config.kt", word, nth));
        let (file, offset) = marked.cursor();
        let targets = analysis(&marked).goto_definition(file, offset).unwrap();
        let described: Vec<String> = targets
            .iter()
            .map(|target| {
                let crate::NavigationFile::Workspace(file) = target.file else {
                    return format!("library:{}", target.name);
                };
                format!("{}:{}", marked.vfs.path(file).display(), target.name)
            })
            .collect();
        found.push(format!("{word} #{nth}: {}", described.join(", ")));
    }
    expect![[r#"
        Props #2: /app/a/Props.kt:Props
        PREFIX #2: /app/a/Props.kt:PREFIX
        Props #3: /app/a/Props.kt:Props
        Props #4: /app/a/Props.kt:Props
        Props #5: /app/a/Props.kt:Props
        Props #6: /app/a/Props.kt:Props"#]]
    .assert_eq(&found.join("\n"));
}

#[test]
fn definition_of_each_segment_of_a_qualified_type_and_of_an_import() {
    let fixture = r#"
//- /app/a/b/Outer.kt
package a.b
class Outer { class Inner }
fun helper() {}
//- /app/c/Use.kt
package c
import a.b.helper
val inner: a.b.Outer.Inn$0er? = null
"#;
    check_definition(fixture, expect!["/app/a/b/Outer.kt:2:Inner"]);
    check_definition(
        &fixture
            .replace("Inn$0er", "Inner")
            .replace("a.b.Outer.Inner", "a.b.Out$0er.Inner"),
        expect!["/app/a/b/Outer.kt:2:Outer"],
    );
    check_definition(
        &fixture
            .replace("Inn$0er", "Inner")
            .replace("import a.b.helper", "import a.b.hel$0per"),
        expect!["/app/a/b/Outer.kt:3:helper"],
    );
}

#[test]
fn definition_of_a_supertype_and_of_a_declaration_name() {
    let fixture = r#"
//- /app/x/Base.kt
package x
open class Base
//- /app/x/Child.kt
package x
class Child : Ba$0se()
"#;
    check_definition(fixture, expect!["/app/x/Base.kt:2:Base"]);
    check_definition(
        &fixture
            .replace("Ba$0se()", "Base()")
            .replace("class Child", "class Chi$0ld"),
        expect!["/app/x/Child.kt:2:Child"],
    );
}

#[test]
fn document_symbols_form_a_tree() {
    let fixture = Fixture::parse(
        r#"
//- /app/x/Shapes.kt
package x
sealed interface Shape { fun area(): Double }
data class Circle(val radius: Double) : Shape {
    override fun area(): Double = radius * radius
    companion object { val UNIT = Circle(1.0) }
}
"#,
    );
    let file = fixture.file("/app/x/Shapes.kt");
    let symbols = analysis(&fixture).document_symbols(file).unwrap();
    fn render(symbols: &[DocumentSymbol], depth: usize, output: &mut String) {
        for symbol in symbols {
            let detail = symbol.detail.as_deref().unwrap_or("");
            output.push_str(&format!(
                "{}{:?} {}{detail}\n",
                "  ".repeat(depth),
                symbol.kind,
                symbol.name
            ));
            render(&symbol.children, depth + 1, output);
        }
    }
    let mut output = String::new();
    render(&symbols, 0, &mut output);
    expect![[r#"
        Interface Shape
          Method area(): Double
        Class Circle
          Field radiusDouble
          Method area(): Double
          Object Companion
            Field UNIT
    "#]]
    .assert_eq(&output);
}

#[test]
fn workspace_symbols_rank_exact_before_prefix_before_fuzzy() {
    let fixture = Fixture::parse(
        r#"
//- /app/x/A.kt
package x
class RateService
class Rate
class CurrencyRateProvider
fun rateOf() {}
"#,
    );
    let names: Vec<String> = analysis(&fixture)
        .workspace_symbols("Rate", 10, crate::LibraryReading::Now)
        .unwrap()
        .into_iter()
        .filter_map(crate::FoundSymbol::located)
        .map(|target| target.name)
        .collect();
    assert_eq!(
        names,
        vec!["Rate", "rateOf", "RateService", "CurrencyRateProvider"]
    );
}

#[test]
fn hover_shows_the_default_values_the_source_writes() {
    let fixture = Fixture::parse(
        r#"
//- /app/x/Audit.kt
package x
data class Entry(val id: Long = 0, val note: String = "a, (b)")
fun log(
    entry: Entry,
    tags: List<String> = listOf(
        "audit",
        "money",
    ),
    retries: Int = 3,
    onDone: (Entry) -> Unit = {},
    describe: (Entry) -> String = { entry -> "an entry numbered ${entry.id} with a long description" },
) {}
//- /app/x/Use.kt
package x
fun use() { log(Entry()) }
"#,
    );
    let file = fixture.file("/app/x/Use.kt");
    let text = fixture.vfs.contents(file).unwrap().clone();
    let hover_of = |name: &str| {
        let offset = text.find(name).unwrap() + 1;
        analysis(&fixture)
            .hover(file, offset)
            .unwrap()
            .unwrap()
            .markdown
    };
    // On one line each; one too long to show is `…`.
    expect![[r#"
        ```kotlin
        fun log(
            entry: Entry,
            tags: List<String> = listOf("audit", "money"),
            retries: Int = 3,
            onDone: (Entry) -> Unit = {},
            describe: (Entry) -> String = …,
        )
        ```

        ---

        in `x`"#]]
    .assert_eq(&hover_of("log("));
    expect![[r#"
        ```kotlin
        data class Entry(id: Long = 0, note: String = "a, (b)")
        ```

        ---

        in `x`"#]]
    .assert_eq(&hover_of("Entry("));
}

#[test]
fn hover_shows_signature_documentation_and_place() {
    let fixture = Fixture::parse(
        r#"
//- /app/x/Money.kt
package x
/**
 * An amount in minor units.
 * Never negative.
 */
@JvmInline
value class Money(val cents: Long) {
    fun plus(other: Money): Money = Money(cents + other.cents)
}
//- /app/x/Use.kt
package x
fun total(price: Mon$0ey): Money = price
"#,
    );
    let (file, offset) = fixture.cursor();
    let hover = analysis(&fixture).hover(file, offset).unwrap().unwrap();
    expect![[r#"
        ```kotlin
        value class Money(cents: Long)
        ```

        ---

        An amount in minor units.
        Never negative.

        ---

        in `x`"#]]
    .assert_eq(&hover.markdown);
}

#[test]
fn definition_of_names_in_bodies_follows_inference() {
    let fixture = r#"
//- /app/a/Repo.kt
package a
class Repo {
    fun find(id: Int): String = TODO()
    fun find(name: String): Int = TODO()
}
fun find(id: Int): Long = TODO()
//- /app/a/Use.kt
package a
fun use(repo: Repo) {
    val found = repo.find("x")
    found.plus(1)
}
"#;
    // The member overload taking a `String`, not the top-level `find` nor
    // the `Int` overload.
    check_definition(
        &format!(
            "{}{}",
            base_db::fixture::MINI_STDLIB,
            fixture.replace("repo.find(\"x\")", "repo.fi$0nd(\"x\")")
        ),
        expect!["/app/a/Repo.kt:4:find"],
    );
    check_definition(
        &fixture.replace("found.plus", "fou$0nd.plus"),
        expect!["/app/a/Use.kt:3:found"],
    );
    check_definition(
        &fixture.replace("repo.find", "re$0po.find"),
        expect!["/app/a/Use.kt:2:repo"],
    );
}

#[test]
fn hover_shows_a_local_with_its_type_and_a_generic_member_as_used() {
    let fixture = r#"
//- /app/a/Box.kt
package a
class Box<T>(val content: T)
//- /app/a/Use.kt
package a
fun use() {
    val box = Box("text")
    box.content
}
"#;
    let hover_at = |marked: &str| {
        let fixture = Fixture::with_mini_stdlib(marked);
        let (file, offset) = fixture.cursor();
        analysis(&fixture)
            .hover(file, offset)
            .unwrap()
            .unwrap()
            .markdown
    };
    expect![[r#"
        ```kotlin
        val box: Box<String>
        ```"#]]
    .assert_eq(&hover_at(&fixture.replace("val box", "val b$0ox")));
    expect![[r#"
        ```kotlin
        val content: T
        ```

        Type here: `String`

        ---

        in `a.Box`"#]]
    .assert_eq(&hover_at(&fixture.replace("box.content", "box.con$0tent")));
}

#[test]
fn inlay_hints_show_inferred_types_but_not_written_or_constructed_ones() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/a/Use.kt
package a
class Box<T>(val content: T)
fun use() {
    val names = listOf("a")
    val written: List<String> = names
    val box = Box(names)
    var count = names.first().length
    val (number, word) = 1 to "one"
    names.map { it }
    names.map { name -> name.length }
    names.map { name: String -> name }
}
fun lengths() = listOf("a").map { it.length }
fun written(): Int = 1
interface Shape
class Circle : Shape
class Square : Shape
fun shapes(flag: Boolean) {
    val both = listOf(Circle(), Square())
    val mixed = if (flag) listOf("a") else listOf(1)
}
"#,
    );
    let file = fixture.file("/app/a/Use.kt");
    let text = fixture.vfs.contents(file).unwrap().clone();
    let hints = analysis(&fixture).inlay_hints(file, None).unwrap();
    let rendered: Vec<String> = hints
        .iter()
        .map(|hint| {
            let name_start = text[..hint.offset as usize]
                .rfind(|char: char| !char.is_alphanumeric())
                .map_or(0, |index| index + 1);
            format!("{}{}", &text[name_start..hint.offset as usize], hint.text())
        })
        .collect();
    expect![[r#"
        names: List<String>
        count: Int
        number: Int
        word: String
        it: String
        name: String
        : List<Int>
        it: String
        both: List<Shape>
        mixed: List<*>"#]]
    .assert_eq(&rendered.join("\n"));
}

#[test]
fn each_class_name_in_an_inlay_hint_links_to_its_declaration() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/a/Use.kt
package a
class Box<T>(val content: T)
class Shape
fun use(shapes: List<Shape>) {
    val boxes = shapes.map { Box(it) }
    val first = boxes.first()
}
"#,
    );
    let file = fixture.file("/app/a/Use.kt");
    let analysis = analysis(&fixture);
    let hints = analysis.inlay_hints(file, None).unwrap();
    let rendered: Vec<String> = hints
        .iter()
        .map(|hint| {
            let parts: String = hint
                .label
                .iter()
                .map(|part| match &part.target {
                    Some(crate::HintTarget::Declaration(target)) => {
                        format!("[{}@{}]", part.text, target.name)
                    }
                    Some(crate::HintTarget::LibraryDeclaration) => {
                        format!("[{}@library]", part.text)
                    }
                    None => part.text.clone(),
                })
                .collect();
            let resolved: Vec<String> = analysis
                .resolve_inlay_hint(file, hint.offset)
                .unwrap()
                .into_iter()
                .map(|target| target.map_or("-".to_owned(), |target| target.name))
                .collect();
            format!("{parts}  resolves {}", resolved.join(" "))
        })
        .collect();
    expect![[r#"
        : [List@List]<[Box@Box]<[Shape@Shape]>>  resolves - List - Box - Shape -
        it: [Shape@Shape]  resolves - Shape
        : [Box@Box]<[Shape@Shape]>  resolves - Box - Shape -"#]]
    .assert_eq(&rendered.join("\n"));
}

/// The workspace's files after `moves` (by path, with the new stem and
/// directory package) apply: each changed file, as `path` and its text.
fn files_after_rename(fixture: &str, moves: &[(&str, &str, &str)]) -> String {
    let fixture = Fixture::with_mini_stdlib(fixture);
    let moves: Vec<crate::FileMove> = moves
        .iter()
        .map(|(path, new_stem, new_package)| {
            let old_stem = std::path::Path::new(path)
                .file_stem()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            crate::FileMove {
                file: fixture.file(path),
                old_stem,
                new_stem: (*new_stem).to_owned(),
                new_directory_package: Some(intern::Path::parse(new_package)),
                new_source_set: None,
            }
        })
        .collect();
    let change = analysis(&fixture).will_rename_files(&moves).unwrap();
    let mut rendered = Vec::new();
    for (file, edits) in change.edits {
        let mut text = fixture.vfs.contents(file).unwrap().to_string();
        for edit in edits.iter().rev() {
            text.replace_range(
                edit.range.start as usize..edit.range.end as usize,
                &edit.new_text,
            );
        }
        rendered.push(format!("{}:\n{text}", fixture.vfs.path(file).display()));
    }
    rendered.sort();
    rendered.join("\n")
}

#[test]
fn renaming_a_file_renames_the_class_it_is_named_after() {
    expect![[r#"
        /app/a/Order.kt:
        package a
        class Invoice(val total: Int)
        fun helper() = Invoice(1)

        /app/a/Use.kt:
        package a
        fun use(order: Invoice) = Invoice(order.total)
    "#]]
    .assert_eq(&files_after_rename(
        r#"
//- /app/a/Order.kt
package a
class Order(val total: Int)
fun helper() = Order(1)
//- /app/a/Use.kt
package a
fun use(order: Order) = Order(order.total)
"#,
        &[("/app/a/Order.kt", "Invoice", "a")],
    ));
}

#[test]
fn a_class_is_renamed_where_its_other_constructors_are_called() {
    expect![[r#"
        /app/a/Order.kt:
        package a
        class Invoice private constructor(val total: Int, val tax: Int) {
            constructor(total: Int) : this(total, 0)
        }

        /app/a/Use.kt:
        package a
        fun use(): Invoice = Invoice(1)
    "#]]
    .assert_eq(&files_after_rename(
        r#"
//- /app/a/Order.kt
package a
class Order private constructor(val total: Int, val tax: Int) {
    constructor(total: Int) : this(total, 0)
}
//- /app/a/Use.kt
package a
fun use(): Order = Order(1)
"#,
        &[("/app/a/Order.kt", "Invoice", "a")],
    ));
}

/// The Java file itself is the Java engine's: only the Kotlin files that
/// use it are changed here.
#[test]
fn a_moved_java_file_changes_the_kotlin_files_that_use_it() {
    expect![[r#"
        /app/a/Same.kt:
        package a

        import b.Gadget
        fun same() = Gadget(1)

        /app/c/Imported.kt:
        package c
        import b.Gadget
        fun imported(tool: Gadget) = tool
    "#]]
    .assert_eq(&files_after_rename(
        r#"
//- /app/a/Tool.java root=/app
package a;
public class Tool {
    public Tool(int size) {}
}
//- /app/a/Same.kt root=/app
package a
fun same() = Tool(1)
//- /app/c/Imported.kt root=/app
package c
import a.Tool
fun imported(tool: Tool) = tool
"#,
        &[("/app/a/Tool.java", "Gadget", "b")],
    ));
}

#[test]
fn moving_a_file_moves_its_package_and_its_uses_follow() {
    expect![[r#"
        /app/a/Order.kt:
        package b

        import a.Helper
        class Order(val helper: Helper)

        /app/a/Same.kt:
        package a

        import b.Order
        fun same() = Order(Helper())

        /app/c/Imported.kt:
        package c
        import b.Order
        fun imported(order: Order) = order

        /app/d/Qualified.kt:
        package d
        fun qualified(order: b.Order) = order

        /app/e/Star.kt:
        package e
        import a.*
        import b.Order
        fun star(order: Order) = order
    "#]]
    .assert_eq(&files_after_rename(
        r#"
//- /app/a/Order.kt root=/app
package a
class Order(val helper: Helper)
//- /app/a/Helper.kt root=/app
package a
class Helper
//- /app/a/Same.kt root=/app
package a
fun same() = Order(Helper())
//- /app/c/Imported.kt root=/app
package c
import a.Order
fun imported(order: Order) = order
//- /app/d/Qualified.kt root=/app
package d
fun qualified(order: a.Order) = order
//- /app/e/Star.kt root=/app
package e
import a.*
fun star(order: Order) = order
"#,
        &[("/app/a/Order.kt", "Order", "b")],
    ));
}

#[test]
fn a_moved_file_imports_extensions_and_classes_it_makes_and_names_itself_anew() {
    let fixture = r#"
//- /app/a/Main.kt root=/app
package a
class Reader { constructor(text: String) }
fun Reader.first(): Int = 1
//- /app/a/Tree.kt root=/app
package a
import a.Tree.Node
class Tree { class Node }
fun Tree.size(): Int = Reader("").first()
val node = Node()
//- /app/a/Use.kt root=/app
package a
fun use(tree: Tree) = tree.size()
"#;
    expect![[r#"
        /app/a/Tree.kt:
        package b
        import b.Tree.Node
        import a.Reader
        import a.first
        class Tree { class Node }
        fun Tree.size(): Int = Reader("").first()
        val node = Node()

        /app/a/Use.kt:
        package a

        import b.Tree
        import b.size
        fun use(tree: Tree) = tree.size()
    "#]]
    .assert_eq(&files_after_rename(
        fixture,
        &[("/app/a/Tree.kt", "Tree", "b")],
    ));
}

#[test]
fn files_moved_together_need_no_imports_of_each_other() {
    expect![[r#"
        /app/a/Helper.kt:
        package b
        class Helper

        /app/a/Order.kt:
        package b
        class Order(val helper: Helper)

        /app/a/Same.kt:
        package a

        import b.Helper
        import b.Order
        fun same() = Order(Helper())
    "#]]
    .assert_eq(&files_after_rename(
        r#"
//- /app/a/Order.kt root=/app
package a
class Order(val helper: Helper)
//- /app/a/Helper.kt root=/app
package a
class Helper
//- /app/a/Same.kt root=/app
package a
fun same() = Order(Helper())
"#,
        &[
            ("/app/a/Order.kt", "Order", "b"),
            ("/app/a/Helper.kt", "Helper", "b"),
        ],
    ));
}

#[test]
fn a_file_whose_package_isnt_its_directorys_keeps_it_and_a_rename_goes_with_a_move() {
    expect![[r#"
        /app/a/Order.kt:
        package b
        class Invoice

        /app/a/Same.kt:
        package a

        import b.Invoice
        fun same() = Invoice()

        /app/c/Use.kt:
        package c
        import b.Invoice
        import somewhere.else.Elsewhere
        fun use(order: Invoice, elsewhere: Elsewhere) = order
    "#]]
    .assert_eq(&files_after_rename(
        r#"
//- /app/a/Elsewhere.kt root=/app
package somewhere.else
class Elsewhere
//- /app/a/Order.kt root=/app
package a
class Order
//- /app/c/Use.kt root=/app
package c
import a.Order
import somewhere.else.Elsewhere
fun use(order: Order, elsewhere: Elsewhere) = order
//- /app/a/Same.kt root=/app
package a
fun same() = Order()
"#,
        &[
            ("/app/a/Elsewhere.kt", "Elsewhere", "b"),
            ("/app/a/Order.kt", "Invoice", "b"),
        ],
    ));
}

/// Each diagnostic of `/app/b/Use.kt` as `[check] line: message`, with the
/// first fix's edit when it has one.
fn check_diagnostics(fixture: &str, config: crate::DiagnosticsConfig, expected: Expect) {
    check_fixture_diagnostics(Fixture::with_mini_stdlib(fixture), config, expected);
}

fn check_fixture_diagnostics(fixture: Fixture, config: crate::DiagnosticsConfig, expected: Expect) {
    check_file_diagnostics("/app/b/Use.kt", fixture, config, expected);
}

fn check_file_diagnostics(
    path: &str,
    fixture: Fixture,
    config: crate::DiagnosticsConfig,
    expected: Expect,
) {
    let file = fixture.file(path);
    let text = fixture.vfs.contents(file).unwrap().clone();
    let diagnostics = analysis(&fixture).diagnostics(file, &config).unwrap();
    let rendered: Vec<String> = diagnostics
        .iter()
        .map(|diagnostic| {
            let line = text[..diagnostic.range.start as usize]
                .matches('\n')
                .count()
                + 1;
            let fix = diagnostic
                .fixes
                .first()
                .map(|fix| format!(" | {}: {:?}", fix.label, fix.edits[0].new_text))
                .unwrap_or_default();
            format!(
                "[{}] {line}: {}{fix}",
                diagnostic.check.name(),
                diagnostic.message
            )
        })
        .collect();
    expected.assert_eq(&rendered.join("\n"));
}

#[test]
fn diagnostics_for_imports_and_packages() {
    check_diagnostics(
        r#"
//- /app/a/Money.kt
package a
class Money(val amount: Long)
fun format(money: Money): String = TODO()
operator fun Money.plus(other: Money): Money = TODO()
//- /app/c/Price.kt
package c
class Price
//- /app/b/Use.kt
package b

import a.plus
import a.Money
import a.format
import x.y.Gone
import kotlin.collections.List

/** Formats with [format]. */
fun use(money: Money, gone: Gone): Price {
    println(money + money)
    return TODO()
}
"#,
        crate::DiagnosticsConfig::default(),
        expect![[r#"
            [unresolved-reference] 6: Unresolved import: `x.y.Gone` is in no source or dependency (generated by a build that hasn't run?)
            [unused-import] 7: Unused import `List` | Remove the unused import: ""
            [unused-parameter] 10: Parameter `gone` is never used
            [missing-import] 10: `Price` isn't imported: `import c.Price` | Import `c.Price`: "import c.Price\n""#]],
    );
}

#[test]
fn findings_are_reported_in_the_projects_own_sources_only() {
    // The same mistakes in each file: an unused import, a missing return.
    // Only the project's own source is judged in full; generated code and a
    // library's file aren't the user's to fix, and a file outside every
    // source root has no classpath to judge it against, so it's only read
    // as Kotlin.
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/b/Use.kt
package b
import kotlin.collections.List
fun count(): Int { }
//- /build/generated/b/Client.kt
package b
import kotlin.collections.List
fun client(): Int { }
//- /library/b/Decompiled.kt role=library
package b
import kotlin.collections.List
fun decompiled(): Int { }
//- /samples/b/Stray.kt role=outside
package b
import kotlin.collections.List
fun stray(): Int { }
fun broken( {
"#,
    );
    let analysis = analysis(&fixture);
    let config = crate::DiagnosticsConfig::default();
    let rendered: Vec<String> = [
        "/app/b/Use.kt",
        "/build/generated/b/Client.kt",
        "/library/b/Decompiled.kt",
        "/samples/b/Stray.kt",
    ]
    .into_iter()
    .map(|path| {
        let checks: Vec<&str> = analysis
            .diagnostics(fixture.file(path), &config)
            .unwrap()
            .iter()
            .map(|diagnostic| diagnostic.check.name())
            .collect();
        format!("{path}: [{}]", checks.join(", "))
    })
    .collect();
    expect![[r#"
        /app/b/Use.kt: [unused-import, missing-return]
        /build/generated/b/Client.kt: []
        /library/b/Decompiled.kt: []
        /samples/b/Stray.kt: [syntax]"#]]
    .assert_eq(&rendered.join("\n"));
}

#[test]
fn calls_into_java_classes_lombok_adds_members_to_are_not_judged() {
    // Lombok writes constructors, accessors and builders while javac runs:
    // Kotlin compiled against them (another module, or the kotlin-lombok
    // plugin) sees members the Java source doesn't, and `@Builder` adds a
    // nested class too. The classes without a Lombok annotation — `Plain`,
    // with a same-named `Data` from elsewhere, and the nested class of an
    // annotated one, named by its import — are still judged.
    check_diagnostics(
        r#"
//- /app/a/Person.java
package a;
import lombok.AllArgsConstructor;
import lombok.Builder;
@Builder
@AllArgsConstructor
public class Person {
    private String name;
    public static class Address { }
}
//- /app/a/Account.java
package a;
import lombok.*;
public class Account {
    @Getter private String owner;
}
//- /app/a/Order.java
package a;
@lombok.RequiredArgsConstructor
public class Order { private final long id; }
//- /app/a/Plain.java
package a;
import org.example.Data;
@Data
public class Plain { private String name; }
//- /app/b/Use.kt
package b

import a.Account
import a.Order
import a.Person
import a.Person.Address
import a.Plain

fun use(account: Account) {
    Person("Ann")
    Person.builder()
    account.getOwner()
    Order(1L)
    Plain("Bob")
    Address("Main Street")
    Person.Address("Main Street")
    account.close()
}
"#,
        crate::DiagnosticsConfig {
            experimental: true,
            ..crate::DiagnosticsConfig::default()
        },
        expect![[r#"
            [argument-mismatch] 14: No `Plain` takes these arguments
            [argument-mismatch] 15: No `Address` takes these arguments"#]],
    );
}

#[test]
fn a_call_no_member_fits_may_be_an_imports_or_a_librarys() {
    // Kotlin goes on past a member that doesn't take the arguments, to the
    // imports and the libraries: `clearMocks(first, second)` inside a
    // `clearMocks()` member calls MockK's. When the import doesn't resolve,
    // or the libraries aren't all known (a model guessed from the directory
    // layout, while the build's is exported), the call isn't judged. A
    // member call nothing else could take, or an import that resolves to
    // a function that doesn't fit either, still is.
    check_diagnostics(
        r#"
//- /app/a/Helpers.kt
package a
fun reset(first: Any) {}
//- /app/b/Use.kt
package b

import io.mockk.clearMocks
import a.reset

class Cleaner(val first: Any, val second: Any) {
    fun clearMocks() {
        clearMocks(first, second)
    }
    fun reset() {
        reset(first, second)
    }
    fun close() {
        close(first)
    }
}
"#,
        crate::DiagnosticsConfig::default(),
        expect![[r#"
            [unresolved-reference] 3: Unresolved import: `io.mockk.clearMocks` is in no source or dependency (generated by a build that hasn't run?)
            [argument-mismatch] 11: None of the 2 `reset` overloads takes these arguments
            [argument-mismatch] 14: No `close` takes these arguments"#]],
    );
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/c/Partial.kt module=:partial classpath=partial
package c
class Cleaner(val first: Any) {
    fun clearMocks() {
        clearMocks(first, first)
    }
}
"#,
    );
    let file = fixture.file("/app/c/Partial.kt");
    let diagnostics = analysis(&fixture)
        .diagnostics(file, &crate::DiagnosticsConfig::default())
        .unwrap();
    assert_eq!(diagnostics, Vec::new());
}

#[test]
fn what_an_unknown_function_asserts_may_have_cast() {
    // Without the standard library (a model guessed from the directory
    // layout) `check` resolves to nothing: its contract may smart-cast
    // `converter`, so returning it isn't judged. A function that resolves
    // and has no contract casts nothing, and nothing asserted casts nothing.
    check_fixture_diagnostics(
        Fixture::parse(
            r#"
//- /app/b/Use.kt
package b

interface Converter
class FixedSize : Converter

fun verified(condition: Boolean) {}

fun checked(converter: Converter): FixedSize {
    check(converter is FixedSize) { "fixed size only" }
    return converter
}

fun verifiedOnly(converter: Converter): FixedSize {
    verified(converter is FixedSize)
    return converter
}

fun unchecked(converter: Converter): FixedSize {
    return converter
}
"#,
        ),
        crate::DiagnosticsConfig::default(),
        expect![[r#"
            [return-type-mismatch] 15: Return type mismatch: expected `FixedSize`, actual `Converter`
            [return-type-mismatch] 19: Return type mismatch: expected `FixedSize`, actual `Converter`"#]],
    );
}

#[test]
fn null_checks_on_values_that_cannot_be_null() {
    check_diagnostics(
        r#"
//- /app/a/Clock.java
package a;
public class Clock {
    public String zone() { return null; }
    public <T> T same(T value) { return value; }
}
//- /app/b/Use.kt lang=2.3
package b
import a.Clock
class Account(val owner: String, val nickname: String?)
fun <T> pick(value: T): T = value
fun use(account: Account, clock: Clock, maybe: String?, items: List<String?>) {
    account.owner!!.length
    account.owner?.length
    val name = account.owner ?: "anonymous"
    if (account.owner == null) return
    if (null != name) println(name)
    account.nickname!!.length
    account.nickname?.length ?: 0
    if (account.nickname != null) println(account.nickname)
    clock.zone()!!.length
    clock.zone()?.length ?: 0
    clock.same(account.owner)!!.length
    clock.zone().let { zone -> zone!!.length }
    pick(maybe)!!.length
    items.first()!!.length
    if (maybe != null) {
        maybe!!.length
        maybe?.length
    }
    (account.owner)!!
    val fallback = account.owner
    val picked = safeCall(fallback) { account.nickname } ?: fallback
    val early = run {
        if (maybe == null) return@run null
        account.owner
    } ?: fallback
    println(picked + early)
    maybe.let { value -> if (value == null) println("none") }
    maybe?.let { value -> value!!.length }
    val (left, right) = maybe to account.owner
    if (left == null || right == null) println("none")
    val polled = try { clock.zone() } catch (failure: Exception) { return }
    if (polled == null) println("none")
    val recovered = attempt { account.nickname }.orElse { account.owner }
    if (recovered == null) println("none")
    val required = maybe ?: fail()
    required!!.length
    var cookie: String? = null
    fun String.cookie() {
        cookie?.length
    }
    cookie = "set"
    val holder: Tags? = null
    holder?.tags[0]?.length
}
class Tags(val tags: List<String>)
fun fail(): Nothing = TODO()
class Outcome<out T>
fun <T> attempt(block: () -> T): Outcome<T> = TODO()
fun <R, T : R> Outcome<T>.orElse(onFailure: () -> R): R = TODO()
fun <T> safeCall(default: T, call: () -> T): T = call()
fun <R> run(block: () -> R): R = block()
"#,
        new_warnings(),
        expect![[r#"
            [unnecessary-not-null-assertion] 6: Unnecessary non-null assertion (`!!`) on a value of non-null type `String` | Remove `!!`: ""
            [unnecessary-safe-call] 7: Unnecessary safe call on a receiver of non-null type `String` | Replace `?.` with `.`: "."
            [useless-elvis] 8: Elvis operator (`?:`) always returns the left operand of non-null type `String` | Remove the elvis operator: ""
            [senseless-comparison] 9: Condition `account.owner == null` is always `false`: `String` isn't nullable
            [senseless-comparison] 10: Condition `null != name` is always `true`: `String` isn't nullable
            [unnecessary-safe-call] 12: Unnecessary safe call on a receiver of non-null type `String` | Replace `?.` with `.`: "."
            [senseless-comparison] 13: Condition `account.nickname != null` is always `true`: `String` isn't nullable
            [unnecessary-not-null-assertion] 21: Unnecessary non-null assertion (`!!`) on a value of non-null type `String` | Remove `!!`: ""
            [unnecessary-safe-call] 22: Unnecessary safe call on a receiver of non-null type `String` | Replace `?.` with `.`: "."
            [unnecessary-not-null-assertion] 24: Unnecessary non-null assertion (`!!`) on a value of non-null type `String` | Remove `!!`: ""
            [unnecessary-not-null-assertion] 33: Unnecessary non-null assertion (`!!`) on a value of non-null type `String` | Remove `!!`: ""
            [senseless-comparison] 35: Condition `right == null` is always `false`: `String` isn't nullable
            [unnecessary-not-null-assertion] 41: Unnecessary non-null assertion (`!!`) on a value of non-null type `String` | Remove `!!`: """#]],
    );
}

#[test]
fn before_kotlin_2_3_only_comparisons_are_reported() {
    // `!!`, `?.` and `?:` on a value that can't be null are the compiler's
    // data-flow warnings, which it reports from 2.3 on; a comparison with
    // `null` it reports always, after smart casts too.
    let fixture = |version: &str| {
        format!(
            r#"
//- /app/b/Use.kt lang={version}
package b
fun use(name: String, maybe: String?) {{
    name!!.length
    name?.length
    val other = name ?: ""
    if (name == null) return
    if (maybe != null) {{
        if (maybe == null) println(other)
    }}
}}
"#
        )
    };
    check_diagnostics(
        &fixture("2.2"),
        new_warnings(),
        expect![[r#"
            [senseless-comparison] 6: Condition `name == null` is always `false`: `String` isn't nullable
            [senseless-comparison] 8: Condition `maybe == null` is always `false`: `String` isn't nullable"#]],
    );
    check_diagnostics(
        &fixture("2.3"),
        new_warnings(),
        expect![[r#"
            [unnecessary-not-null-assertion] 3: Unnecessary non-null assertion (`!!`) on a value of non-null type `String` | Remove `!!`: ""
            [unnecessary-safe-call] 4: Unnecessary safe call on a receiver of non-null type `String` | Replace `?.` with `.`: "."
            [useless-elvis] 5: Elvis operator (`?:`) always returns the left operand of non-null type `String` | Remove the elvis operator: ""
            [senseless-comparison] 6: Condition `name == null` is always `false`: `String` isn't nullable
            [senseless-comparison] 8: Condition `maybe == null` is always `false`: `String` isn't nullable"#]],
    );
}

#[test]
fn uses_of_deprecated_declarations() {
    check_diagnostics(
        r#"
//- /app/a/Legacy.java
package a;
public class Legacy {
    @Deprecated public void stop() {}
    /** @deprecated use {@link #name()} */
    public String getTitle() { return ""; }
    public String name() { return ""; }
}
//- /app/a/Api.kt
package a
@Deprecated("Use Fresh", ReplaceWith("Fresh"))
class Old
class Fresh
@Deprecated("Gone", level = DeprecationLevel.ERROR)
fun removed() {}
@Deprecated("Use format(Int)")
fun format(text: String) = text
fun format(number: Int) = number.toString()
@Deprecated("Use Fresh")
typealias OldAlias = Fresh
open class Base {
    @Deprecated("Use run") open fun start() {}
    open fun run() {}
}
class Derived : Base() {
    override fun start() {}
}
open class JavaBase : Legacy() {
    override fun stop() {}
}
class Settings(@Deprecated("Use size") var count: Int = 0, val size: Int = 0)
class Span(val weight: Int) {
    @Deprecated("Old", level = DeprecationLevel.HIDDEN)
    constructor(weight: Int, style: String) : this(weight)
}
//- /app/b/Use.kt
package b
import a.Old
import a.format
import a.Derived
import a.JavaBase
import a.Legacy
import a.OldAlias
import a.Settings
import a.Span
import a.removed
fun use(legacy: Legacy, derived: Derived, old: Old): OldAlias? {
    legacy.stop()
    legacy.title
    legacy.name()
    derived.start()
    JavaBase().stop()
    Old()
    format("x")
    format(1)
    removed()
    val settings = Settings(count = 1)
    settings.count = 2
    println(settings.count)
    Span(1)
    return null
}
@Suppress("DEPRECATION")
fun quiet(legacy: Legacy) = legacy.stop()
class Quiet {
    @Suppress("DEPRECATION_ERROR")
    val gone: Unit
        get() = removed()
}
"#,
        crate::DiagnosticsConfig {
            only: vec![crate::Check::Deprecation, crate::Check::DeprecationError],
            ..crate::DiagnosticsConfig::default()
        },
        expect![[r#"
            [deprecation] 2: `Old` is deprecated. Use Fresh. Replace with `Fresh`.
            [deprecation] 7: `OldAlias` is deprecated. Use Fresh.
            [deprecation] 11: `Old` is deprecated. Use Fresh. Replace with `Fresh`.
            [deprecation] 11: `OldAlias` is deprecated. Use Fresh.
            [deprecation] 12: `stop` is deprecated.
            [deprecation] 13: `getTitle` is deprecated.
            [deprecation] 15: `start` is deprecated. Use run.
            [deprecation] 17: `Old` is deprecated. Use Fresh. Replace with `Fresh`.
            [deprecation-error] 20: `removed` is deprecated. Gone.
            [deprecation] 23: `count` is deprecated. Use size."#]],
    );
}

#[test]
fn a_jdk_deprecation_counts_only_for_the_release_the_build_declares() {
    // A ct.sym of one class: `L/java.base/demo/Clock.sig`, compiled by javac.
    let directory = std::env::temp_dir().join(format!("ka-jdk-deprecation-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    let sources = directory.join("sources/demo");
    std::fs::create_dir_all(&sources).unwrap();
    std::fs::write(
        sources.join("Clock.java"),
        "package demo; public class Clock { @Deprecated public void tick() {} public void tock() {} }",
    )
    .unwrap();
    let classes = directory.join("classes");
    let compiled = std::process::Command::new("javac")
        .arg("-d")
        .arg(&classes)
        .arg(sources.join("Clock.java"))
        .status();
    if !compiled.is_ok_and(|status| status.success()) {
        eprintln!("skipped: javac unavailable");
        return;
    }
    let symbols = directory.join("symbols/L/java.base/demo");
    std::fs::create_dir_all(&symbols).unwrap();
    std::fs::copy(classes.join("demo/Clock.class"), symbols.join("Clock.sig")).unwrap();
    let archive = directory.join("ct.sym");
    let zipped = std::process::Command::new("jar")
        .arg("cfM")
        .arg(&archive)
        .arg("-C")
        .arg(directory.join("symbols"))
        .arg("L")
        .status();
    if !zipped.is_ok_and(|status| status.success()) {
        eprintln!("skipped: jar unavailable");
        return;
    }
    let fixture = r#"
//- /app/b/Use.kt
package b
import demo.Clock
fun use(clock: Clock) {
    clock.tick()
    clock.tock()
}
"#;
    let diagnostics = |known: base_db::JdkRelease| {
        let mut marked = Fixture::with_mini_stdlib(fixture);
        let jdk = base_db::LibrarySource {
            archive: archive.clone(),
            kind: base_db::ArchiveKind::JdkSymbols {
                release: 'L',
                known,
            },
            sources: None,
        };
        let indexed = hir::index_library(&jdk).unwrap();
        // The JDK only, no classpath for any source set.
        marked
            .database
            .set_libraries(vec![(jdk, indexed)], Vec::new(), Some(0));
        let file = marked.file("/app/b/Use.kt");
        let config = crate::DiagnosticsConfig {
            only: vec![crate::Check::Deprecation],
            ..crate::DiagnosticsConfig::default()
        };
        analysis(&marked)
            .diagnostics(file, &config)
            .unwrap()
            .iter()
            .map(|diagnostic| diagnostic.message.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        diagnostics(base_db::JdkRelease::Declared),
        vec!["`tick` is deprecated."]
    );
    assert!(diagnostics(base_db::JdkRelease::RunningJdk).is_empty());
    std::fs::remove_dir_all(&directory).unwrap();
}

/// A runtime image as JDKs have them in `lib/modules`: `java.base`, that exports `demo` only.
#[test]
fn the_jdks_own_release_is_in_its_image_and_older_ones_beside_it() {
    let home = std::env::temp_dir().join(format!("ka-jdk-image-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let java = |arguments: &[&std::ffi::OsStr]| {
        let run = std::process::Command::new(arguments[0])
            .args(&arguments[1..])
            .output();
        run.is_ok_and(|output| output.status.success())
    };
    let compile = |name: &str, extra: &str| {
        let sources = home.join(name);
        std::fs::create_dir_all(sources.join("java/util/demo")).unwrap();
        let file = sources.join("java/util/demo/Clock.java");
        let text = format!(
            "package java.util.demo; public class Clock {{ public void tick() {{}} \
             public void at(int hour) {{}} public static void stop() {{}} {extra} }}"
        );
        std::fs::write(&file, text).unwrap();
        let module = "--patch-module=java.base=".to_owned() + sources.to_str().unwrap();
        java(&[
            "javac".as_ref(),
            module.as_ref(),
            "-d".as_ref(),
            home.join(name).as_ref(),
            file.as_ref(),
        ])
    };
    let newer = "public void tock() {} public void at(String time) {} public static void go() {}";
    if !compile("old", "") || !compile("new", newer) {
        eprintln!("skipped: javac unavailable");
        return;
    }
    let read = |name: &str, class: &str| {
        std::fs::read(home.join(name).join("java/util/demo").join(class)).unwrap()
    };
    let lib = home.join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    let symbols = home.join("symbols");
    let directory = symbols.join("89/java.base/java/util/demo");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("Clock.sig"), read("old", "Clock.class")).unwrap();
    let zipped = java(&[
        "jar".as_ref(),
        "cfM".as_ref(),
        lib.join("ct.sym").as_ref(),
        "-C".as_ref(),
        symbols.as_ref(),
        "89".as_ref(),
    ]);
    assert!(zipped);
    std::fs::write(
        lib.join("modules"),
        image_of(&[
            ("java/util/demo", "Clock", &read("new", "Clock.class")),
            ("jdk/hidden", "Clock", &read("new", "Clock.class")),
            ("", "module-info", &module_exporting("java/util/demo")),
        ]),
    )
    .unwrap();
    let unresolved = |release: &str| {
        let mut marked = Fixture::with_mini_stdlib(&format!(
            r#"
//- /app/b/Use.kt jdk={release}
package b
import java.util.demo.Clock
fun use(clock: Clock) {{
    clock.tick()
    clock.tock()
    clock.at(1)
    Clock.stop()
    Clock.go()
}}
"#
        ));
        let jdk = base_db::LibrarySource {
            archive: lib.join("modules"),
            kind: base_db::ArchiveKind::JdkSymbols {
                release: 'L',
                known: base_db::JdkRelease::RunningJdk,
            },
            sources: None,
        };
        let indexed = hir::index_library(&jdk).unwrap();
        assert_eq!(indexed.packages.len(), 1, "only what is exported");
        marked
            .database
            .set_libraries(vec![(jdk, indexed)], Vec::new(), Some(0));
        let file = marked.file("/app/b/Use.kt");
        let config = crate::DiagnosticsConfig {
            only: vec![crate::Check::UnresolvedReference],
            ..crate::DiagnosticsConfig::default()
        };
        let found = analysis(&marked).diagnostics(file, &config).unwrap();
        let found = found.iter().map(|diagnostic| diagnostic.message.clone());
        found.collect::<Vec<_>>()
    };
    assert_eq!(unresolved("21"), Vec::<String>::new());
    assert_eq!(
        unresolved("8"),
        vec![
            "Unresolved reference `tock`, did you mean `tick`?",
            "Unresolved reference `go`"
        ]
    );
    std::fs::remove_dir_all(&home).unwrap();
}

/// A `module-info.class` of a module that exports one package.
fn module_exporting(package: &str) -> Vec<u8> {
    let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 65, 0, 8];
    let mut text = |tag_of: Option<u8>, name: &str, index: u8| {
        out.push(1);
        out.extend_from_slice(&(name.len() as u16).to_be_bytes());
        out.extend_from_slice(name.as_bytes());
        if let Some(tag) = tag_of {
            out.extend_from_slice(&[tag, 0, index]);
        }
    };
    text(Some(7), "module-info", 1);
    text(Some(19), "java.base", 3);
    text(Some(20), package, 5);
    text(None, "Module", 0);
    // Flags, name, superclass, no interfaces, fields and methods; one attribute.
    out.extend_from_slice(&[0x80, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let module = [
        0, 4, 0, 0, 0, 0, // name, flags, version
        0, 0, // requires
        0, 1, 0, 6, 0, 0, 0, 0, // exports
        0, 0, 0, 0, 0, 0, // opens, uses, provides
    ];
    out.extend_from_slice(&[0, 7, 0, 0, 0, module.len() as u8]);
    out.extend_from_slice(&module);
    out
}

/// A runtime image with these classes (package, name, bytes) of `java.base`.
fn image_of(classes: &[(&str, &str, &[u8])]) -> Vec<u8> {
    let mut strings = b"\0java.base\0class\0".to_vec();
    let (mut offsets, mut attributes, mut data) = (Vec::new(), vec![0u8], Vec::new());
    for (package, name, bytes) in classes {
        offsets.push(attributes.len() as u32);
        let mut value = |kind: u8, value: usize| {
            attributes.push((kind << 3) | 3);
            attributes.extend_from_slice(&(value as u32).to_be_bytes());
        };
        value(1, 1);
        value(4, 11);
        value(2, strings.len());
        strings.extend_from_slice(package.as_bytes());
        strings.push(0);
        value(3, strings.len());
        strings.extend_from_slice(name.as_bytes());
        strings.push(0);
        value(5, data.len());
        value(7, bytes.len());
        attributes.push(0);
        data.extend_from_slice(bytes);
    }
    let count = classes.len() as u32;
    let header = [
        0xCAFE_DADA,
        1,
        0,
        count,
        count,
        attributes.len() as u32,
        strings.len() as u32,
    ];
    let mut out = Vec::new();
    let numbers = header
        .iter()
        .chain(classes.iter().map(|_| &0))
        .chain(&offsets);
    numbers.for_each(|number| out.extend_from_slice(&number.to_le_bytes()));
    out.extend_from_slice(&attributes);
    out.extend_from_slice(&strings);
    out.extend_from_slice(&data);
    out
}

#[test]
fn deprecated_since_kotlin_follows_the_api_version_and_werror_makes_warnings_errors() {
    let Some(jar) = newest_cached_stdlib() else {
        eprintln!("skipped: no kotlin-stdlib in the Gradle cache");
        return;
    };
    // `Iterable.sumBy`: `@DeprecatedSinceKotlin(warningSince = "1.5")`.
    let diagnostics = |header: &str| {
        let text = format!(
            "\n//- /app/b/Use.kt lang=2.3 {header}\npackage b\nfun total(numbers: List<Int>, name: String) = numbers.sumBy {{ it }} + name?.length!!\n"
        );
        let mut fixture = Fixture::parse(&text);
        let source = base_db::LibrarySource {
            archive: jar.clone(),
            kind: base_db::ArchiveKind::Jar,
            sources: None,
        };
        let indexed = hir::index_library(&source).unwrap();
        fixture
            .database
            .set_libraries(vec![(source, indexed)], vec![vec![0]], None);
        let file = fixture.file("/app/b/Use.kt");
        let config = crate::DiagnosticsConfig {
            only: vec![crate::Check::Deprecation, crate::Check::UnnecessarySafeCall],
            ..crate::DiagnosticsConfig::default()
        };
        analysis(&fixture)
            .diagnostics(file, &config)
            .unwrap()
            .iter()
            .map(|diagnostic| format!("{:?} {:?}", diagnostic.check, diagnostic.severity))
            .collect::<Vec<_>>()
            .join(", ")
    };
    // Before 1.5 it isn't deprecated; from it on, it is; unknown, nothing.
    assert_eq!(diagnostics("api=1.4"), "UnnecessarySafeCall Lint");
    assert_eq!(
        diagnostics("api=2.0"),
        "Deprecation Lint, UnnecessarySafeCall Lint"
    );
    assert_eq!(diagnostics(""), "UnnecessarySafeCall Lint");
    // With warnings as errors, both are errors.
    assert_eq!(
        diagnostics("api=2.0 werror"),
        "Deprecation Error, UnnecessarySafeCall Error"
    );
}

#[test]
fn a_library_class_in_an_inlay_hint_is_linked_when_resolved() {
    let Some(jar) = newest_cached_stdlib() else {
        eprintln!("skipped: no kotlin-stdlib in the Gradle cache");
        return;
    };
    let mut fixture = Fixture::parse(
        "\n//- /app/b/Use.kt\npackage b\nfun use() {\n    val names = listOf(\"a\")\n}\n",
    );
    let source = base_db::LibrarySource {
        archive: jar.clone(),
        kind: base_db::ArchiveKind::Jar,
        sources: None,
    };
    let indexed = hir::index_library(&source).unwrap();
    fixture
        .database
        .set_libraries(vec![(source, indexed)], vec![vec![0]], None);
    let file = fixture.file("/app/b/Use.kt");
    let hints = analysis(&fixture).inlay_hints(file, None).unwrap();
    let [hint] = &hints[..] else {
        panic!("one hint: {hints:?}");
    };
    let library_parts: Vec<&str> = hint
        .label
        .iter()
        .filter(|part| part.target == Some(crate::HintTarget::LibraryDeclaration))
        .map(|part| part.text.as_str())
        .collect();
    assert_eq!(library_parts, ["List", "String"]);
    // Without a sources archive, the declarations rendered from the class
    // files are the targets.
    let resolved = analysis(&fixture)
        .resolve_inlay_hint(file, hint.offset)
        .unwrap();
    assert_eq!(resolved.len(), hint.label.len());
}

#[test]
fn definition_into_a_library_without_sources_opens_its_declarations_rendered() {
    let Some(jar) = newest_cached_stdlib() else {
        eprintln!("skipped: no kotlin-stdlib in the Gradle cache");
        return;
    };
    let text = "package b\nfun use() = Pair(1, \"one\").first\n";
    let mut fixture = Fixture::parse(&format!("\n//- /app/b/Use.kt\n{text}"));
    let source = base_db::LibrarySource {
        archive: jar,
        kind: base_db::ArchiveKind::Jar,
        sources: None,
    };
    let indexed = hir::index_library(&source).unwrap();
    fixture
        .database
        .set_libraries(vec![(source, indexed)], vec![vec![0]], None);
    let file = fixture.file("/app/b/Use.kt");
    let analysis = analysis(&fixture);
    let target_at = |needle: &str| {
        let offset = text.find(needle).unwrap() + 1;
        let targets = analysis.goto_definition(file, offset).unwrap();
        let [target] = &targets[..] else {
            panic!("one target for {needle}: {targets:?}");
        };
        target.clone()
    };
    // A call lands on the constructor called: the class files don't say
    // which is primary, so it's a `constructor` of its own.
    for (needle, name) in [("Pair(", "constructor"), ("first", "first")] {
        let target = target_at(needle);
        let crate::NavigationFile::Library {
            entry,
            text: rendered,
            origin,
            ..
        } = &target.file
        else {
            panic!("a library target: {target:?}");
        };
        assert_eq!(entry, "decompiled/kotlin/Tuples.kt");
        assert_eq!(
            *origin,
            hir::SourceOrigin::Decompiled(hir::MissingSources::NoArchive)
        );
        let focused = &rendered[target.focus_range.start as usize..target.focus_range.end as usize];
        assert_eq!(focused, name);
    }
    // Hover reads nothing from the rendered text: no documentation to find.
    let hover = analysis
        .hover(file, text.find("Pair(").unwrap() + 1)
        .unwrap()
        .unwrap();
    assert!(!hover.markdown.contains("Decompiled"), "{}", hover.markdown);
}

/// The newest `kotlin-stdlib` JAR in the Gradle cache.
fn newest_cached_stdlib() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let root = std::path::Path::new(&home)
        .join(".gradle/caches/modules-2/files-2.1/org.jetbrains.kotlin/kotlin-stdlib");
    let mut jars: Vec<std::path::PathBuf> = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .flat_map(|version| {
            std::fs::read_dir(version.path())
                .into_iter()
                .flatten()
                .flatten()
        })
        .flat_map(|hash| {
            std::fs::read_dir(hash.path())
                .into_iter()
                .flatten()
                .flatten()
        })
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            name.ends_with(".jar")
                && !name.ends_with("-sources.jar")
                && !name.ends_with("-javadoc.jar")
        })
        .collect();
    jars.sort();
    jars.pop()
}

#[test]
fn casts_and_type_checks_whose_outcome_is_known() {
    let config = || crate::DiagnosticsConfig {
        only: vec![
            crate::Check::UselessCast,
            crate::Check::CastNeverSucceeds,
            crate::Check::UncheckedCast,
            crate::Check::UselessIsCheck,
        ],
        ..crate::DiagnosticsConfig::default()
    };
    check_diagnostics(
        r#"
//- /app/b/Use.kt lang=2.3
package b
open class Animal
class Dog : Animal()
class Car
interface Pet
annotation class Component
@Component class Service
fun casts(animal: Animal, dog: Dog, any: Any, text: String?, list: List<String>, car: Car, pet: Pet, service: Service) {
    dog as Dog
    text as? String
    animal as Pet
    animal as Dog
    dog as Car
    car as Pet
    pet as Car
    service as Pet
    any as List<String>
    any as List<*>
    list as MutableList<String>
    1 as Any
}
fun <T> generic(value: Any?, own: T?, plain: T) {
    value as T
    own as T
    plain as T?
}
fun <T : Any> bounded(own: T?) = own as T
inline fun <reified R> reified(value: Any) = value as R
fun checks(dog: Dog, animal: Animal, text: String?) {
    if (dog is Animal) {}
    if (dog !is Animal) {}
    if (animal is Dog) {}
    if (text is String) {}
    if (text is String?) {}
    when (dog) {
        is Animal -> 1
        else -> 2
    }
    when (animal) {
        is Dog -> 1
        is Animal -> 2
    }
}
"#,
        config(),
        expect![[r#"
            [useless-cast] 9: No cast needed | Remove the cast: ""
            [useless-cast] 10: No cast needed | Remove the cast: ""
            [cast-never-succeeds] 13: This cast can never succeed
            [cast-never-succeeds] 14: This cast can never succeed
            [cast-never-succeeds] 15: This cast can never succeed
            [unchecked-cast] 17: Unchecked cast of `Any` to `List<String>`
            [unchecked-cast] 23: Unchecked cast of `Any?` to `T`
            [unchecked-cast] 24: Unchecked cast of `T?` to `T`
            [useless-is-check] 30: Check for instance is always `true`
            [useless-is-check] 31: Check for instance is always `false`
            [useless-is-check] 34: Check for instance is always `true`
            [useless-is-check] 36: Check for instance is always `true`"#]],
    );
    // Before Kotlin 2.3 the compiler doesn't report useless casts or casts
    // that never succeed.
    check_diagnostics(
        r#"
//- /app/b/Use.kt lang=2.2
package b
class Dog
class Car
fun casts(dog: Dog) {
    dog as Dog
    dog as Car
}
"#,
        config(),
        expect![[r#""#]],
    );
}

#[test]
fn when_branches_needless_or_twice() {
    let config = || crate::DiagnosticsConfig {
        only: vec![
            crate::Check::RedundantElseInWhen,
            crate::Check::DuplicateBranchCondition,
        ],
        ..crate::DiagnosticsConfig::default()
    };
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b
enum class Side { BUY, SELL }
sealed interface Shape
class Circle : Shape
object Square : Shape
open class Animal
class Dog : Animal()
fun whens(side: Side, shape: Shape, code: Int, animal: Animal, nullable: Side?, other: Side?, flag: Boolean) {
    when (side) {
        Side.BUY -> 1
        Side.SELL -> 2
        else -> 3
    }
    when (shape) { is Circle -> 1; Square -> 2; else -> 3 }
    when (code) { 1 -> "a"; 2 -> "b"; 1 -> "c"; else -> "d" }
    when (side) { Side.BUY -> 1; Side.BUY -> 2; else -> 3 }
    when (animal) { is Dog -> 1; is  Dog -> 2; !is Dog -> 3; else -> 4 }
    when (nullable) { Side.BUY -> 1; Side.SELL -> 2; else -> 3 }
    when (other) { Side.BUY -> 1; Side.SELL -> 2; null -> 3; else -> 4 }
    when (side) { Side.BUY if flag -> 1; Side.SELL -> 2; else -> 3 }
    when (side) { Side.BUY if flag -> 1; Side.BUY -> 2; else -> 3 }
    when (code) { "$code".length -> 1; "$code".length -> 2; else -> 3 }
    when (flag) { true -> 1; false -> 2; else -> 3 }
}
"#,
        config(),
        expect![[r#"
            [redundant-else-in-when] 12: `when` is exhaustive so `else` is redundant here | Remove the `else` branch: ""
            [redundant-else-in-when] 14: `when` is exhaustive so `else` is redundant here | Remove the `else` branch: ""
            [duplicate-branch-condition] 15: Duplicate branch condition in `when`
            [duplicate-branch-condition] 16: Duplicate branch condition in `when`
            [duplicate-branch-condition] 17: Duplicate branch condition in `when`
            [redundant-else-in-when] 19: `when` is exhaustive so `else` is redundant here | Remove the `else` branch: ""
            [redundant-else-in-when] 23: `when` is exhaustive so `else` is redundant here | Remove the `else` branch: """#]],
    );
    // A multiplatform `jvmMain` may add subclasses to `commonMain`'s sealed
    // class: its `else` may be needed there.
    check_diagnostics(
        r#"
//- /app/b/Use.kt set=commonMain
package b
sealed interface Shape
class Circle : Shape
fun whens(shape: Shape) = when (shape) { is Circle -> 1; else -> 2 }
//- /app/jvm/b/Square.kt set=jvmMain deps=:app/commonMain
package b
class Square : Shape
"#,
        config(),
        expect![[r#""#]],
    );
}

#[test]
fn values_whose_class_cannot_be_the_one_required() {
    let config = || crate::DiagnosticsConfig {
        only: vec![crate::Check::ReturnTypeMismatch, crate::Check::TypeMismatch],
        ..crate::DiagnosticsConfig::default()
    };
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b
open class Animal
class Dog : Animal()
class Car
class Result(val dog: Dog) { fun get(): Dog = dog }
fun wrong(result: Result): Dog {
    return result
}
fun wrongBody(result: Result): Dog = result
fun right(result: Result): Dog {
    return result.get()
}
fun subtype(dog: Dog): Animal = dog
fun nullable(dog: Dog?): Dog {
    return dog
}
fun literal(): Long = 1
fun branches(flag: Boolean, dog: Dog, car: Car): Animal = if (flag) dog else Animal()
fun inLambda(dogs: List<Dog>): Car {
    dogs.forEach { return Car() }
    run { return@run dogs }
    return Car()
}
fun anonymous(car: Car): Dog {
    val make = fun(): Car { return car }
    return Dog()
}
fun throws(): Dog = throw IllegalStateException()
fun unknown(): Dog = missing()
fun local(car: Car) {
    fun inner(): Dog = car
}
fun chain(result: Result): Car = result
    .get()
class Holder(var pet: Animal) {
    val count: Int = "many"
    var name: String = "x"
    fun rename(car: Car, any: Any) {
        name = car
        pet = Dog()
        var animal: Animal = Dog()
        if (any is Dog) { animal = any }
        var guessed = Dog()
        guessed = Dog()
        animal = car
    }
}
fun defaults(count: Int = "one", pet: Animal = Dog()) {}
fun feed(dog: Dog) {}
fun <T> keep(value: T): T = value
fun walk(dog: Dog) {}
fun walk(car: Car) {}
fun all(vararg dogs: Dog) {}
fun calls(car: Car, dog: Dog?) {
    feed(car)
    feed(Dog())
    keep(car)
    walk(car)
    all(Dog(), Dog())
    feed(dog)
}
fun ints(values: IntArray) {}
fun spread(vararg numbers: Int) {
    ints(numbers)
}
class Response
fun body(response: Response): String = ""
fun <T> body(response: Response, marker: Int = 0): T = TODO()
fun typed(response: Response): Dog = body<Dog>(response)
class Success(val amount: Int)
class Outcome { fun getOrThrow(): Success = TODO() }
class Exchange { fun convert(amount: Int, code: String): Outcome = TODO() }
class Settings<T>(val value: T) { fun get(): T = value }
class Converter(private val exchange: Exchange, private val settings: Settings<String>) {
    fun convert(amount: Int): Int {
        return exchange.convert(
            amount = amount,
            code = settings.get(),
        ).getOrThrow()
    }
}
"#,
        config(),
        expect![[r#"
            [return-type-mismatch] 7: Return type mismatch: expected `Dog`, actual `Result`
            [return-type-mismatch] 9: Return type mismatch: expected `Dog`, actual `Result`
            [return-type-mismatch] 15: Return type mismatch: expected `Dog`, actual `Dog?`
            [return-type-mismatch] 31: Return type mismatch: expected `Dog`, actual `Car`
            [return-type-mismatch] 34: Return type mismatch: expected `Car`, actual `Dog`
            [type-mismatch] 36: Initializer type mismatch: expected `Int`, actual `String`
            [type-mismatch] 39: Assignment type mismatch: expected `String`, actual `Car`
            [type-mismatch] 45: Assignment type mismatch: expected `Animal`, actual `Car`
            [type-mismatch] 48: Initializer type mismatch: expected `Int`, actual `String`
            [type-mismatch] 55: Argument type mismatch: expected `Dog`, actual `Car`
            [type-mismatch] 60: Argument type mismatch: expected `Dog`, actual `Dog?`
            [return-type-mismatch] 79: Return type mismatch: expected `Int`, actual `Success`"#]],
    );
}

#[test]
fn a_required_type_reaches_every_branch() {
    // As rust-analyzer's coercion of each branch: the mismatch is shown on
    // the value a branch ends with, not on the whole `if`.
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b
open class Animal
class Dog : Animal()
class Car
fun branchy(flag: Boolean, dog: Dog, car: Car): Dog = if (flag) dog else car
fun whenny(number: Int, dog: Dog, car: Car): Dog = when (number) {
    1 -> dog
    else -> car
}
fun tried(dog: Dog, car: Car): Dog = try {
    dog
} catch (error: Exception) {
    car
}
fun elvised(maybe: Dog?, car: Car): Dog = maybe ?: car
fun tail(flag: Boolean, dog: Dog, car: Car) {
    val pet: Dog = if (flag) {
        val note = "x"
        car
    } else {
        dog
    }
}
fun nested(flag: Boolean, dog: Dog, car: Car): Dog {
    return if (flag) (if (!flag) car else dog) else dog
}
fun fine(flag: Boolean, dog: Dog, car: Car): Animal {
    if (flag) dog else car
    val pet: Dog = if (flag) dog else throw IllegalStateException()
    return if (flag) dog else Animal()
}
"#,
        crate::DiagnosticsConfig {
            only: vec![crate::Check::ReturnTypeMismatch, crate::Check::TypeMismatch],
            ..crate::DiagnosticsConfig::default()
        },
        expect![[r#"
            [return-type-mismatch] 5: Return type mismatch: expected `Dog`, actual `Car`
            [return-type-mismatch] 8: Return type mismatch: expected `Dog`, actual `Car`
            [return-type-mismatch] 13: Return type mismatch: expected `Dog`, actual `Car`
            [return-type-mismatch] 15: Return type mismatch: expected `Dog`, actual `Car`
            [type-mismatch] 19: Initializer type mismatch: expected `Dog`, actual `Car`
            [return-type-mismatch] 25: Return type mismatch: expected `Dog`, actual `Car`"#]],
    );
}

#[test]
fn a_nullable_local_is_judged_after_the_smart_casts_the_compiler_makes() {
    // Every way the compiler learns a local isn't null, beside a near
    // twin where some way to the use still lets it be null; a call's
    // value, which nothing smart-casts, is judged as it is.
    let config = || crate::DiagnosticsConfig {
        only: vec![crate::Check::TypeMismatch, crate::Check::ReturnTypeMismatch],
        ..crate::DiagnosticsConfig::default()
    };
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b
open class Exception
class Dog { val name: String? = null; val owner: Owner? = null }
class Owner(val id: Int)
enum class Status { NEW, DONE }
class Order(val status: Status?)
fun feed(dog: Dog) {}
fun take(order: Order) {}
fun greet(name: String) {}
fun fail(): Nothing = TODO()
fun later(block: () -> Unit) {}
fun assigned(input: Dog?) {
    var dog = input
    if (dog == null) dog = Dog()
    feed(dog)
}
fun assignedOneWay(input: Dog?, flag: Boolean) {
    var dog = input
    if (flag) dog = Dog()
    feed(dog)
}
fun checkedButGoesOn(dog: Dog?) {
    if (dog == null) println("none")
    feed(dog)
}
fun subjectless(dog: Dog?) {
    when {
        dog == null -> return
        else -> feed(dog)
    }
    feed(dog)
}
fun subjectlessGoesOn(dog: Dog?, flag: Boolean) {
    when {
        dog == null -> println("none")
        flag -> return
    }
    feed(dog)
}
fun nullBranch(order: Order?) {
    when (order?.status) {
        null -> return
        Status.NEW -> take(order)
        Status.DONE -> fail()
    }
    take(order)
}
fun contracts(dog: Dog?, name: String?) {
    requireNotNull(dog)
    feed(dog)
    require(!name.isNullOrEmpty())
    greet(name)
}
fun nestedContract(dog: Dog?) {
    feed(requireNotNull(dog))
    feed(dog)
}
fun contractInLambda(dog: Dog?) {
    later { requireNotNull(dog) }
    feed(dog)
}
fun safeCall(dog: Dog?) {
    dog?.let { feed(dog) }
}
fun safeChainCompared(dog: Dog?) {
    if (dog?.owner != null) feed(dog)
}
fun comparedWithValue(dog: Dog?, other: Dog) {
    if (dog == other) feed(dog)
}
fun comparedWithNotValue(order: Order?) {
    if (order?.status != Status.NEW) return
    take(order)
}
fun tried(input: Dog?) {
    try {
        if (input == null) return
    } catch (exception: Exception) {
        return
    }
    feed(input)
}
fun triedCatchGoesOn(input: Dog?) {
    try {
        if (input == null) return
    } catch (exception: Exception) {
        println("failed")
    }
    feed(input)
}
fun aliased(info: Dog?) {
    val chain = info?.let { it.name }
    chain?.let { feed(info) }
}
class Repo { fun find(): Dog? = null }
fun find(): Dog? = null
fun called(repo: Repo) {
    feed(find())
    feed(repo.find())
    feed(repo.find() ?: Dog())
    val dog: Dog = find()
}
fun returned(): Dog = find()
fun inPlace(dog: Dog?) {
    run { requireNotNull(dog) }
    feed(dog)
}
fun inPlaceOnReceiver(dog: Dog?, other: Dog) {
    other.let { requireNotNull(dog) }
    feed(dog)
}
fun maybeRun(dog: Dog?, other: Dog?) {
    other?.let { requireNotNull(dog) }
    feed(dog)
}
fun leftEarly(dog: Dog?, flag: Boolean) {
    run {
        if (flag) return@run
        requireNotNull(dog)
    }
    feed(dog)
}
fun untilFound(next: () -> Dog?) {
    var dog: Dog? = next()
    while (dog == null) dog = next()
    feed(dog)
}
fun untilFoundOrBroken(next: () -> Dog?, flag: Boolean) {
    var dog: Dog? = next()
    while (dog == null) {
        if (flag) break
        dog = next()
    }
    feed(dog)
}
fun doUntilFound(next: () -> Dog?) {
    var dog: Dog?
    do {
        dog = next()
    } while (dog == null)
    feed(dog)
}
fun reassignedInLoop(start: Dog, next: () -> Dog?, flag: Boolean) {
    var dog: Dog? = start
    while (flag) {
        feed(dog)
        dog = next()
    }
}
fun reassignedInFor(start: Dog, all: List<Dog?>, next: () -> Dog?) {
    var dog: Dog? = start
    for (each in all) {
        val found: Dog? = next()
        dog = found
    }
    feed(dog)
}
"#,
        config(),
        expect![[r#"
            [type-mismatch] 20: Argument type mismatch: expected `Dog`, actual `Dog?`
            [type-mismatch] 24: Argument type mismatch: expected `Dog`, actual `Dog?`
            [type-mismatch] 38: Argument type mismatch: expected `Dog`, actual `Dog?`
            [type-mismatch] 60: Argument type mismatch: expected `Dog`, actual `Dog?`
            [type-mismatch] 89: Argument type mismatch: expected `Dog`, actual `Dog?`
            [type-mismatch] 98: Argument type mismatch: expected `Dog`, actual `Dog?`
            [type-mismatch] 99: Argument type mismatch: expected `Dog`, actual `Dog?`
            [type-mismatch] 101: Initializer type mismatch: expected `Dog`, actual `Dog?`
            [return-type-mismatch] 103: Return type mismatch: expected `Dog`, actual `Dog?`
            [type-mismatch] 114: Argument type mismatch: expected `Dog`, actual `Dog?`
            [type-mismatch] 121: Argument type mismatch: expected `Dog`, actual `Dog?`
            [type-mismatch] 134: Argument type mismatch: expected `Dog`, actual `Dog?`
            [type-mismatch] 146: Argument type mismatch: expected `Dog`, actual `Dog?`
            [type-mismatch] 156: Argument type mismatch: expected `Dog`, actual `Dog?`"#]],
    );
}

#[test]
fn type_arguments_are_judged_by_declared_variance() {
    // `List<out E>`, `Map<K, out V>`, `Sink<in T>`: an argument of an `out`
    // parameter must fit, one of an `in` parameter be fitted. An invariant
    // parameter's isn't judged: a use-site projection (`Box<out Animal>`)
    // isn't kept. A call's argument is when no other function could be meant
    // (semadex): one whose parameter's type arguments don't fit makes the
    // compiler look further out.
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b
open class Animal
class Dog : Animal()
class Car
class Box<T>(val value: T)
interface Source<out T> { fun next(): T }
interface Sink<in T> { fun put(value: T) }
fun walkAll(dogs: List<Dog>) {}
fun animals(all: List<Animal>) {}
fun use(
    dogList: List<Dog>,
    carList: List<Car>,
    maybeDogs: List<Dog?>,
    mutableDogs: MutableList<Dog>,
    dogBox: Box<Dog>,
    dogSource: Source<Dog>,
    animalSink: Sink<Animal>,
    dogSink: Sink<Dog>,
    carsByName: Map<String, Car>,
    carLists: List<List<Car>>,
) {
    walkAll(carList)
    animals(dogList)
    walkAll(maybeDogs)
    walkAll(mutableDogs)
    val box: Box<Animal> = dogBox
    val source: Source<Animal> = dogSource
    val sink: Sink<Dog> = animalSink
    val wrongSink: Sink<Animal> = dogSink
    val dogsByName: Map<String, Dog> = carsByName
    val dogLists: List<List<Dog>> = carLists
    val anyLists: List<List<Any>> = carLists
}
fun returned(cars: List<Car>): List<Dog> = cars
"#,
        crate::DiagnosticsConfig {
            only: vec![crate::Check::TypeMismatch, crate::Check::ReturnTypeMismatch],
            ..crate::DiagnosticsConfig::default()
        },
        expect![[r#"
            [type-mismatch] 22: Argument type mismatch: expected `List<Dog>`, actual `List<Car>`
            [type-mismatch] 24: Argument type mismatch: expected `List<Dog>`, actual `List<Dog?>`
            [type-mismatch] 29: Initializer type mismatch: expected `Sink<Animal>`, actual `Sink<Dog>`
            [type-mismatch] 30: Initializer type mismatch: expected `Map<String, Dog>`, actual `Map<String, Car>`
            [type-mismatch] 31: Initializer type mismatch: expected `List<List<Dog>>`, actual `List<List<Car>>`
            [return-type-mismatch] 34: Return type mismatch: expected `List<Dog>`, actual `List<Car>`"#]],
    );
}

#[test]
fn type_mismatches_stay_silent_where_inference_is_unsure() {
    // Each value here is right for the compiler; a resolution that misses
    // a rule of its would make it look wrong.
    let config = || crate::DiagnosticsConfig {
        only: vec![crate::Check::ReturnTypeMismatch, crate::Check::TypeMismatch],
        ..crate::DiagnosticsConfig::default()
    };
    check_diagnostics(
        r#"
//- /app/a/Cache.kt
package a
class Dog
class Cache {
    private fun cached(key: Int): String = ""
}
interface Owned { val owner: Any }
interface Bound<T> { val owner: T }
interface DogSymbol : Owned, Bound<Dog>
//- /app/b/Use.kt
package b
import a.*
private fun Cache.cached(key: Int): Dog = Dog()
fun fromExtension(cache: Cache): Dog = cache.cached(1)
fun intersection(symbol: DogSymbol): Dog = symbol.owner
fun <T> build(block: T.() -> Unit): T = TODO()
interface Init { var method: Dog }
class Form {
    var method: String = ""
    fun fill(dog: Dog): Init = build { method = dog }
}
class Config {
    var transform: (Dog) -> String = { "" }
    fun transform(block: (Dog) -> String) {}
}
fun invoked(config: Config): String = config.transform(Dog())
fun takesText(text: String?) {}
fun onlyNull(dog: Dog?) {
    if (dog == null) takesText(dog)
}
class Request
fun cookiesOf(request: Request): String = ""
open class Cookies(protected val request: Any) {
    open fun fetch(): String = ""
}
class Call {
    inner class Incoming(request: Request) {
        val cookies: Cookies = object : Cookies(this@Incoming) {
            override fun fetch(): String = cookiesOf(request)
        }
    }
}
"#,
        config(),
        expect![[r#""#]],
    );
}

#[test]
fn uses_of_api_that_needs_opt_in() {
    let api = r#"
//- /app/a/Api.kt
package a
@RequiresOptIn(level = RequiresOptIn.Level.WARNING)
annotation class Beta
@RequiresOptIn(message = "Internal API, may change")
annotation class Internal
@Beta fun beta() {}
@Internal class Secret { fun reveal() {} }
fun stable() {}
@Beta fun over(number: Int) {}
fun over(text: String) {}
"#;
    let config = || crate::DiagnosticsConfig {
        only: vec![crate::Check::OptInUsage, crate::Check::OptInUsageError],
        ..crate::DiagnosticsConfig::default()
    };
    check_diagnostics(
        &format!(
            "{api}{}",
            r#"
//- /app/b/Use.kt
package b
import a.*
fun use(secret: Secret) {
    beta()
    secret.reveal()
    stable()
    over(1)
}
@OptIn(Beta::class) fun optedIn() = beta()
@Beta fun propagates() = beta()
fun local() {
    @OptIn(Internal::class) val secret = Secret()
}
class Holder {
    @OptIn(Beta::class)
    val value = run { beta() }
    @OptIn(Beta::class)
    val detached: Unit
        get() = beta()
}
fun annotatedExpressions() {
    @OptIn(Beta::class)
    beta()
    take(
        @OptIn(Beta::class)
        value = beta(),
    )
}
fun take(value: Unit) = value
fun <R> run(block: () -> R): R = block()
"#
        ),
        config(),
        expect![[r#"
            [opt-in-usage-error] 3: This declaration needs opt-in. Internal API, may change
            [opt-in-usage] 4: This declaration needs opt-in. Its usage should be marked with `@a.Beta` or `@OptIn(a.Beta::class)`
            [opt-in-usage-error] 5: This declaration needs opt-in. Internal API, may change"#]],
    );
    // A file or a module that opts in accepts every use in it; without
    // either, the same use needs it.
    check_diagnostics(
        &format!(
            "{api}{}",
            "\n//- /app/b/Use.kt\npackage b\nimport a.*\nfun use() = beta()\n"
        ),
        config(),
        expect![
            "[opt-in-usage] 3: This declaration needs opt-in. Its usage should be marked with `@a.Beta` or `@OptIn(a.Beta::class)`"
        ],
    );
    check_diagnostics(
        &format!(
            "{api}{}",
            "\n//- /app/b/Use.kt\n@file:OptIn(a.Beta::class)\npackage b\nimport a.*\nfun use() = beta()\n"
        ),
        config(),
        expect![""],
    );
    check_diagnostics(
        &format!(
            "{api}{}",
            "\n//- /app/b/Use.kt optin=a.Beta\npackage b\nimport a.*\nfun use() = beta()\n"
        ),
        config(),
        expect![""],
    );
    // An annotation whose class doesn't resolve may be the opt-in.
    check_diagnostics(
        &format!(
            "{api}{}",
            "\n//- /app/b/Use.kt\npackage b\nimport a.*\n@Unknown(Beta::class) fun use() = beta()\n"
        ),
        config(),
        expect![""],
    );
}

#[test]
fn unused_locals_and_vars_never_assigned_again() {
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b
fun use(items: List<String>) {
    val unused = items.first()
    val inTemplate = 1
    println("$inTemplate")
    var counter = 0
    counter += 1
    var stepped = 0
    stepped++
    var once = items.first()
    println(once)
    var inLambda = 0
    items.forEach { inLambda = 1 }
    println(inLambda)
    var declaredLater: Int
    declaredLater = 1
    println(declaredLater)
    val (first, second) = items.first() to items.first()
    val _ = items.first()
    @Suppress("UNUSED_VARIABLE") val quiet = 1
    @Suppress("CAN_BE_VAL") var quietVar = 1
    println(quietVar)
}
@Suppress("unused")
fun suppressed() {
    val ignored = 1
}
"#,
        new_warnings(),
        expect![[r#"
            [unused-variable] 3: Variable `unused` is never used
            [can-be-val] 10: Variable is never assigned again: it can be a `val` | Change to `val`: "val""#]],
    );
}

/// The Kotlin warnings about null checks and locals, alone.
fn new_warnings() -> crate::DiagnosticsConfig {
    use crate::Check;
    crate::DiagnosticsConfig {
        only: vec![
            Check::UnnecessaryNotNullAssertion,
            Check::UnnecessarySafeCall,
            Check::UselessElvis,
            Check::SenselessComparison,
            Check::UnusedVariable,
            Check::CanBeVal,
        ],
        ..crate::DiagnosticsConfig::default()
    }
}

#[test]
fn without_the_standard_library_a_default_imports_name_is_not_called_missing() {
    // `Result` is kotlin.Result here; a model guessed from the directories
    // knows no libraries, so the workspace's own `Result` isn't the fix.
    let fixture = r#"
//- /app/a/result/Result.kt
package a.result
sealed interface Result<out T>
//- /app/b/Use.kt
package b

fun <T> attempt(block: () -> T): Result<T> = Result.success(block())
"#;
    check_fixture_diagnostics(
        Fixture::parse(fixture),
        crate::DiagnosticsConfig::default(),
        expect![[""]],
    );
    // With the standard library visible, a missing class is still found.
    check_diagnostics(
        r#"
//- /app/a/result/Outcome.kt
package a.result
sealed interface Outcome<out T>
//- /app/b/Use.kt
package b

fun <T> attempt(block: () -> T): Outcome<T> = TODO()
"#,
        crate::DiagnosticsConfig::default(),
        expect![[
            r#"[missing-import] 3: `Outcome` isn't imported: `import a.result.Outcome` | Import `a.result.Outcome`: "\nimport a.result.Outcome\n""#
        ]],
    );
}

#[test]
fn an_assign_import_is_used_by_assignments_and_file_suppressions_are_honoured() {
    check_diagnostics(
        r#"
//- /app/gradle/Dsl.kt
package gradle
class Property<T>
operator fun <T> Property<T>.assign(value: T) {}
fun configure() {}
//- /app/b/Use.kt
@file:Suppress("PackageDirectoryMismatch")

import gradle.assign
import gradle.configure

class Extension
"#,
        crate::DiagnosticsConfig::default(),
        expect![[r#"[unused-import] 4: Unused import `configure` | Remove the unused import: """#]],
    );
    check_diagnostics(
        r#"
//- /app/b/Use.kt
@file:Suppress("UnusedImport", "PackageDirectoryMismatch")

import kotlin.collections.List

class Extension
"#,
        crate::DiagnosticsConfig::default(),
        expect![[""]],
    );
    // Another annotation's strings don't suppress anything.
    check_diagnostics(
        r#"
//- /app/b/Use.kt
@file:JvmName("UnusedImport")

import kotlin.collections.List

class Extension
"#,
        crate::DiagnosticsConfig::default(),
        expect![[r#"
            [unused-import] 3: Unused import `List` | Remove the unused import: """#]],
    );
}

#[test]
fn calls_through_an_imported_inherited_static_a_companion_invoke_extension_and_a_sam_constructor() {
    check_diagnostics(
        r#"
//- /app/a/ContextCompat.java
package a;
public class ContextCompat {
    public static int checkSelfPermission(a.Context context, String permission) { return 0; }
}
//- /app/a/ActivityCompat.java
package a;
public class ActivityCompat extends ContextCompat {}
//- /app/a/Context.kt
package a
abstract class Context {
    abstract fun checkSelfPermission(permission: String): Int
}
//- /app/a/Handle.kt
package a
class Handle(val initial: Map<String, Any?>) {
    constructor() : this(TODO())
    companion object
}
fun interface Override {
    fun wrap(content: () -> Unit)
}
// A function named like the interface, as compose-ui-test has one.
fun Override(override: Override, content: () -> Unit) {}
//- /app/a/Task.java
package a;
public interface Task { String run(int attempt); }
//- /app/t/Testing.kt
package t
import a.Handle
operator fun Handle.Companion.invoke(route: Any): Handle = Handle()
//- /app/b/Use.kt
package b

import a.ActivityCompat.checkSelfPermission
import a.Context
import a.Handle
import a.Override
import a.Task
import t.invoke

fun granted(context: Context): Boolean = with(context) {
    checkSelfPermission(this, "camera") == 0
}

fun handle(): Handle = Handle(route = 1)

fun override(): Override = Override { content -> content() }

fun task(): Int = Task { attempt -> "try $attempt" }.run(1).length
"#,
        crate::DiagnosticsConfig {
            experimental: true,
            ..crate::DiagnosticsConfig::default()
        },
        expect![[""]],
    );
}

#[test]
fn an_android_modules_generated_r_is_not_called_missing() {
    // `R` is generated in the module's namespace by the build; a library's
    // `R` elsewhere isn't the fix. Without the Android SDK it would be.
    let module = r#"
//- /app/androidx/core/R.kt
package androidx.core
object R
//- /app/b/Use.kt
package b

fun icon(): Any = R.drawable.icon
"#;
    check_diagnostics(
        &format!(
            "//- /app/android/app/Activity.kt\npackage android.app\nopen class Activity\n{module}"
        ),
        crate::DiagnosticsConfig::default(),
        expect![[""]],
    );
    check_diagnostics(
        module,
        crate::DiagnosticsConfig::default(),
        expect![[
            r#"[missing-import] 3: `R` isn't imported: `import androidx.core.R` | Import `androidx.core.R`: "\nimport androidx.core.R\n""#
        ]],
    );
}

#[test]
fn an_actual_is_what_common_code_expects_and_keeps_its_defaults() {
    let fixture = r#"
//- /shared/common/a/Sink.kt module=:shared set=commonMain
package a
expect interface Sink {
    fun write()
}
class Buffered(val sink: Sink)
fun Sink.buffer(): Buffered = Buffered(this)
interface Socket {
    val sink: Sink
}
expect class Path {
    companion object {
        fun String.toPath(normalize: Boolean = false): Path
    }
}
//- /shared/jvm/a/Sink.jvm.kt module=:shared set=jvmMain deps=:shared/commonMain
package a
actual interface Sink {
    actual fun write()
    fun flush()
}
actual class Path {
    actual companion object {
        actual fun String.toPath(normalize: Boolean): Path = TODO()
    }
}
//- /shared/jvm/b/Use.kt module=:shared set=jvmMain deps=:shared/commonMain
package b

import a.Buffered
import a.Path
import a.Path.Companion.toPath
import a.Sink
import a.Socket
import a.buffer

class Plain(override val sink: Sink) : Socket
fun use(sink: Sink): Buffered = sink.buffer()
fun path(): Path = "a".toPath()
"#;
    let fixture = Fixture::with_mini_stdlib(fixture);
    let found = analysis(&fixture)
        .diagnostics(
            fixture.file("/shared/jvm/b/Use.kt"),
            &crate::DiagnosticsConfig::default(),
        )
        .unwrap();
    expect![[""]].assert_eq(
        &found
            .iter()
            .map(|diagnostic| format!("{}\n", diagnostic.message))
            .collect::<String>(),
    );
}

#[test]
fn platform_code_calls_the_actual_typealiases_chains_receiver_values_and_member_extensions() {
    let fixture = r#"
//- /lib/java/net/SocketTimeout.java module=:shared set=jvmMain deps=:app
package java.net;
public class SocketTimeout { public SocketTimeout() {} public SocketTimeout(String message) {} }
//- /shared/common/a/Sockets.kt module=:shared set=commonMain deps=:app
package a
expect class SocketTimeout(message: String)
expect fun nonce(size: Int = 16): String
expect class Clock(zone: String = "UTC")
expect class Server {
    fun stop(grace: Long, timeout: Long)
}
// Declared in common code: its type is the `expect`, the JVM sees the `actual`.
fun startServer(): Server = TODO()
typealias Cancelled = Inner
typealias Inner = Failure
open class Failure(message: String?)
class Builder {
    var test: suspend Scope.(client: Int) -> Unit = {}
}
// An extension of the property's name: the member property is called.
fun Builder.test(block: suspend Scope.(client: Int) -> Unit) {}
class Response
class Delegated(val origin: Response, private val content: Response.() -> String) {
    val raw: String get() = origin.content()
}
class Scope
interface Template<in Outer> {
    fun Outer.apply()
}
class Page
fun <T> T.apply(block: T.() -> Unit): T = this
fun Page.render(template: Template<Page>) {
    with(template) { apply() }
}
//- /shared/jvm/a/Sockets.jvm.kt module=:shared set=jvmMain deps=:shared/commonMain,:app
package a
actual typealias SocketTimeout = java.net.SocketTimeout
actual fun nonce(size: Int): String = TODO()
actual class Clock actual constructor(zone: String)
actual class Server {
    actual fun stop(grace: Long, timeout: Long) {}
    fun stop(grace: Long, timeout: Long, unit: String) {}
}
//- /shared/jvm/b/Use.kt module=:shared set=jvmMain deps=:shared/commonMain,:app
package b

import a.Builder
import a.Cancelled
import a.Clock
import a.nonce
import a.Scope
import a.Server
import a.SocketTimeout

suspend fun use(server: Server, builder: Builder, scope: Scope) {
    val timeout = SocketTimeout()
    server.stop(1, 5, "seconds")
    val cancelled = Cancelled("gone")
    builder.test(scope, 1)
    val token = nonce()
    val clock = Clock()
    a.startServer().stop(1, 5, "seconds")
}
"#;
    let fixture = Fixture::with_mini_stdlib(fixture);
    let file = fixture.file("/shared/jvm/b/Use.kt");
    let common = fixture.file("/shared/common/a/Sockets.kt");
    let config = crate::DiagnosticsConfig {
        experimental: true,
        disabled: vec![crate::Check::UnusedVariable],
        ..crate::DiagnosticsConfig::default()
    };
    let render = |file| {
        analysis(&fixture)
            .diagnostics(file, &config)
            .unwrap()
            .iter()
            .map(|diagnostic| format!("[{}] {}", diagnostic.check.name(), diagnostic.message))
            .collect::<Vec<_>>()
            .join("\n")
    };
    expect![[""]].assert_eq(&render(file));
    expect!["[unused-parameter] Parameter `block` is never used"].assert_eq(&render(common));
}

#[test]
fn members_through_where_bounds_and_a_smart_cast_to_a_generic_class() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/a/Schemes.kt
package a
interface Scheme {
    val name: String
}
class Roles<B>(val base: B) where B : Scheme {
    val key: String = "roles:" + base.name
}
sealed interface ReferenceOr<out A>
data class Value<out A>(val value: A) : ReferenceOr<A>
data class Schema(val title: String, val required: List<String>? = null)
fun withRequired(schema: ReferenceOr<Schema>): ReferenceOr<Schema> {
    if (schema !is Value) return schema
    return Value(schema.value.copy(required = listOf("id")))
}
"#,
    );
    let file = fixture.file("/app/a/Schemes.kt");
    let config = crate::DiagnosticsConfig {
        experimental: true,
        ..crate::DiagnosticsConfig::default()
    };
    let found: Vec<String> = analysis(&fixture)
        .diagnostics(file, &config)
        .unwrap()
        .iter()
        .map(|diagnostic| format!("[{}] {}", diagnostic.check.name(), diagnostic.message))
        .collect();
    expect![[""]].assert_eq(&found.join("\n"));
}

#[test]
fn a_lambda_receivers_member_hides_a_constructor_parameter_not_the_functions_locals() {
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b

class Pipe {
    fun send(first: Int, second: Int) {}
}
class Sink {
    fun send(value: Int) {}
}
class Scope {
    val channel: Sink = Sink()
}
fun produce(block: Scope.() -> Unit) {}
fun consume(block: Scope.(Pipe) -> Unit) {}

class Socket(private val channel: Pipe) {
    // `channel` is the Scope's here, not the constructor parameter.
    val receiver = produce { channel.send(1) }
    // The lambda's own parameter is as near as its receiver: it wins.
    val sender = consume { channel -> channel.send(1, 2) }
}

// A local of the function itself comes before any implicit receiver.
fun send(channel: Pipe) = produce { channel.send(1, 2) }
"#,
        crate::DiagnosticsConfig::default(),
        expect![[""]],
    );
}

#[test]
fn context_parameters_are_named_in_the_body() {
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b

class State(val ready: Boolean)
class Logger
// A namesake the body must not mean: nullable, so `state.ready` would be unsafe.
val state: State? = null

context(state: State, _: Logger)
fun supports(): Boolean = state.ready
"#,
        crate::DiagnosticsConfig::default(),
        expect![[""]],
    );
}

#[test]
fn a_star_import_of_a_class_and_a_local_class_are_in_scope() {
    check_diagnostics(
        r#"
//- /app/a/BaseAssertions.java
package a;
public class BaseAssertions {
    public static void assertFalse(boolean condition) {}
}
//- /app/a/Assertions.java
package a;
public class Assertions extends BaseAssertions {
    public static void assertTrue(boolean condition) {}
}
//- /app/c/Case.kt
package c
// A namesake outside whose constructor takes nothing.
class Case
class Config
//- /app/b/Use.kt
package b

import a.Assertions.*

fun check() {
    assertTrue(true)
    assertFalse(false)
}

fun cases(): Int {
    data class Case(val input: String, val expected: Int)
    data class Config(var enabled: Boolean = false)
    val make = ::Config
    return listOf(Case("a", 1), Case("b", 2)).size
}
"#,
        crate::DiagnosticsConfig {
            experimental: true,
            disabled: vec![crate::Check::UnusedVariable],
            ..crate::DiagnosticsConfig::default()
        },
        expect![[""]],
    );
}

#[test]
fn an_extension_on_a_star_projected_receiver_takes_any_arguments() {
    check_diagnostics(
        r#"
//- /app/kotlin/collections/Filters.kt
package kotlin.collections
fun <R> Iterable<*>.filterIsInstance(): List<R> = TODO()
//- /app/b/Use.kt
package b

class Note
fun notes(annotations: List<Any>): Int = annotations.filterIsInstance<Note>().size
"#,
        crate::DiagnosticsConfig {
            experimental: true,
            ..crate::DiagnosticsConfig::default()
        },
        expect![[""]],
    );
}

#[test]
fn with_a_library_missing_only_what_is_imported_from_it_is_unknown() {
    // semadex: `Money` comes from the library the build couldn't fetch.
    let fixture = |header: &str| {
        format!(
            "//- /app/c/Price.kt\npackage c\nclass Price\n{header}\npackage b\nimport d.Money\nfun price(money: Money): Price = money.price()\n"
        )
    };
    check_diagnostics(
        &fixture("//- /app/b/Use.kt"),
        crate::DiagnosticsConfig::default(),
        expect![[r#"
            [unresolved-reference] 2: Unresolved import: `d.Money` is in no source or dependency (generated by a build that hasn't run?)
            [missing-import] 3: `Price` isn't imported: `import c.Price` | Import `c.Price`: "import c.Price\n""#]],
    );
    check_diagnostics(
        &fixture("//- /app/b/Use.kt classpath=partial"),
        crate::DiagnosticsConfig::default(),
        expect![[
            r#"[missing-import] 3: `Price` isn't imported: `import c.Price` | Import `c.Price`: "import c.Price\n""#
        ]],
    );
}

#[test]
fn java_overloads_that_differ_in_boxing_alone_are_both_seen() {
    // AssertJ's `isGreaterThan(long)` beside the inherited
    // `isGreaterThan(ACTUAL)` with `ACTUAL` = `Long`: two JVM methods, so
    // a `Long?` goes to the boxed one; where only `long` is, it can't.
    check_diagnostics(
        r#"
//- /app/a/ComparableAssert.java
package a;
public class ComparableAssert<ACTUAL> {
    public void isGreaterThan(ACTUAL other) {}
}
//- /app/a/LongAssert.java
package a;
public class LongAssert extends ComparableAssert<Long> {
    public void isGreaterThan(long other) {}
    public void isLessThan(long other) {}
}
//- /app/b/Use.kt
package b
import a.LongAssert
fun check(assertion: LongAssert, bound: Long?) {
    assertion.isGreaterThan(bound)
    assertion.isLessThan(bound)
}
"#,
        crate::DiagnosticsConfig {
            only: vec![crate::Check::TypeMismatch, crate::Check::ArgumentMismatch],
            ..crate::DiagnosticsConfig::default()
        },
        expect!["[type-mismatch] 5: Argument type mismatch: expected `Long`, actual `Long?`"],
    );
}

#[test]
fn unsafe_calls_follow_the_data_flow() {
    // A local's or a call's type after the smart casts the compiler makes
    // decides; a property's (whose smart casts aren't modelled) still goes
    // by whether it's checked anywhere around.
    let config = || crate::DiagnosticsConfig {
        only: vec![crate::Check::UnsafeCall],
        ..crate::DiagnosticsConfig::default()
    };
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b
class Dog { val name: String? = null; fun bark() {} }
class Box<V>(val value: V) { fun get(): V? = value; fun clear() {} }
class Repo { fun find(): Dog? = null }
class Holder(val dog: Dog?)
fun checkedOnOneWay(dog: Dog?) {
    if (dog != null) dog.bark()
    dog.bark()
}
fun aliased(dog: Dog?) {
    val ready = dog != null
    if (ready) dog.bark()
}
fun aliasedNegated(dog: Dog?) {
    val missing = dog == null
    if (missing) return
    dog.bark()
}
fun aliasedVar(input: Dog?) {
    var dog = input
    val ready = dog != null
    if (ready) dog.bark()
}
fun aliasedVarAssigned(input: Dog?) {
    var dog = input
    val ready = dog != null
    dog = input
    if (ready) dog.bark()
}
fun elvisOnChain(dog: Dog?) {
    val name = dog?.name ?: return
    dog.bark()
}
fun <V : Any> comparedWithNonNull(box: Box<V>?, value: V) {
    if (box?.get() == value) box.clear()
}
fun <V> comparedWithMaybeNull(box: Box<V>?, value: V) {
    if (box?.get() == value) box.clear()
}
fun called(repo: Repo) {
    repo.find().bark()
}
fun calledTwice(repo: Repo) {
    if (repo.find() != null) repo.find().bark()
}
fun property(holder: Holder) {
    if (holder.dog != null) holder.dog.bark()
}
"#,
        config(),
        expect![[r#"
            [unsafe-call] 8: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `Dog?`
            [unsafe-call] 28: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `Dog?`
            [unsafe-call] 38: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `Box<V>?`
            [unsafe-call] 41: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `Dog?`
            [unsafe-call] 44: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `Dog?`"#]],
    );
}

#[test]
fn stable_properties_smart_cast_as_locals_do() {
    // The compiler's rules: a final `val` with the default getter, of this
    // module (or a friend: tests), read from a value that can't change.
    // One it never smart-casts keeps its declared type; one it may
    // smart-cast where this inference can't tell is left alone.
    let config = || crate::DiagnosticsConfig {
        only: vec![
            crate::Check::UnsafeCall,
            crate::Check::TypeMismatch,
            crate::Check::UnresolvedReference,
        ],
        ..crate::DiagnosticsConfig::default()
    };
    check_diagnostics(
        r#"
//- /lib/a/Remote.kt module=:lib
package a
class Dog { fun bark() {} }
class Remote(val dog: Dog?)
//- /app/b/Use.kt module=:app deps=:lib
package b
import a.Dog
import a.Remote
class Holder(val dog: Dog?)
class Outer(val holder: Holder)
class Mutable(var dog: Dog?)
open class Base(open val dog: Dog?)
class Getter { val dog: Dog? get() = null }
class Self(val dog: Dog?) {
    fun bark() {
        if (dog != null) dog.bark()
        if (this.dog != null) dog.bark()
    }
}
fun feed(dog: Dog) {}
fun stable(holder: Holder) {
    if (holder.dog != null) holder.dog.bark()
}
fun chain(outer: Outer) {
    if (outer.holder.dog != null) feed(outer.holder.dog)
}
fun safeChain(holder: Holder?) {
    if (holder?.dog != null) holder.dog.bark()
}
fun returned(holder: Holder) {
    holder.dog ?: return
    holder.dog.bark()
}
fun unchecked(holder: Holder) {
    holder.dog.bark()
    feed(holder.dog)
}
fun mutable(holder: Mutable) {
    if (holder.dog != null) holder.dog.bark()
}
fun getter(holder: Getter) {
    if (holder.dog != null) holder.dog.bark()
}
fun remote(remote: Remote) {
    if (remote.dog != null) remote.dog.bark()
}
fun open(base: Base) {
    if (base.dog != null) base.dog.bark()
}
fun varRoot(input: Holder) {
    var holder = input
    if (holder.dog != null) holder.dog.bark()
}
//- /app/b/UseTest.kt module=:app set=test deps=:lib
package b
fun fromTest(holder: Holder) {
    if (holder.dog != null) holder.dog.bark()
}
"#,
        config(),
        expect![[r#"
            [unsafe-call] 30: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `Dog?`
            [type-mismatch] 31: Argument type mismatch: expected `Dog`, actual `Dog?`
            [unsafe-call] 34: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `Dog?`
            [unsafe-call] 37: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `Dog?`
            [unsafe-call] 40: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `Dog?`"#]],
    );
}

#[test]
fn references_to_a_java_getter_count_its_property_uses() {
    // `getTitle()` read as `store.title` or called as `store.getTitle()`:
    // both are references, found from either name.
    let fixture = r#"
//- /app/a/Store.java
package a;
public class Store {
    public String getTitle() { return null; }
}
//- /app/b/Use.kt
package b
import a.Store
fun use(store: Store) {
    println(store.title)
    println(store.getTitle())
}
"#;
    let references = |marker: &str, marked: &str| {
        let fixture = Fixture::parse(&fixture.replacen(marker, marked, 1));
        let (file, offset) = fixture.cursor();
        let mut lines: Vec<String> = analysis(&fixture)
            .references(file, offset, true)
            .unwrap()
            .iter()
            .map(|found| {
                let text = fixture.vfs.contents(found.file).unwrap();
                let line = text[..found.range.start as usize].matches('\n').count() + 1;
                let name = &text[found.range.start as usize..found.range.end as usize];
                format!("{}:{line} {name}", fixture.vfs.path(found.file).display())
            })
            .collect();
        lines.sort();
        lines.join("\n")
    };
    expect![[r#"
        /app/a/Store.java:3 getTitle
        /app/b/Use.kt:4 title
        /app/b/Use.kt:5 getTitle"#]]
    .assert_eq(&references("store.title", "store.ti$0tle"));
    expect![[r#"
        /app/a/Store.java:3 getTitle
        /app/b/Use.kt:4 title
        /app/b/Use.kt:5 getTitle"#]]
    .assert_eq(&references("String getTitle", "String getTi$0tle"));
}

#[test]
fn highlights_tell_writes_from_reads() {
    // A local and a property: the declaration, assignments (`=`, `+=`),
    // increments and a qualified target write; the rest reads — the
    // receiver of `box.count = …` included.
    let fixture = r#"
//- /app/b/Use.kt
package b
class Box(var count: Int)
fun use(box: Box) {
    var total = 0
    total = box.count
    total += 1
    total++
    println(total)
    box.count = total
}
"#;
    let highlights = |marker: &str, marked: &str| {
        let fixture = Fixture::parse(&fixture.replacen(marker, marked, 1));
        let (file, offset) = fixture.cursor();
        let text = fixture.vfs.contents(file).unwrap();
        analysis(&fixture)
            .highlights(file, offset)
            .unwrap()
            .iter()
            .map(|highlight| {
                let line = text[..highlight.range.start as usize].matches('\n').count() + 1;
                let name = &text[highlight.range.start as usize..highlight.range.end as usize];
                format!("{line} {name} {:?}", highlight.access)
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    expect![[r#"
        4 total Write
        5 total Write
        6 total Write
        7 total Write
        8 total Read
        9 total Read"#]]
    .assert_eq(&highlights("println(total)", "println(to$0tal)"));
    expect![[r#"
        2 count Write
        5 count Read
        9 count Write"#]]
    .assert_eq(&highlights("box.count = total", "box.cou$0nt = total"));
}

#[test]
fn type_definitions_are_the_classes_of_the_type() {
    // A local's, a parameter's and a property's type: its class, then its
    // type arguments' (a library's, `List`, isn't shown here).
    let fixture = r#"
//- /app/b/Use.kt
package b
class Order(val id: Int)
class Holder(val orders: List<Order>)
fun use(holder: Holder) {
    val first = holder.orders
    println(first)
}
"#;
    let classes = |marker: &str, marked: &str| {
        let fixture = Fixture::with_mini_stdlib(&fixture.replacen(marker, marked, 1));
        let (file, offset) = fixture.cursor();
        analysis(&fixture)
            .goto_type_definition(file, offset)
            .unwrap()
            .iter()
            .map(|target| match target.file {
                crate::NavigationFile::Workspace(file) => {
                    let text = fixture.vfs.contents(file).unwrap();
                    text[target.focus_range.start as usize..target.focus_range.end as usize]
                        .to_owned()
                }
                crate::NavigationFile::Library { .. } => format!("library {}", target.name),
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    expect!["List, Order"].assert_eq(&classes("println(first)", "println(fir$0st)"));
    expect!["Holder"].assert_eq(&classes("fun use(holder", "fun use(hol$0der"));
    expect!["List, Order"].assert_eq(&classes("val orders", "val ord$0ers"));
}

#[test]
fn implementations_are_subclasses_and_overrides() {
    // A class's or interface's subclasses at any depth, Java ones too; a
    // member's overrides in them — not a namesake in an unrelated class
    // nor an overload taking other parameters.
    let fixture = r#"
//- /app/a/Shapes.kt
package a
interface Shape { fun area(): Double; val name: String }
abstract class Polygon : Shape { override val name: String get() = "polygon" }
class Square(val side: Double) : Polygon() { override fun area(): Double = side * side }
open class Circle(val radius: Double) : Shape {
    override fun area(): Double = radius
    override val name: String = "circle"
    fun area(scale: Double): Double = radius * scale
}
class Ring(radius: Double) : Circle(radius) {
    override fun area(): Double = 0.0
}
class Unrelated { fun area(): Double = 0.0 }
//- /app/a/JavaShape.java
package a;
public class JavaShape implements Shape {
    public double area() { return 0; }
    public String getName() { return ""; }
}
//- /app/b/Use.kt
package b
import a.Shape
fun first(shape: Shape) = shape.area() + shape.name.length
"#;
    let implementations = |marker: &str, marked: &str| {
        let fixture = Fixture::parse(&fixture.replace(marker, marked));
        let (file, offset) = fixture.cursor();
        let mut lines: Vec<String> = analysis(&fixture)
            .goto_implementation(file, offset)
            .unwrap()
            .iter()
            .filter_map(|target| match target.file {
                crate::NavigationFile::Workspace(file) => {
                    let text = fixture.vfs.contents(file).unwrap();
                    let line = text[..target.focus_range.start as usize]
                        .matches('\n')
                        .count()
                        + 1;
                    Some(format!("{}:{line}", fixture.vfs.path(file).display()))
                }
                crate::NavigationFile::Library { .. } => None,
            })
            .collect();
        lines.sort();
        lines.join("\n")
    };
    expect![[r#"
        /app/a/JavaShape.java:2
        /app/a/Shapes.kt:10
        /app/a/Shapes.kt:3
        /app/a/Shapes.kt:4
        /app/a/Shapes.kt:5"#]]
    .assert_eq(&implementations("import a.Shape", "import a.Sha$0pe"));
    expect![[r#"
        /app/a/JavaShape.java:3
        /app/a/Shapes.kt:11
        /app/a/Shapes.kt:4
        /app/a/Shapes.kt:6"#]]
    .assert_eq(&implementations("shape.area()", "shape.ar$0ea()"));
    expect![[r#"
        /app/a/Shapes.kt:3
        /app/a/Shapes.kt:7"#]]
    .assert_eq(&implementations("shape.name", "shape.na$0me"));
}

#[test]
fn classes_override_and_implement_what_they_inherit() {
    // NOTHING_TO_OVERRIDE, VIRTUAL_MEMBER_HIDDEN and
    // ABSTRACT_MEMBER_NOT_IMPLEMENTED, beside what must stay silent: an
    // overload, `Any`'s members, a private member, a delegate, a getter on
    // the line after its property, a generic interface's member.
    check_diagnostics(
        r#"
//- /app/a/Listener.java
package a;
public interface Listener {
    void onEvent(String event);
}
//- /app/b/Use.kt
package b
import a.Listener
interface Shape {
    fun area(): Double
    val name: String
    fun describe(): String = name
}
abstract class Base : Shape {
    abstract fun scale(by: Double): Base
}
class Square(val side: Double) : Base() {
    override fun area(): Double = side * side
    override val name: String = "square"
    override fun scale(by: Double): Base = Square(side * by)
}
class Incomplete : Shape {
    override val name = "incomplete"
}
abstract class StillAbstract : Shape
class Wrong : Shape {
    override fun area(): Double = 0.0
    override val name = "wrong"
    override fun perimeter(): Double = 0.0
    fun describe(): String = "wrong"
    override fun toString(): String = "wrong"
    fun area(scale: Double): Double = scale
}
class Delegating(shape: Shape) : Shape by shape
interface Ordered {
    val order: Int
        get() = 0
}
class Plain : Ordered
object Single : Shape {
    override fun area() = 1.0
    override val name = "single"
}
interface Box<T> {
    fun put(value: T)
}
class IntBox : Box<Int> {
    override fun put(value: Int) {}
}
class StringBox : Box<String> {
    override fun put(value: Int) {}
}
open class Secretive {
    private fun secret() {}
}
class Peeker : Secretive() {
    fun secret() {}
}
class JavaImplemented : Listener {
    override fun onEvent(event: String) {}
}
class JavaMissing : Listener
open class Spy(shape: Shape) : Shape by shape
class SpyOfMore(shape: Shape) : Spy(shape) { override fun area() = 1.0 }
"#,
        crate::DiagnosticsConfig {
            only: vec![
                crate::Check::NothingToOverride,
                crate::Check::MissingOverride,
                crate::Check::AbstractMemberNotImplemented,
            ],
            ..crate::DiagnosticsConfig::default()
        },
        expect![[r#"
            [abstract-member-not-implemented] 16: Class `Incomplete` isn't abstract and doesn't implement abstract member `area` of `Shape`
            [nothing-to-override] 23: `perimeter` overrides nothing
            [missing-override] 24: `describe` hides a member of supertype `Shape` and needs `override`
            [abstract-member-not-implemented] 44: Class `StringBox` isn't abstract and doesn't implement abstract member `put` of `Box`
            [nothing-to-override] 45: `put` overrides nothing
            [abstract-member-not-implemented] 56: Class `JavaMissing` isn't abstract and doesn't implement abstract member `onEvent` of `Listener`"#]],
    );
}

#[test]
fn values_are_assigned_once_and_functions_return() {
    // VAL_REASSIGNMENT and NO_RETURN_IN_FUNCTION_WITH_BLOCK_BODY, beside
    // what must stay silent: a `val`'s first value, a `var`, every way
    // jumping, an endless loop, a lambda run in place that returns, a call
    // not resolved (it may never return).
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b
fun reassign(parameter: Int, items: List<Int>) {
    val fixed = 1
    fixed = 2
    val later: Int
    later = 3
    var free = 1
    free = 2
    parameter = 4
    for (item in items) {
        item = 0
    }
    items.forEach { it = 1 }
    fixed++
}
fun noReturn(flag: Boolean): Int {
    if (flag) return 1
}
fun everyWay(flag: Boolean): Int {
    if (flag) return 1 else return 2
}
fun throws(): Int {
    throw IllegalStateException()
}
fun endless(): Int {
    while (true) {
        println(1)
    }
}
fun endlessUntilBroken(): Int {
    while (true) {
        break
    }
}
fun unitResult() {
}
fun inPlace(): Int {
    run { return 1 }
}
fun unresolved(): Int {
    missing()
}
fun empty(): Int {
}
"#,
        crate::DiagnosticsConfig {
            only: vec![crate::Check::ValReassignment, crate::Check::MissingReturn],
            ..crate::DiagnosticsConfig::default()
        },
        expect![[r#"
            [val-reassignment] 4: `val` cannot be reassigned
            [val-reassignment] 9: `val` cannot be reassigned
            [val-reassignment] 11: `val` cannot be reassigned
            [val-reassignment] 13: `val` cannot be reassigned
            [val-reassignment] 14: `val` cannot be reassigned
            [missing-return] 18: Missing `return` statement
            [missing-return] 34: Missing `return` statement
            [missing-return] 44: Missing `return` statement"#]],
    );
}

#[test]
fn a_written_type_counts_and_not_the_first_value() {
    // As `kotlinc` has it, from 1.9 to 2.4: only an assignment says more than the type.
    check_diagnostics(
        r#"
//- /app/b/Use.kt lang=2.3
package b
fun first(): String = "a"
fun value() {
    val x: String? = first()
    x.length
}
fun variable() {
    var x: String? = "a"
    x.length
    x = "b"
    x.length
}
fun later() {
    val x: String?
    x = first()
    x.length
}
"#,
        crate::DiagnosticsConfig {
            only: vec![crate::Check::UnsafeCall],
            ..crate::DiagnosticsConfig::default()
        },
        expect![[r#"
            [unsafe-call] 5: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `String?`
            [unsafe-call] 9: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `String?`"#]],
    );
}

#[test]
fn the_flow_merges_ways_as_the_compiler_does() {
    // Each way of a branch runs on its own copy of the flow; past it, what
    // every way that goes on knows — their common supertype — and ways
    // that jump don't count. Each case here compiles: nothing is reported.
    check_diagnostics(
        r#"
//- /app/a/Reader.java
package a;
public class Reader {
    public String readLine() { return null; }
}
//- /app/b/Use.kt lang=2.3
package b
import a.Reader
interface Shape { fun area(): Int }
class Circle : Shape { override fun area() = 1 }
class Square : Shape { override fun area() = 2 }
open class Failure
fun joined(c: Boolean) {
    var shape: Shape?
    if (c) shape = Circle() else shape = Square()
    shape.area()
}
fun either(x: Any) {
    if (x is Circle || x is Square) x.area()
}
fun eitherInWhen(x: Any) {
    when (x) {
        is Circle, is Square -> x.area()
        else -> {}
    }
}
fun tryFinally(p: String?) {
    try {
        if (p == null) return
    } finally {
        println("done")
    }
    p.length
}
fun emptyElse(p: String?) {
    if (p != null) {
        println(p)
    } else {
    }
    p?.length
}
fun parenthesized(x: String?) {
    val ready = (x != null)
    if (ready) x.length
}
fun broken(items: List<String?>): Int {
    var found: String? = null
    for (item in items) {
        if (item == null) continue
        found = item
        break
    }
    return found?.length ?: 0
}
fun caught(p: String?) {
    try {
        println(1)
    } catch (exception: Failure) {
        return
    }
    p?.length
}
fun javaValue(lines: Reader) {
    val line = lines.readLine()
    if (line != null) println(line)
    if (line == null) return
}
fun initialized() {
    var x: String? = null
    x = "a"
    x.length
    x = null
}
fun assignedUnknown(shape: Shape?) {
    var current: Shape? = shape
    current = missing()
    current.area()
}
sealed class Side
class Left : Side()
class Right : Side()
fun exhaustive(side: Side, p: String?) {
    when (side) {
        is Left -> if (p == null) return
        is Right -> if (p == null) return
    }
    p.length
}
fun Shape.negated(): Int {
    if (this !is Circle) return 0
    return area()
}
fun Shape.both(): Boolean = this is Circle && area() == 1
fun Shape.cast(): Int {
    this as Circle
    return area()
}
class Node(val next: Node?)
fun receivers(a: Node, b: Node) {
    a.apply { next!! }
    b.apply { next?.next }
}
fun String?.orEmpty(): String = this ?: ""
class Holder(val p: String?)
fun plainDot(h: Holder?) {
    if (h?.p.orEmpty() == "x") h?.p
}
"#,
        crate::DiagnosticsConfig {
            only: vec![
                crate::Check::UnsafeCall,
                crate::Check::UnresolvedReference,
                crate::Check::UnnecessarySafeCall,
                crate::Check::SenselessComparison,
            ],
            ..crate::DiagnosticsConfig::default()
        },
        expect!["[unresolved-reference] 70: Unresolved reference `missing`"],
    );
}

#[test]
fn a_cast_to_a_type_parameter_after_a_smart_cast_is_not_judged() {
    // `this` is `Any & T` to the compiler after `require(this is T)`; this
    // model would see a `T` and call the cast useless.
    check_diagnostics(
        r#"
//- /app/b/Use.kt lang=2.3
package b
inline fun <reified T> Any.expect(): T {
    require(this is T)
    return this as T
}
"#,
        crate::DiagnosticsConfig {
            only: vec![crate::Check::UselessCast, crate::Check::UselessIsCheck],
            ..crate::DiagnosticsConfig::default()
        },
        expect![""],
    );
}

#[test]
fn values_passed_as_a_type_parameter_join_and_lambdas_dont_widen_it() {
    // `listOf(circle, square)`: each value is a lower bound, `T` is what
    // they share. A lambda's receiver (`apply` given a `Base.() -> Unit`)
    // is an upper bound: `T` stays the receiver's own class.
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b
interface Shape { fun area(): Int }
class Circle : Shape { override fun area() = 1 }
class Square : Shape { override fun area() = 2 }
fun total() = listOf(Circle(), Square()).first().area()
open class Base
class Derived : Base() { val own = 1 }
fun build(block: Base.() -> Unit): Int = Derived().apply(block).own
"#,
        crate::DiagnosticsConfig {
            only: vec![crate::Check::UnresolvedReference],
            experimental: true,
            ..crate::DiagnosticsConfig::default()
        },
        expect![""],
    );
}

#[test]
fn diagnostics_for_calls_nullability_and_when() {
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b

enum class Side { BUY, SELL }
class Order(val note: String?)
fun place(amount: Long, side: Side = Side.BUY) {}
fun use(order: Order, side: Side) {
    place()
    order.note.length
    when (side) { Side.BUY -> 1 }
    missing()
}
"#,
        crate::DiagnosticsConfig {
            experimental: true,
            ..crate::DiagnosticsConfig::default()
        },
        expect![[r#"
            [argument-mismatch] 7: No `place` takes these arguments
            [unsafe-call] 8: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `String?`
            [non-exhaustive-when] 9: `when` must be exhaustive: add the missing `Side.SELL` or an `else` branch | Add the missing branches: "; Side.SELL -> TODO()"
            [unused-expression] 9: This expression does nothing: its value is not used
            [unresolved-reference] 10: Unresolved reference `missing`"#]],
    );
}

/// The first completion items at `$0`: `label kind [import]`.
fn check_completions(fixture: &str, take: usize, expected: Expect) {
    let fixture = Fixture::with_mini_stdlib(fixture);
    let (file, offset) = fixture.cursor();
    let completions = analysis(&fixture).completions(file, offset).unwrap();
    let rendered: Vec<String> = completions
        .items
        .iter()
        .take(take)
        .map(|item| {
            let import = item
                .import
                .as_deref()
                .map(|import| format!(" +import {import}"))
                .unwrap_or_default();
            format!("{} {:?}{import}", item.label, item.kind)
        })
        .collect();
    expected.assert_eq(&rendered.join("\n"));
}

#[test]
fn completion_items_show_the_rest_of_their_signature_and_where_they_are_declared() {
    let details = |fixture: &str, labels: &[&str]| {
        let fixture = Fixture::with_mini_stdlib(fixture);
        let (file, offset) = fixture.cursor();
        let completions = analysis(&fixture).completions(file, offset).unwrap();
        labels
            .iter()
            .filter_map(|label| completions.items.iter().find(|item| item.label == *label))
            .map(|item| {
                format!(
                    "{}{}  | {}",
                    item.label,
                    item.label_detail.as_deref().unwrap_or(""),
                    item.label_description.as_deref().unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    expect![[r#"
        charge(amount: Long): Unit  | Account
        owner: String  | Account"#]]
    .assert_eq(&details(
        r#"
//- /app/b/Use.kt
package b
class Account(val owner: String) { fun charge(amount: Long): Unit {} }
fun use(account: Account) { account.$0 }
"#,
        &["charge", "owner"],
    ));
    expect![[r#"
        total: Int  | 
        helper(): Int  | b"#]]
    .assert_eq(&details(
        r#"
//- /app/b/Use.kt
package b
fun helper(): Int = 1
fun use() { val total = 1; total + $0 }
"#,
        &["total", "helper"],
    ));
}

/// semadex: of extensions with one name, the one for what the list holds.
#[test]
fn completion_offers_the_overload_for_the_elements() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/b/Use.kt
package b
fun Iterable<Byte>.total(): Byte = TODO()
fun Iterable<Int>.total(): Int = TODO()
fun Iterable<Number>.mean(): Double = TODO()
fun use(all: List<Int>) { all.$0 }
"#,
    );
    let (file, offset) = fixture.cursor();
    let completions = analysis(&fixture).completions(file, offset).unwrap();
    let detail = |label: &str| {
        let item = completions.items.iter().find(|item| item.label == label);
        item.and_then(|item| item.detail.clone())
            .unwrap_or_default()
    };
    assert!(
        detail("total").contains("Iterable<Int>"),
        "{}",
        detail("total")
    );
    assert!(detail("mean").contains("Iterable<Number>"));
}

#[test]
fn completion_in_an_argument_offers_the_parameters_by_name_and_resolves_documentation() {
    // `name = ` first for each parameter not passed by name yet; then what
    // the scope has. Resolving an item gives its declaration's KDoc.
    let fixture = r#"
//- /app/b/Use.kt
package b
/** Charges [amount] to an account. */
fun charge(amount: Long, currency: String, note: String = "") {}
fun use(account: Long) {
    charge(currency = "EUR", a$0)
}
"#;
    check_completions(
        fixture,
        4,
        expect![[r#"
            amount = NamedArgument
            account Variable
            Any Class
            Array Class"#]],
    );
    let fixture = Fixture::with_mini_stdlib(fixture);
    let (file, offset) = fixture.cursor();
    let completions = analysis(&fixture).completions(file, offset).unwrap();
    let named = completions
        .items
        .iter()
        .find(|item| item.label == "amount =")
        .unwrap();
    assert_eq!(named.insert_text(), "amount = ");
    // Before the `a`, nothing is typed: `charge` is offered too.
    let documentation = analysis(&fixture)
        .completion_documentation(file, offset - 1, "charge")
        .unwrap();
    // The whole signature, a parameter per line when long: the menu shows
    // what of it fits.
    assert_eq!(
        documentation.as_deref(),
        Some(
            "```kotlin\nfun charge(\n    amount: Long,\n    currency: String,\n    note: String = \"\",\n)\n```\n\n\
             ---\n\nCharges `amount` to an account.\n\n---\n\nin `b`"
        )
    );
    let documentation = analysis(&fixture)
        .completion_documentation(file, offset - 1, "account")
        .unwrap();
    assert_eq!(
        documentation, None,
        "a local has no declaration to document"
    );
}

#[test]
fn nothing_completes_what_is_not_known() {
    check_completions(
        r#"
//- /app/a/Use.kt
package a
fun <T> T.anything(): T = this
fun use() {
    item.$0
}
"#,
        6,
        expect![[""]],
    );
}

#[test]
fn completion_after_a_dot_offers_members_getters_and_extensions() {
    check_completions(
        r#"
//- /app/a/Store.java
package a;
public class Store {
    public String getTitle() { return null; }
}
//- /app/a/Account.kt
package a
open class Base { fun baseCall(): Int = 1 }
class Account(val owner: String) : Base() {
    fun close() {}
}
fun Account.describe(): String = owner
fun String.shout(): String = this
//- /app/b/Use.kt
package b
import a.Account
import a.Store
import a.describe
fun use(account: Account, store: Store) {
    val local = 1
    account.$0
}
"#,
        6,
        expect![[r#"
            owner Field
            close Method
            baseCall Method
            toString Method
            hashCode Method
            describe Function"#]],
    );
}

#[test]
fn member_completion_puts_own_properties_first_and_what_every_value_has_last() {
    // Declared functions first, an override of `toString` among them and
    // an inherited property: the order is the likelihood, not the text's.
    check_completions(
        r#"
//- /app/a/Rate.kt
package a
open class Quote(val source: String) {
    fun refresh() {}
}
class Rate(source: String) : Quote(source) {
    override fun toString(): String = "rate"
    fun convert(amount: Int): Int = amount
    val amount: Int = 1
    val currency: String = ""
}
//- /app/b/Use.kt
package b
import a.Rate
fun use(rate: Rate) {
    rate.$0
}
"#,
        8,
        expect![[r#"
            amount Field
            currency Field
            convert Method
            source Field
            refresh Method
            toString Method
            hashCode Method
            also Function"#]],
    );
}

#[test]
fn completion_of_a_name_offers_locals_then_scope_then_imports() {
    check_completions(
        r#"
//- /app/a/Money.kt
package a
class Money
class MoneyFormat
//- /app/b/Use.kt
package b
class Monitor
fun use(money: Int) {
    val moneyTotal = money + 1
    mon$0
}
"#,
        6,
        expect![[r#"
            moneyTotal Variable
            money Variable
            Monitor Class
            Money Class +import a.Money
            MoneyFormat Class +import a.MoneyFormat"#]],
    );
}

#[test]
fn completion_sees_the_scope_of_the_declaration_around_it_only() {
    let fixture = r#"
//- /app/b/Use.kt
package b
class Outer(val seed: Long, factor: Int) {
    val tripled = factor * 3
    var stored: Long = 0
        get() = fi$0
    inner class Inner(val depth: Int) {
        fun walk(step: Int) = de
    }
}
"#;
    check_completions(fixture, 1, expect!["field Variable"]);
    check_completions(
        &fixture
            .replace("get() = fi$0", "get() = field")
            .replace("= de\n", "= de$0\n"),
        1,
        expect!["depth Field"],
    );
}

#[test]
fn names_kotlin_reserves_are_written_in_backticks() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/b/Use.kt
package b
enum class Direction { `in`, out }
fun use(direction: Direction): Int {
    val `object` = 1
    obj$0
    return when (direction) { Direction.out -> 1 }
}
"#,
    );
    let (file, offset) = fixture.cursor();
    let completions = analysis(&fixture).completions(file, offset).unwrap();
    let object = completions
        .items
        .iter()
        .find(|item| item.label == "object")
        .expect("the local is offered");
    assert_eq!(object.insert_text(), "`object`");
    let diagnostics = analysis(&fixture)
        .diagnostics(file, &crate::DiagnosticsConfig::default())
        .unwrap();
    let fill = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.check == crate::Check::NonExhaustiveWhen)
        .and_then(|diagnostic| diagnostic.fixes.first())
        .expect("a fix for the when");
    assert_eq!(fill.edits[0].new_text, "; Direction.`in` -> TODO()");
}

#[test]
fn completion_in_a_type_offers_classes_only_and_sees_smart_casts_elsewhere() {
    check_completions(
        r#"
//- /app/a/Money.kt
package a
class Money
fun money(): Int = 1
//- /app/b/Use.kt
package b
fun use() {
    val price: Mo$0
}
"#,
        3,
        expect!["Money Class +import a.Money"],
    );
    check_completions(
        r#"
//- /app/b/Use.kt
package b
sealed class Shape
class Circle(val radius: Int) : Shape()
fun use(shape: Shape) {
    if (shape is Circle) {
        shape.ra$0
    }
}
"#,
        2,
        expect!["radius Field"],
    );
}

/// The signatures at `$0`, the active one marked `>` and its active
/// parameter in brackets.
fn check_signature_help(fixture: &str, expected: Expect) {
    let fixture = Fixture::with_mini_stdlib(fixture);
    let (file, offset) = fixture.cursor();
    let Some(help) = analysis(&fixture).signature_help(file, offset).unwrap() else {
        expected.assert_eq("none");
        return;
    };
    let rendered: Vec<String> = help
        .signatures
        .iter()
        .enumerate()
        .map(|(index, signature)| {
            let mut label = signature.label.clone();
            if index == help.active_signature
                && let Some((start, end)) = help
                    .active_parameter
                    .and_then(|active| signature.parameters.get(active))
            {
                label.insert(*end, ']');
                label.insert(*start, '[');
            }
            let marker = if index == help.active_signature {
                ">"
            } else {
                " "
            };
            format!("{marker} {label}")
        })
        .collect();
    expected.assert_eq(&rendered.join("\n"));
}

#[test]
fn signature_help_follows_the_argument_and_the_overloads() {
    let fixture = r#"
//- /app/b/Use.kt
package b
class Money(val amount: Long, val currency: String = "USD")
fun pay(amount: Long) {}
fun pay(amount: Long, note: String, vararg tags: String) {}
fun use() {
    CALL
}
"#;
    check_signature_help(
        &fixture.replace("CALL", "pay(1, \"x\", $0"),
        expect!["> pay(amount: Long, note: String, [vararg tags: String])"],
    );
    check_signature_help(
        &fixture.replace("CALL", "Money(currency = $0)"),
        expect!["> Money(amount: Long, [currency: String = …])"],
    );
    // Commas in characters, strings and comparisons don't separate
    // arguments — with the `)` typed and without.
    check_signature_help(
        &fixture.replace("CALL", "pay(1 < 2, ',', $0)"),
        expect![[r#"
              pay(amount: Long)
            > pay(amount: Long, note: String, [vararg tags: String])"#]],
    );
    check_signature_help(
        &fixture.replace("CALL", "pay(1 < 2, \"a,b\", $0"),
        expect![[r#"
              pay(amount: Long)
            > pay(amount: Long, note: String, [vararg tags: String])"#]],
    );
    check_signature_help(
        &fixture.replace("CALL", "pay($0)"),
        expect![[r#"
        > pay([amount: Long])
          pay(amount: Long, note: String, vararg tags: String)"#]],
    );
}

#[test]
fn the_declaration_of_an_actual_is_its_expect_and_of_anything_else_its_definition() {
    let fixture = r#"
//- /shared/common/a/Store.kt module=:shared set=commonMain
package a
expect fun storeUrl(): String?
fun plain(): Int = 1
//- /shared/jvm/a/Store.jvm.kt module=:shared set=jvmMain deps=:shared/commonMain
package a
actual fun storeUrl(): String? = null
fun use() = storeUrl() + plain()
"#;
    let declarations = |marker: &str, marked: &str| {
        let fixture = Fixture::parse(&fixture.replacen(marker, marked, 1));
        let (file, offset) = fixture.cursor();
        analysis(&fixture)
            .goto_declaration(file, offset)
            .unwrap()
            .iter()
            .map(|target| match target.file {
                crate::NavigationFile::Workspace(file) => {
                    let text = fixture.vfs.contents(file).unwrap();
                    let line = text[..target.focus_range.start as usize]
                        .matches('\n')
                        .count()
                        + 1;
                    format!("{}:{line}", fixture.vfs.path(file).display())
                }
                crate::NavigationFile::Library { .. } => "library".to_owned(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    // The `actual` declaration, and a call that resolves to it: its `expect`.
    expect!["/shared/common/a/Store.kt:2"].assert_eq(&declarations(
        "actual fun storeUrl",
        "actual fun store$0Url",
    ));
    expect!["/shared/common/a/Store.kt:2"]
        .assert_eq(&declarations("= storeUrl()", "= store$0Url()"));
    // An ordinary function: its definition.
    expect!["/shared/common/a/Store.kt:3"].assert_eq(&declarations("+ plain()", "+ pla$0in()"));
}

const HIERARCHY: &str = r#"
//- /app/b/Shapes.kt
package b
interface Shape
open class Polygon : Shape
class Square : Polygon()
class Circle : Shape
fun area(shape: Shape): Int = when (shape) { is Square -> side(); else -> 0 }
fun side(): Int = 1
fun report() = area(Square()) + area(Circle())
val total = area(Circle())
"#;

fn hierarchy_names(items: &[crate::HierarchyItem]) -> String {
    let mut names: Vec<&str> = items.iter().map(|item| item.target.name.as_str()).collect();
    names.sort();
    names.join(", ")
}

#[test]
fn the_type_hierarchy_has_direct_supertypes_and_workspace_subtypes() {
    let at = |marker: &str, marked: &str| {
        let fixture = Fixture::with_mini_stdlib(&HIERARCHY.replacen(marker, marked, 1));
        let (file, offset) = fixture.cursor();
        let analysis = analysis(&fixture);
        let prepared = analysis.prepare_type_hierarchy(file, offset).unwrap();
        let [item] = &prepared[..] else {
            panic!("one class: {prepared:?}");
        };
        let key = item.key.clone().unwrap();
        format!(
            "{}: supertypes [{}], subtypes [{}]",
            item.target.name,
            hierarchy_names(&analysis.supertypes(file, &key).unwrap()),
            hierarchy_names(&analysis.subtypes(file, &key).unwrap()),
        )
    };
    // A class's or an interface's implicit `Any` is one of its supertypes.
    expect!["Polygon: supertypes [Any, Shape], subtypes [Square]"]
        .assert_eq(&at("open class Polygon", "open class Poly$0gon"));
    expect!["Shape: supertypes [Any], subtypes [Circle, Polygon]"]
        .assert_eq(&at("interface Shape", "interface Sha$0pe"));
}

#[test]
fn the_call_hierarchy_groups_calls_by_caller_and_by_callee() {
    let fixture = Fixture::with_mini_stdlib(&HIERARCHY.replacen("fun area(", "fun ar$0ea(", 1));
    let (file, offset) = fixture.cursor();
    let analysis = analysis(&fixture);
    let prepared = analysis.prepare_call_hierarchy(file, offset).unwrap();
    let [area] = &prepared[..] else {
        panic!("one function: {prepared:?}");
    };
    let key = area.key.clone().unwrap();
    let render = |calls: Vec<crate::HierarchyCall>| {
        let mut rendered: Vec<String> = calls
            .iter()
            .map(|call| format!("{} x{}", call.item.target.name, call.ranges.len()))
            .collect();
        rendered.sort();
        rendered.join(", ")
    };
    expect!["report x2, total x1"].assert_eq(&render(analysis.incoming_calls(&key).unwrap()));
    expect!["side x1"].assert_eq(&render(analysis.outgoing_calls(&key).unwrap()));
}

const SIGNS: &str = r#"
//- /app/Signs.kt
class C(val n: Int) : Comparable<C> {
    operator fun plus(o: C) = o
    operator fun get(i: Int) = i
    operator fun set(i: Int, v: Int) {}
    operator fun component1() = 1
    operator fun contains(i: Int) = true
    operator fun iterator() = It()
    override operator fun compareTo(other: C) = 0
    operator fun rangeTo(o: C) = 1
    operator fun invoke(i: Int) = i
    operator fun unaryMinus() = this
    operator fun not() = this
    operator fun inc() = this
    operator fun getValue(a: Any?, b: Any?) = 1
    operator fun setValue(a: Any?, b: Any?, c: Int) {}
    operator fun minusAssign(i: Int) {}
    override fun equals(other: Any?) = true
}
class It { operator fun next() = 1; operator fun hasNext() = false }
data class P(val left: Int, val right: Int)
fun use(c: C) {
    println("${c + c} ${c[1]}")
    val (a) = c
    c[2] = 3
    c[4] += 5
    if (1 in c || 1 !in c) for (x in c) println(x)
    println(c < c); println(c..c); println(c(1)); println(-c); println(!c)
    var d = c
    d++
    ++d
    d += c
    c -= 1
    var z by c
    println(c == d)
    when (1) { in c -> {} }
    val (left, right) = P(1, 2)
    println(c + c + c)
}
"#;

#[test]
fn uses_by_a_sign_are_references_and_keep_the_name() {
    let mut lines = Vec::new();
    let fixture = Fixture::with_mini_stdlib(SIGNS);
    let analysis = analysis(&fixture);
    let file = fixture.file("/app/Signs.kt");
    let text = fixture.vfs.contents(file).unwrap().to_owned();
    for (at, _) in text.match_indices("operator fun ") {
        let start = at + "operator fun ".len();
        let end = start + text[start..].find('(').unwrap();
        let name = &text[start..end];
        let uses = analysis.references(file, start, false).unwrap();
        let uses: Vec<String> = uses
            .iter()
            .map(|used| {
                let start = used.range.start as usize;
                let line = text[..start].matches('\n').count() + 1;
                format!("{line} `{}`", &text[start..used.range.end as usize])
            })
            .collect();
        lines.push(format!("{name}: {}", uses.join(", ")));
        assert!(
            matches!(
                analysis.rename(file, start, "other").unwrap(),
                Err(crate::RenameError::CalledBySign { .. } | crate::RenameError::ReadOnly)
            ),
            "{name}"
        );
    }
    expect![[r#"
        plus: 22 `+`, 31 `+=`, 37 `+`, 37 `+`
        get: 22 `[`, 25 `[`
        set: 24 `[`, 25 `[`
        component1: 23 `a`
        contains: 26 `in`, 26 `in`, 35 `in`
        iterator: 26 `in`
        compareTo: 27 `<`
        rangeTo: 27 `..`
        invoke: 27 `(`
        unaryMinus: 27 `-`
        not: 27 `!`
        inc: 29 `++`, 30 `++`
        getValue: 33 `by`
        setValue: 33 `by`
        minusAssign: 32 `-=`
        next: 26 `in`
        hasNext: 26 `in`"#]]
    .assert_eq(&lines.join("\n"));
    // What a data class is given is taken apart, and may have another name.
    let left = text.find("left").unwrap();
    assert_eq!(analysis.references(file, left, false).unwrap().len(), 1);
    assert!(analysis.rename(file, left, "first").unwrap().is_ok());
    let plus = text.find("c + c").unwrap() + 2;
    let found = analysis.goto_definition(file, plus).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "plus");
}

#[test]
fn companion_and_object_invoke_calls_through_type_names_are_references() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/a/Types.kt
package a

class PrivateCtor private constructor(val n: Int) {
    companion object {
        operator fun invoke(s: String): PrivateCtor = PrivateCtor(s.length)
    }
}

class PublicCtor(val n: Int) {
    companion object {
        operator fun invoke(s: String): PublicCtor = PublicCtor(s.length)
    }
}

object Direct {
    operator fun invoke(s: String): Int = s.length
    operator fun invoke(block: () -> Int): Int = block()
}

class Outer {
    class Nested private constructor(val n: Int) {
        companion object {
            operator fun invoke(s: String): Nested = Nested(s.length)
        }
    }
}

class Holder {
    val runner: Direct = Direct
}

//- /app/b/Use.kt
package b

import a.Direct
import a.Holder
import a.Outer
import a.PrivateCtor
import a.PublicCtor

fun use(holder: Holder) {
    PrivateCtor("abc")
    a.PrivateCtor("def")
    PrivateCtor.Companion("ghi")
    PrivateCtor.invoke("jkl")
    PublicCtor(1)
    PublicCtor("abc")
    Direct("abc")
    Direct { 1 }
    Outer.Nested("abc")
    holder.runner("abc")
}
"#,
    );
    let analysis = analysis(&fixture);
    let types = fixture.file("/app/a/Types.kt");
    let use_file = fixture.file("/app/b/Use.kt");
    let types_text = fixture.vfs.contents(types).unwrap().to_owned();
    let use_text = fixture.vfs.contents(use_file).unwrap().to_owned();

    let uses_of = |snippet: &str| {
        let start = types_text.find(snippet).unwrap() + "operator fun ".len();
        let refs = analysis.references(types, start, false).unwrap();
        let mut out: Vec<String> = refs
            .iter()
            .map(|used| {
                let text = if used.file == use_file {
                    &use_text
                } else {
                    &types_text
                };
                let start = used.range.start as usize;
                let line = text[..start].matches('\n').count() + 1;
                let line_text = text.lines().nth(line - 1).unwrap().trim();
                format!(
                    "{line} `{}` ({line_text})",
                    &text[start..used.range.end as usize]
                )
            })
            .collect();
        out.sort();
        (start, out)
    };

    let (private_invoke, refs) = uses_of("operator fun invoke(s: String): PrivateCtor");
    assert_eq!(
        refs,
        vec![
            r#"10 `(` (PrivateCtor("abc"))"#,
            r#"11 `(` (a.PrivateCtor("def"))"#,
            r#"12 `(` (PrivateCtor.Companion("ghi"))"#,
            r#"13 `invoke` (PrivateCtor.invoke("jkl"))"#,
        ]
    );
    assert!(matches!(
        analysis.rename(types, private_invoke, "make").unwrap(),
        Err(crate::RenameError::CalledBySign { .. })
    ));
    let call_paren = use_text.find(r#"PrivateCtor("abc")"#).unwrap() + "PrivateCtor".len();
    let def = analysis.goto_definition(use_file, call_paren).unwrap();
    assert_eq!(def.len(), 1);
    assert_eq!(def[0].name, "invoke");

    let (_, refs) = uses_of("operator fun invoke(s: String): PublicCtor");
    assert_eq!(refs, vec![r#"15 `(` (PublicCtor("abc"))"#]);

    let (_, refs) = uses_of("operator fun invoke(s: String): Int");
    assert_eq!(
        refs,
        vec![
            r#"16 `(` (Direct("abc"))"#,
            r#"19 `(` (holder.runner("abc"))"#,
        ]
    );

    let (_, refs) = uses_of("operator fun invoke(block: () -> Int): Int");
    assert_eq!(refs, vec![r#"17 `{` (Direct { 1 })"#]);

    let (_, refs) = uses_of("operator fun invoke(s: String): Nested");
    assert_eq!(refs, vec![r#"18 `(` (Outer.Nested("abc"))"#]);
}

#[test]
fn callers_go_through_bases_and_constructors() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/Family.kt
interface I { fun run(): Int }
open class J : I { override fun run(): Int = 1 }
class K : J() { override fun run(): Int = 1 }
class O : I { override fun run(): Int = 1 }
fun through(i: I) = i.run()
fun direct(j: J) = j.run()
fun k(j: K) = j.run()
fun o(j: O) = j.run()
open class Q(val n: Int) {
    constructor() : this(0)
    var size: Int = 1
        get() = field
    init { println(R()) }
}
class R : Q(1)
class S : Q { constructor() : super() }
fun make() = Q(2)
fun ref() = ::Q
fun type(q: Q) = q.size
enum class E(val q: Int) { A(1), B(2) }
"#,
    );
    let analysis = analysis(&fixture);
    let file = fixture.file("/app/Family.kt");
    let text = fixture.vfs.contents(file).unwrap().to_owned();
    let mut lines = Vec::new();
    for (place, word) in [
        ("interface I", "run"),
        ("class J", "run"),
        ("class K", "run"),
        ("class O", "run"),
        ("class Q", "Q"),
        ("constructor()", "constructor"),
        ("var size", "size"),
        ("class R", "R"),
        ("class E", "E"),
    ] {
        let line = text.find(place).unwrap();
        let offset = line + text[line..].find(word).unwrap();
        let prepared = analysis.prepare_call_hierarchy(file, offset).unwrap();
        let [item] = &prepared[..] else {
            panic!("{place}: {prepared:?}");
        };
        let calls = analysis.incoming_calls(item.key.as_ref().unwrap());
        let calls: Vec<String> = calls
            .unwrap()
            .iter()
            .map(|call| format!("{} x{}", call.item.target.name, call.ranges.len()))
            .collect();
        lines.push(format!("{place}, {word}: {}", calls.join(", ")));
    }
    expect![[r#"
        interface I, run: through x1, direct x1, k x1, o x1
        class J, run: through x1, direct x1, k x1
        class K, run: through x1, direct x1, k x1
        class O, run: through x1, o x1
        class Q, Q: Q x1, R x1, S x1, make x1, ref x1
        constructor(), constructor: S x1, ref x1
        var size, size: type x1
        class R, R: Q x1
        class E, E: E x2"#]]
    .assert_eq(&lines.join("\n"));
    let j = text.find("run(): Int = 1").unwrap();
    assert_eq!(analysis.references(file, j, false).unwrap().len(), 3);
}

#[test]
fn a_moved_operator_is_imported_where_only_its_sign_is() {
    let fixture = r#"
//- /app/a/Ops.kt root=/app
package a
class V
operator fun V.plus(o: V) = o
//- /app/a/Use.kt root=/app
package a
fun use(v: V) = v + v
"#;
    expect![[r#"
        /app/a/Ops.kt:
        package b
        class V
        operator fun V.plus(o: V) = o

        /app/a/Use.kt:
        package a

        import b.V
        import b.plus
        fun use(v: V) = v + v
    "#]]
    .assert_eq(&files_after_rename(
        fixture,
        &[("/app/a/Ops.kt", "Ops", "b")],
    ));
}

#[test]
fn an_expect_and_its_actuals_are_one_declaration_for_references_rename_and_implementation() {
    // The overload taking a region, an ordinary namesake and another
    // module's `actual` must stay out.
    let fixture = r#"
//- /shared/common/a/Store.kt module=:shared set=commonMain
package a
expect fun storeUrl(): String?
expect fun storeUrl(region: Int): String?
//- /shared/ios/a/Store.ios.kt module=:shared set=iosMain deps=:shared/commonMain
package a
actual fun storeUrl(): String? = null
actual fun storeUrl(region: Int): String? = null
//- /shared/jvm/a/Store.jvm.kt module=:shared set=jvmMain deps=:shared/commonMain
package a
actual fun storeUrl(): String? = null
actual fun storeUrl(region: Int): String? = null
//- /shared/jvm/c/Store.kt module=:shared set=jvmMain deps=:shared/commonMain
package c
fun storeUrl(): String? = null
//- /other/a/Store.kt module=:other
package a
actual fun storeUrl(): String? = null
//- /shared/common/b/Use.kt module=:shared set=commonMain
package b
import a.storeUrl
fun use() = storeUrl()
"#;
    let marked =
        Fixture::parse(&fixture.replace("fun use() = storeUrl()", "fun use() = store$0Url()"));
    let (file, offset) = marked.cursor();
    let lines = |ranges: Vec<(FileId, u32)>| {
        let mut rendered: Vec<String> = ranges
            .iter()
            .map(|(file, start)| {
                let text = marked.vfs.contents(*file).unwrap();
                let line = text[..*start as usize].matches('\n').count() + 1;
                format!("{}:{line}", marked.vfs.path(*file).display())
            })
            .collect();
        rendered.sort();
        rendered.join("\n")
    };

    let implementations = analysis(&marked).goto_implementation(file, offset).unwrap();
    expect![[r#"
        /shared/ios/a/Store.ios.kt:2
        /shared/jvm/a/Store.jvm.kt:2"#]]
    .assert_eq(&lines(
        implementations
            .iter()
            .filter_map(|target| match target.file {
                crate::NavigationFile::Workspace(file) => Some((file, target.focus_range.start)),
                crate::NavigationFile::Library { .. } => None,
            })
            .collect(),
    ));

    let references = analysis(&marked).references(file, offset, true).unwrap();
    expect![[r#"
        /shared/common/a/Store.kt:2
        /shared/common/b/Use.kt:2
        /shared/common/b/Use.kt:3
        /shared/ios/a/Store.ios.kt:2
        /shared/jvm/a/Store.jvm.kt:2"#]]
    .assert_eq(&lines(
        references
            .iter()
            .map(|found| (found.file, found.range.start))
            .collect(),
    ));

    let change = analysis(&marked)
        .rename(file, offset, "storeLink")
        .unwrap()
        .unwrap();
    let renamed: Vec<(FileId, u32)> = change
        .edits
        .iter()
        .flat_map(|(file, edits)| edits.iter().map(|edit| (*file, edit.range.start)))
        .collect();
    expect![[r#"
        /shared/common/a/Store.kt:2
        /shared/common/b/Use.kt:2
        /shared/common/b/Use.kt:3
        /shared/ios/a/Store.ios.kt:2
        /shared/jvm/a/Store.jvm.kt:2"#]]
    .assert_eq(&lines(renamed));
}

#[test]
fn a_constructor_property_is_one_symbol_from_its_declaration_and_every_use() {
    let fixture = r#"
//- /app/a/Switches.kt
package a
class Switches(
    val enabled: Boolean,
    val fallback: Boolean = enabled,
) {
    val shown = enabled
    fun check(): Boolean = enabled
}
class Other(val enabled: Boolean)
fun plain(enabled: Boolean) = enabled
//- /app/b/Use.kt
package b
import a.Switches
fun use(switches: Switches, other: a.Other): Boolean {
    val made = Switches(enabled = true)
    return switches.enabled && other.enabled && made.enabled
}
"#;
    // Each cursor is the `nth` `enabled` of the file; all mean one symbol.
    let cursors = [
        ("/app/a/Switches.kt", 1),
        ("/app/a/Switches.kt", 3),
        ("/app/a/Switches.kt", 4),
        ("/app/b/Use.kt", 2),
    ];
    for (path, nth) in cursors {
        let marked = Fixture::with_mini_stdlib(&mark_nth(fixture, path, "enabled", nth));
        let (file, offset) = marked.cursor();
        let found = analysis(&marked).references(file, offset, true).unwrap();
        let mut lines: Vec<String> = found
            .iter()
            .map(|range| {
                let text = marked.vfs.contents(range.file).unwrap();
                let line = text[..range.range.start as usize].matches('\n').count() + 1;
                format!("{}:{line}", marked.vfs.path(range.file).display())
            })
            .collect();
        lines.sort();
        expect![[r#"
            /app/a/Switches.kt:3
            /app/a/Switches.kt:4
            /app/a/Switches.kt:6
            /app/a/Switches.kt:7
            /app/b/Use.kt:4
            /app/b/Use.kt:5
            /app/b/Use.kt:5"#]]
        .assert_eq(&lines.join("\n"));
    }
}

/// `fixture` with `$0` before the `nth` (1-based) occurrence of `word` in
/// the file at `path`.
fn mark_nth(fixture: &str, path: &str, word: &str, nth: usize) -> String {
    let file_start = fixture.find(&format!("//- {path}\n")).unwrap();
    let mut position = file_start;
    for _ in 0..nth {
        position = fixture[position..].find(word).unwrap() + position + 1;
    }
    let at = position - 1;
    format!("{}$0{}", &fixture[..at], &fixture[at..])
}

#[test]
fn references_skip_a_namesake_and_rename_edits_every_file() {
    let fixture = r#"
//- /app/a/Money.kt
package a
class Money(val amount: Long) {
    fun add(other: Money): Money = Money(amount + other.amount)
}
//- /app/c/Money.kt
package c
class Money
//- /app/b/Use.kt
package b
import a.Money
fun use(money: Money, other: c.Money): Long {
    val total = money.add(money).amount
    return total + total
}
"#;
    let render = |fixture: &Fixture, ranges: Vec<crate::FileRange>| {
        ranges
            .iter()
            .map(|range| {
                let text = fixture.vfs.contents(range.file).unwrap();
                let line = text[..range.range.start as usize].matches('\n').count() + 1;
                format!("{}:{line}", fixture.vfs.path(range.file).display())
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let marked =
        Fixture::with_mini_stdlib(&fixture.replace("class Money(val", "class Mo$0ney(val"));
    let (file, offset) = marked.cursor();
    let found = analysis(&marked).references(file, offset, true).unwrap();
    expect![[r#"
        /app/a/Money.kt:2
        /app/a/Money.kt:3
        /app/a/Money.kt:3
        /app/a/Money.kt:3
        /app/b/Use.kt:2
        /app/b/Use.kt:3"#]]
    .assert_eq(&render(&marked, found));

    let local = Fixture::with_mini_stdlib(&fixture.replace("val total", "val to$0tal"));
    let (file, offset) = local.cursor();
    let change = analysis(&local)
        .rename(file, offset, "sum")
        .unwrap()
        .unwrap();
    let edits: usize = change.edits.iter().map(|(_, edits)| edits.len()).sum();
    assert_eq!(edits, 3, "{change:?}");
    assert_eq!(
        analysis(&local).rename(file, offset, "fun").unwrap(),
        Err(crate::RenameError::InvalidName("fun".to_owned()))
    );

    let java = Fixture::with_mini_stdlib(
        r#"
//- /app/a/Clock.java
package a;
public class Clock { public static long now() { return 0; } }
//- /app/b/Use.kt
package b
fun use() = a.Clock.no$0w()
"#,
    );
    let (file, offset) = java.cursor();
    assert_eq!(
        analysis(&java).rename(file, offset, "later").unwrap(),
        Err(crate::RenameError::ReadOnly)
    );
    assert!(matches!(
        analysis(&java).rename(file, offset, "fun").unwrap(),
        Err(crate::RenameError::ReadOnly)
    ));

    let backing_field = Fixture::with_mini_stdlib(
        r#"
//- /app/b/Use.kt
package b
class Account {
    var balance: Long = 0
        set(value) { fie$0ld = value }
}
"#,
    );
    let (file, offset) = backing_field.cursor();
    assert_eq!(
        analysis(&backing_field)
            .rename(file, offset, "stored")
            .unwrap(),
        Err(crate::RenameError::NothingToRename)
    );
}

/// The Java engine changes the Java files.
#[test]
fn renaming_a_member_with_java_overrides_changes_the_kotlin_files() {
    let source = |at: &str| {
        let text = r#"
//- /app/a/Payments.kt
package a
interface Payment { fun settle(times: Int) }
class Cash : JavaPayment() { override fun settle(times: Int) {} }
class Task : JavaTask() { override fun work() {} }
fun use(payment: JavaPayment, task: JavaTask) { payment.settle(1); task.work() }
//- /app/a/JavaPayment.java
package a;
public class JavaPayment implements Payment { public void settle(int times) {} }
//- /app/a/JavaTask.java
package a;
public abstract class JavaTask { public abstract void work(); }
"#;
        Fixture::with_mini_stdlib(&text.replacen(at, &format!("{at}$0"), 1))
    };
    let renamed = |at: &str| {
        let fixture = source(at);
        let (file, offset) = fixture.cursor();
        let change = analysis(&fixture).rename(file, offset, "done").unwrap()?;
        let [(changed, edits)] = &change.edits[..] else {
            panic!("{:?}", change.edits);
        };
        assert_eq!(*changed, file);
        let text = fixture.vfs.contents(file).unwrap();
        let line =
            |edit: &crate::TextEdit| text[..edit.range.start as usize].matches('\n').count() + 1;
        let mut lines: Vec<usize> = edits.iter().map(line).collect();
        lines.sort_unstable();
        Ok::<_, crate::RenameError>(lines)
    };
    assert_eq!(renamed("interface Payment { fun settle"), Ok(vec![2, 3, 5]));
    assert_eq!(
        renamed("JavaPayment() { override fun settle"),
        Ok(vec![2, 3, 5])
    );
    assert_eq!(renamed("override fun work"), Ok(vec![4, 5]));
}

#[test]
fn renaming_a_member_renames_its_overrides_and_what_it_overrides() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/a/Payments.kt
package a
interface Payment { fun settle() }
open class Card : Payment {
    override fun settle() {}
    fun settle(times: Int) {}
}
class Gold : Card() { override fun settle() {} }
class Cash : Payment { override fun sett$0le() {} }
//- /app/b/Use.kt
package b
import a.Card
import a.Payment
fun use(payment: Payment, card: Card) {
    payment.settle()
    card.settle()
    card.settle(2)
}
"#,
    );
    let (file, offset) = fixture.cursor();
    let change = analysis(&fixture)
        .rename(file, offset, "complete")
        .unwrap()
        .unwrap();
    let mut renamed: Vec<String> = Vec::new();
    for (file, edits) in &change.edits {
        let text = fixture.vfs.contents(*file).unwrap();
        for edit in edits {
            let line = text[..edit.range.start as usize].matches('\n').count() + 1;
            renamed.push(format!("{}:{line}", fixture.vfs.path(*file).display()));
        }
    }
    renamed.sort();
    // Every declaration and call of the parameterless `settle`; not the
    // overload taking `times`.
    expect![[r#"
        /app/a/Payments.kt:2
        /app/a/Payments.kt:4
        /app/a/Payments.kt:7
        /app/a/Payments.kt:8
        /app/b/Use.kt:5
        /app/b/Use.kt:6"#]]
    .assert_eq(&renamed.join("\n"));
}

#[test]
fn semantic_tokens_tell_properties_locals_parameters_and_classes_apart() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/b/Use.kt
package b
const val LIMIT = 10
class Account(val owner: String) {
    companion object { val ZERO = 0 }
    var balance: Long = 0
        set(value) { field = value }
    val twice: (Int) -> Int = { it }
    fun describe(prefix: String): String {
        val label = prefix + owner
        return label
    }
}
"#,
    );
    expect![[r#"
        LIMIT Property declaration,readonly,static
        Account Class declaration
        owner Property declaration,readonly
        String Class defaultLibrary
        ZERO Property declaration,readonly,static
        balance Property declaration,mutable
        Long Class defaultLibrary
        value Parameter declaration,readonly
        field Variable mutable
        value Parameter readonly
        twice Property declaration,readonly
        Int Class defaultLibrary
        Int Class defaultLibrary
        it Parameter readonly
        describe Method declaration
        prefix Parameter declaration,readonly
        String Class defaultLibrary
        String Class defaultLibrary
        label Variable declaration,readonly
        prefix Parameter readonly
        owner Property readonly
        label Variable readonly"#]]
    .assert_eq(&rendered_tokens(&fixture, "/app/b/Use.kt"));
}

#[test]
fn semantic_tokens_mark_annotation_names_as_decorators() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/a/Marks.kt
package a
annotation class Enable(val value: Any)
annotation class Plain
//- /app/b/Use.kt
@file:a.Plain
package b
import a.Enable
import a.Plain
@Plain
@Enable(Enable::class)
class Config(@param:Enable(Plain::class) val limit: Int) {
    @a.Plain fun run(): Enable? = null
}
"#,
    );
    expect![[r#"
        Plain Decorator 
        Plain Decorator 
        Enable Decorator 
        Enable Interface 
        Config Class declaration
        Enable Decorator 
        Plain Interface 
        limit Property declaration,readonly
        Int Class defaultLibrary
        Plain Decorator 
        run Method declaration
        Enable Interface "#]]
    .assert_eq(&rendered_tokens(&fixture, "/app/b/Use.kt"));
}

/// `text kind modifiers` per semantic token of the file at `path`.
fn rendered_tokens(fixture: &Fixture, path: &str) -> String {
    let file = fixture.file(path);
    let text = fixture.vfs.contents(file).unwrap().clone();
    let tokens = analysis(fixture).semantic_tokens(file).unwrap();
    let rendered: Vec<String> = tokens
        .iter()
        .map(|token| {
            let names: Vec<&str> = crate::TokenModifiers::NAMES
                .iter()
                .enumerate()
                .filter(|(bit, _)| token.modifiers.0 & (1 << bit) != 0)
                .map(|(_, name)| *name)
                .collect();
            format!(
                "{} {:?} {}",
                &text[token.range.start as usize..token.range.end as usize],
                token.kind,
                names.join(",")
            )
        })
        .collect();
    rendered.join("\n")
}

#[test]
fn folding_covers_multi_line_bodies_imports_and_comments_once() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/b/Use.kt
package b

import kotlin.collections.List
import kotlin.collections.Map

/*
 * About this file.
 */
class Account {
    fun one() = 1
    fun describe(): String {
        return "x"
    }
}
"#,
    );
    let file = fixture.file("/app/b/Use.kt");
    let text = fixture.vfs.contents(file).unwrap().clone();
    let line = |offset: u32| text[..offset as usize].matches('\n').count() + 1;
    let folds: Vec<String> = analysis(&fixture)
        .folding_ranges(file)
        .unwrap()
        .iter()
        .map(|fold| {
            format!(
                "{:?} {}-{}",
                fold.kind,
                line(fold.range.start),
                line(fold.range.end)
            )
        })
        .collect();
    expect![[r#"
        Imports 3-4
        Comment 6-8
        Region 9-14
        Region 11-13"#]]
    .assert_eq(&folds.join("\n"));
}

#[test]
fn a_non_exhaustive_when_gets_its_missing_branches_added() {
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b

enum class Side { BUY, SELL, HOLD }
fun use(side: Side): Int {
    return when (side) {
        Side.BUY -> 1
    }
}
fun inline(side: Side) = when (side) { Side.BUY -> 1; Side.SELL -> 2 }
"#,
        crate::DiagnosticsConfig::default(),
        expect![[r#"
            [non-exhaustive-when] 5: `when` must be exhaustive: add the missing `Side.SELL`, `Side.HOLD` or an `else` branch | Add the missing branches: "        Side.SELL -> TODO()\n        Side.HOLD -> TODO()\n"
            [non-exhaustive-when] 9: `when` must be exhaustive: add the missing `Side.HOLD` or an `else` branch | Add the missing branches: "; Side.HOLD -> TODO()""#]],
    );
}

#[test]
fn a_type_check_the_grammar_splits_is_left_alone() {
    // At the end of a file the grammar reads `this is Result.Resolved` as
    // `(this is Result).Resolved`: a check the type `Result` would decide.
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b
sealed interface Result {
    data class Resolved(val data: String) : Result
    data object NotFound : Result
}
fun Result.dataOrNull(): String? = when (this) {
    is Result.Resolved -> data
    else -> null
}
fun Result.isResolved(): Boolean = this is Result.Resolved
"#,
        crate::DiagnosticsConfig {
            only: vec![crate::Check::UselessIsCheck],
            ..crate::DiagnosticsConfig::default()
        },
        expect![[r#""#]],
    );
}

#[test]
fn a_file_opened_before_the_workspace_loads_is_analysed_without_a_model() {
    let text = "package app\nclass Shop(val name: String) {\n    fun label() = name.length\n}\nfun use(shop: Shop) = shop.name.length\n";
    let mut vfs = vfs::Vfs::default();
    let file = vfs.set_contents(std::path::Path::new("/app/Shop.kt"), Some(text.into()));
    let mut host = crate::AnalysisHost::default();
    host.apply_change(vec![hir::FileChange {
        file,
        text: Some(text.into()),
        language: hir::Language::Kotlin,
        role: hir::FileRole::Outside,
        directory_package: None,
    }]);
    let analysis = host.analysis();
    // Every check, not only syntax: whatever asks before the model loads
    // sees a workspace without source sets.
    let diagnostics = analysis
        .diagnostics(file, &crate::DiagnosticsConfig::default())
        .unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    analysis.semantic_tokens(file).unwrap();
    analysis.document_symbols(file).unwrap();
}

/// The ranges "expand selection" grows through from `$0`, one per line.
fn check_selection(fixture: &str, expected: Expect) {
    let fixture = Fixture::parse(fixture);
    let (file, offset) = fixture.cursor();
    let text = fixture.vfs.contents(file).unwrap().clone();
    let ranges = analysis(&fixture)
        .selection_ranges(file, &[offset])
        .unwrap()
        .remove(0);
    for pair in ranges.windows(2) {
        assert!(pair[1].contains_range(pair[0]) && pair[1] != pair[0]);
    }
    let described: Vec<String> = ranges
        .iter()
        .map(|range| text[range.as_range()].replace('\n', "⏎"))
        .take_while(|selected| !selected.starts_with("package"))
        .collect();
    expected.assert_eq(&described.join("\n"));
}

#[test]
fn selection_grows_from_the_word_through_what_brackets_hold_to_the_declaration() {
    check_selection(
        r#"
//- /app/b/Use.kt
package b

fun total(prices: List<Int>): Int {
    return prices.sumOf { price -> price * 2 } + 1
}
"#
        .replace("price * 2", "pri$0ce * 2")
        .as_str(),
        expect![[r#"
            price
            price * 2
            price -> price * 2
            { price -> price * 2 }
            prices.sumOf { price -> price * 2 }
            prices.sumOf { price -> price * 2 } + 1
            return prices.sumOf { price -> price * 2 } + 1
            {⏎    return prices.sumOf { price -> price * 2 } + 1⏎}
            fun total(prices: List<Int>): Int {⏎    return prices.sumOf { price -> price * 2 } + 1⏎}"#]],
    );
}

#[test]
fn selection_at_a_words_end_starts_with_the_word_and_takes_a_strings_contents() {
    check_selection(
        r#"
//- /app/b/Use.kt
package b

val greeting = listOf("hello there", name$0)
"#,
        expect![[r#"
            name
            "hello there", name
            ("hello there", name)
            listOf("hello there", name)
            val greeting = listOf("hello there", name)"#]],
    );
    check_selection(
        r#"
//- /app/b/Use.kt
package b

val greeting = "hello th$0ere"
"#,
        expect![[r#"
            there
            hello there
            "hello there"
            val greeting = "hello there""#]],
    );
}

/// `line: kind` for each lens of `path`'s file.
fn lenses_of(fixture: &Fixture, path: &str) -> String {
    let file = fixture.file(path);
    let text = fixture.vfs.contents(file).unwrap().clone();
    let lenses = analysis(fixture).code_lenses(file).unwrap();
    lenses
        .iter()
        .map(|lens| {
            let name = &text[lens.range.as_range()];
            match &lens.kind {
                crate::CodeLensKind::References => format!("{name}: references"),
                crate::CodeLensKind::Overridden => format!("{name}: overridden"),
                crate::CodeLensKind::Implementations => format!("{name}: implementations"),
                crate::CodeLensKind::RunTests { target, filter } => {
                    format!("{name}: run {target:?} {filter}")
                }
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn test_lenses_are_on_functions_annotated_as_tests_and_the_classes_holding_them() {
    let fixture = Fixture::parse(
        r#"
//- /lib/org/junit/jupiter/api/Test.kt
package org.junit.jupiter.api

annotation class Test
//- /app/fake/Test.kt
package app.fake

annotation class Test
//- /app/orders/OrderTest.kt
package app.orders

import org.junit.jupiter.api.Test

class OrderTest {
    @Test
    fun `creates an order`() {}

    fun helper() {}

    class Refunds {
        @org.junit.jupiter.api.Test
        fun refundsInFull() {}
    }
}

val shared = 1
//- /app/orders/Lookalike.kt
package app.orders

import app.fake.Test

class Lookalike {
    @Test
    fun notATest() {}
}
//- /app/orders/WithoutJUnit.kt
package app.orders

import kotlin.test.Test as KotlinTest

class WithoutJUnit {
    @KotlinTest
    fun runsWithoutTheLibrary() {}
}
"#,
    );
    expect![[r#"
        OrderTest: run Class app.orders.OrderTest
        OrderTest: references
        `creates an order`: run Function app.orders.OrderTest.creates an order
        `creates an order`: references
        helper: references
        Refunds: run Class app.orders.OrderTest$Refunds
        Refunds: references
        refundsInFull: run Function app.orders.OrderTest$Refunds.refundsInFull
        refundsInFull: references
        shared: references"#]]
    .assert_eq(&lenses_of(&fixture, "/app/orders/OrderTest.kt"));
    expect![[r#"
        Lookalike: references
        notATest: references"#]]
    .assert_eq(&lenses_of(&fixture, "/app/orders/Lookalike.kt"));
    expect![[r#"
        WithoutJUnit: run Class app.orders.WithoutJUnit
        WithoutJUnit: references
        runsWithoutTheLibrary: run Function app.orders.WithoutJUnit.runsWithoutTheLibrary
        runsWithoutTheLibrary: references"#]]
    .assert_eq(&lenses_of(&fixture, "/app/orders/WithoutJUnit.kt"));
}

#[test]
fn hover_shows_a_java_declaration_as_java() {
    let fixture = Fixture::parse(
        r#"
//- /app/a/Metrics.java
package a;
import java.util.List;
import java.util.Map;
public abstract class Metrics {
    protected Metrics(int capacity) {}
    public static String join(String separator, String... parts) { return ""; }
    public abstract void success(long durationMs, String operation, String result, String tenant, String region);
    private final Map<String, List<? extends Number>> recorded = null;
}
//- /app/b/Use.kt
package b
import a.Metrics
fun use(metrics: Metrics) {
    Metrics.join(",", "a")
    metrics.success(1, "a", "b", "c", "d")
}
"#,
    );
    let file = fixture.file("/app/b/Use.kt");
    let text = fixture.vfs.contents(file).unwrap().clone();
    let hover_of = |name: &str| {
        let offset = text.find(name).unwrap() + 1;
        analysis(&fixture)
            .hover(file, offset)
            .unwrap()
            .unwrap()
            .markdown
    };
    expect![[r#"
        ```java
        static String join(String separator, String... parts)
        ```

        ---

        in `a.Metrics`"#]]
    .assert_eq(&hover_of("join("));
    // Long, with several parameters: a parameter per line.
    expect![[r#"
        ```java
        abstract void success(
            long durationMs,
            String operation,
            String result,
            String tenant,
            String region
        )
        ```

        ---

        in `a.Metrics`"#]]
    .assert_eq(&hover_of("success("));
}

#[test]
fn the_declaration_of_an_override_is_what_it_overrides_directly() {
    // The nearest in each supertype branch, nearest first: `Square.area`
    // declares `Polygon.area`, not `Shape.area` that one overrides; `name`
    // both interfaces' (two branches); a use the same as the declaration;
    // an overload or a member overriding nothing, itself.
    let fixture = r#"
//- /app/a/Shapes.kt
package a
interface Shape { fun area(): Double; val name: String }
interface Named { val name: String }
abstract class Polygon : Shape { override fun area(): Double = 0.0 }
class Square : Polygon(), Named {
    override fun area(): Double = 1.0
    override val name: String = "square"
    fun area(scale: Double): Double = scale
    fun side(): Double = 1.0
}
//- /app/b/Use.kt
package b
import a.Square
fun use(square: Square) = square.area() + square.side()
"#;
    let declarations = |marker: &str, marked: &str| {
        let fixture = Fixture::parse(&fixture.replacen(marker, marked, 1));
        let (file, offset) = fixture.cursor();
        let analysis = analysis(&fixture);
        let lines = |targets: Vec<crate::NavigationTarget>| -> String {
            targets
                .iter()
                .map(|target| match target.file {
                    crate::NavigationFile::Workspace(file) => {
                        let text = fixture.vfs.contents(file).unwrap();
                        let line = text[..target.focus_range.start as usize]
                            .matches('\n')
                            .count()
                            + 1;
                        format!(
                            "{}:{line} {}",
                            fixture.vfs.path(file).display(),
                            target.name
                        )
                    }
                    crate::NavigationFile::Library { .. } => "library".to_owned(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let declared = lines(analysis.goto_declaration(file, offset).unwrap());
        let super_members = lines(analysis.goto_super(file, offset).unwrap());
        format!("{declared} | super: {super_members}")
    };
    assert_eq!(
        declarations(
            "override fun area(): Double = 1.0",
            "override fun ar$0ea(): Double = 1.0"
        ),
        "/app/a/Shapes.kt:4 area | super: /app/a/Shapes.kt:4 area"
    );
    assert_eq!(
        declarations(
            "override val name: String = \"square\"",
            "override val na$0me: String = \"square\""
        ),
        // `Named` is a direct supertype; `Shape`, through `Polygon`.
        "/app/a/Shapes.kt:3 name, /app/a/Shapes.kt:2 name | super: /app/a/Shapes.kt:3 name, /app/a/Shapes.kt:2 name"
    );
    assert_eq!(
        declarations("square.area()", "square.ar$0ea()"),
        "/app/a/Shapes.kt:4 area | super: /app/a/Shapes.kt:4 area"
    );
    assert_eq!(
        declarations("fun area(scale", "fun ar$0ea(scale"),
        "/app/a/Shapes.kt:8 area | super: "
    );
    assert_eq!(
        declarations("square.side()", "square.si$0de()"),
        "/app/a/Shapes.kt:9 side | super: "
    );
}

#[test]
fn hierarchy_lenses_are_over_overrides_and_what_can_be_implemented() {
    // ↑ over each override; ↓ over interfaces, abstract, open and sealed
    // classes and their abstract, open or interface members, and overrides
    // in an open class not made final — not over a final class's members,
    // a private one, nor a final override.
    let fixture = Fixture::parse(
        r#"
//- /app/a/Shapes.kt
package a
interface Shape { fun area(): Double }
abstract class Polygon : Shape {
    abstract val sides: Int
    override fun area(): Double = 0.0
    private fun secret() = 1
    fun plain() = 2
}
open class Box : Polygon() {
    override val sides: Int = 4
    final override fun area(): Double = 1.0
}
class Square : Polygon() { override val sides: Int = 4 }
sealed class Result
"#,
    );
    let hierarchy: Vec<String> = lenses_of(&fixture, "/app/a/Shapes.kt")
        .lines()
        .filter(|line| !line.ends_with(": references"))
        .map(str::to_owned)
        .collect();
    expect![[r#"
        Shape: implementations
        area: implementations
        Polygon: implementations
        sides: implementations
        area: overridden
        area: implementations
        Box: implementations
        sides: overridden
        sides: implementations
        area: overridden
        sides: overridden
        Result: implementations"#]]
    .assert_eq(&hierarchy.join("\n"));
}

#[test]
fn workspace_symbols_find_library_classes_once_and_only_closely() {
    let Some(jar) = newest_cached_stdlib() else {
        eprintln!("skipped: no kotlin-stdlib in the Gradle cache");
        return;
    };
    let mut fixture =
        Fixture::parse("\n//- /app/b/Use.kt\npackage b\nclass PairUp\nfun pairwise() = 1\n");
    // The same library twice (two versions of one, say): each class once.
    let library = || base_db::LibrarySource {
        archive: jar.clone(),
        kind: base_db::ArchiveKind::Jar,
        sources: None,
    };
    let indexed = hir::index_library(&library()).unwrap();
    fixture.database.set_libraries(
        vec![(library(), indexed.clone()), (library(), indexed)],
        vec![vec![0, 1]],
        None,
    );
    let analysis = analysis(&fixture);
    let found = |query: &str| -> Vec<String> {
        analysis
            .workspace_symbols(query, 100, crate::LibraryReading::Now)
            .unwrap()
            .into_iter()
            .filter_map(crate::FoundSymbol::located)
            .map(|target| {
                let place = match target.file {
                    crate::NavigationFile::Workspace(_) => "workspace",
                    crate::NavigationFile::Library { .. } => "library",
                };
                format!(
                    "{} {} ({place})",
                    target.container.as_deref().unwrap_or(""),
                    target.name
                )
            })
            .collect()
    };
    // The workspace's first; then the library's class, once; `listOf`-like
    // functions are no classes, and a subsequence (`PaUp`) is too loose.
    assert_eq!(
        found("Pair"),
        [
            "b PairUp (workspace)",
            "b pairwise (workspace)",
            "kotlin Pair (library)"
        ]
    );
    assert_eq!(
        found("ArrayDeq"),
        ["kotlin.collections ArrayDeque (library)"]
    );
    assert_eq!(found("listOf"), Vec::<String>::new());
    // Too short to search the libraries.
    assert_eq!(
        found("Pa"),
        ["b PairUp (workspace)", "b pairwise (workspace)"]
    );
    // Read when chosen: found without reading, then where it is.
    let unread: Vec<crate::UnreadSymbol> = analysis
        .workspace_symbols("ArrayDeq", 100, crate::LibraryReading::WhenChosen)
        .unwrap()
        .into_iter()
        .filter_map(|symbol| match symbol {
            crate::FoundSymbol::Unread(unread) => Some(unread),
            crate::FoundSymbol::Located(_) => None,
        })
        .collect();
    let [array_deque] = &unread[..] else {
        panic!("one unread class: {unread:?}");
    };
    assert_eq!(
        (array_deque.package.as_str(), array_deque.name.as_str()),
        ("kotlin.collections", "ArrayDeque")
    );
    assert_eq!(array_deque.kind, crate::SymbolKind::Class);
    assert_eq!(array_deque.archive, jar);
    let resolved = analysis
        .resolve_workspace_symbol("kotlin.collections", "ArrayDeque")
        .unwrap()
        .unwrap();
    assert_eq!(resolved.name, "ArrayDeque");
    assert!(matches!(
        resolved.file,
        crate::NavigationFile::Library { .. }
    ));
    assert_eq!(
        analysis
            .resolve_workspace_symbol("kotlin", "ArrayDeque")
            .unwrap(),
        None
    );
}

#[test]
fn a_files_interface_changes_with_its_declarations_and_inferred_types_only() {
    let interface_of = |text: &str| {
        let fixture = Fixture::parse(&format!("\n//- /app/a/Orders.kt\n{text}"));
        let file = fixture.file("/app/a/Orders.kt");
        analysis(&fixture).file_interface(file).unwrap().unwrap()
    };
    let base = interface_of(
        "package a\n\nclass Orders {\n    fun total(): Int {\n        return 1\n    }\n    fun log() {\n        println(1)\n    }\n    fun count() = 2\n    val name = \"orders\"\n    val size: Int = 3\n}\n",
    );
    let same = [
        // Whitespace anywhere.
        "package a\n\n\nclass Orders {\n    fun total(): Int {\n        return  1\n    }\n    fun log() {\n        println(1)\n    }\n    fun count() =  2\n    val name = \"orders\"\n    val size: Int = 3\n}\n",
        // A body under a declared type, a block body of `Unit`, a typed initializer.
        "package a\n\nclass Orders {\n    fun total(): Int {\n        return 1 + 41\n    }\n    fun log() {\n        println(2)\n        println(3)\n    }\n    fun count() = 2\n    val name = \"orders\"\n    val size: Int = 4\n}\n",
    ];
    for text in same {
        assert_eq!(interface_of(text), base, "{text}");
    }
    let changed = [
        // A signature.
        "package a\n\nclass Orders {\n    fun total(): Long {\n        return 1\n    }\n    fun log() {\n        println(1)\n    }\n    fun count() = 2\n    val name = \"orders\"\n    val size: Int = 3\n}\n",
        // An expression body the return type is inferred from.
        "package a\n\nclass Orders {\n    fun total(): Int {\n        return 1\n    }\n    fun log() {\n        println(1)\n    }\n    fun count() = \"two\"\n    val name = \"orders\"\n    val size: Int = 3\n}\n",
        // An initializer the type is inferred from.
        "package a\n\nclass Orders {\n    fun total(): Int {\n        return 1\n    }\n    fun log() {\n        println(1)\n    }\n    fun count() = 2\n    val name = 42\n    val size: Int = 3\n}\n",
        // A declaration more.
        "package a\n\nclass Orders {\n    fun total(): Int {\n        return 1\n    }\n    fun log() {\n        println(1)\n    }\n    fun count() = 2\n    val name = \"orders\"\n    val size: Int = 3\n}\nclass Refunds\n",
    ];
    for text in changed {
        assert_ne!(interface_of(text), base, "{text}");
    }
}

#[test]
fn a_files_interface_holds_no_part_of_the_analysis() {
    // Kept for every workspace file between checks: anything it held (an
    // item tree) would never leave memory. A fingerprint is `Copy`.
    fn is_a_fingerprint<Interface: Copy + Eq + std::hash::Hash>() {}
    is_a_fingerprint::<crate::FileInterface>();
    assert!(std::mem::size_of::<crate::FileInterface>() <= 16);
}

#[test]
fn a_closing_brace_closes_its_own_block_not_the_ones_around_it() {
    let fixture = Fixture::parse(
        r#"
//- /app/b/Use.kt
package b

fun total(prices: List<Int>): Int {
    if (prices.isEmpty()) {
        return 0
    }
    return prices.sum()
}
"#,
    );
    let file = fixture.file("/app/b/Use.kt");
    let text = fixture.vfs.contents(file).unwrap().clone();
    let analysis = analysis(&fixture);
    let if_closes = text.find("    }\n").unwrap() + 5;
    let block = analysis.closed_block(file, if_closes).unwrap().unwrap();
    assert_eq!(
        &text[block.start as usize..block.end as usize],
        "{\n        return 0\n    }"
    );
    let function_closes = text.rfind('}').unwrap() + 1;
    let body = analysis
        .closed_block(file, function_closes)
        .unwrap()
        .unwrap();
    assert!(text[body.start as usize..].starts_with("{\n    if"));
    assert_eq!(analysis.closed_block(file, if_closes - 1).unwrap(), None);
}

#[test]
fn a_line_started_in_a_block_comment_lines_up_its_star() {
    let fixture = Fixture::parse(
        "//- /app/b/Use.kt\npackage b\n\n// done\n  \n    /**\n     * Totals.\n    \n     */\n    fun a() = 1\n\n    /**\n     * Sums.\n      more\n     */\n    fun b() = 2\n\n    /**\n  \n",
    );
    let file = fixture.file("/app/b/Use.kt");
    let text = fixture.vfs.contents(file).unwrap().clone();
    let analysis = analysis(&fixture);
    let inside = text.find("Totals.\n").unwrap() + "Totals.\n    ".len();
    let continuation = analysis
        .comment_continuation(file, inside)
        .unwrap()
        .unwrap();
    assert_eq!(continuation.text, "     * ");
    assert_eq!(
        &text[continuation.replaced.start as usize..continuation.replaced.end as usize],
        "    "
    );
    // Just after `/**`, nothing closing it yet.
    let opened = text.rfind("/**\n").unwrap() + "/**\n  ".len();
    let continuation = analysis
        .comment_continuation(file, opened)
        .unwrap()
        .unwrap();
    assert_eq!(continuation.text, "     * ");
    // Outside a comment, and on a line that already has its star.
    let after_line_comment = text.find("// done\n").unwrap() + "// done\n  ".len();
    assert_eq!(
        analysis
            .comment_continuation(file, after_line_comment)
            .unwrap(),
        None
    );
    let starred = text.find("     */").unwrap() + 5;
    assert_eq!(analysis.comment_continuation(file, starred).unwrap(), None);
    // Text after the cursor, which is within the indentation: all of the
    // indentation is the comment's, the text goes on after the star.
    let before_text = text.find("Sums.\n").unwrap() + "Sums.\n  ".len();
    let continuation = analysis
        .comment_continuation(file, before_text)
        .unwrap()
        .unwrap();
    assert_eq!(
        &text[continuation.replaced.start as usize..continuation.replaced.end as usize],
        "      "
    );
    assert_eq!(continuation.text, "     * ");
}

/// `file`'s text with `edits` (in order, none overlapping) applied.
fn edited(text: &str, edits: &[crate::TextEdit]) -> String {
    let mut edited = text.to_owned();
    for edit in edits.iter().rev() {
        edited.replace_range(
            edit.range.start as usize..edit.range.end as usize,
            &edit.new_text,
        );
    }
    edited
}

#[test]
fn organizing_imports_drops_the_unused_and_sorts_the_rest_once() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/a/Money.kt
package a
class Money(val amount: Long)
fun format(money: Money): String = TODO()
operator fun Money.plus(other: Money): Money = TODO()
//- /app/b/Use.kt
package b

import a.plus
import a.Money
import kotlin.collections.List

import a.format
import a.Money

fun use(money: Money) = format(money + money)
"#,
    );
    let file = fixture.file("/app/b/Use.kt");
    let text = fixture.vfs.contents(file).unwrap().clone();
    let edits = analysis(&fixture).organize_imports(file).unwrap();
    let organized = edited(&text, &edits);
    expect![[r#"
        package b

        import a.Money
        import a.format
        import a.plus

        fun use(money: Money) = format(money + money)
    "#]]
    .assert_eq(&organized);
    // Organized already: nothing to do.
    let fixture = Fixture::with_mini_stdlib(&format!(
        "//- /app/a/Money.kt\npackage a\nclass Money(val amount: Long)\nfun format(money: Money): String = TODO()\noperator fun Money.plus(other: Money): Money = TODO()\n//- /app/b/Use.kt\n{organized}"
    ));
    let file = fixture.file("/app/b/Use.kt");
    assert_eq!(
        analysis(&fixture).organize_imports(file).unwrap(),
        Vec::new()
    );
}

#[test]
fn imports_with_comments_between_keep_their_order_when_organized() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/a/Money.kt
package a
class Money(val amount: Long)
//- /app/b/Use.kt
package b

import kotlin.collections.List
// Money is ours.
import a.Money

fun use(money: Money) = money
"#,
    );
    let file = fixture.file("/app/b/Use.kt");
    let text = fixture.vfs.contents(file).unwrap().clone();
    let edits = analysis(&fixture).organize_imports(file).unwrap();
    expect![[r#"
        package b

        // Money is ours.
        import a.Money

        fun use(money: Money) = money
    "#]]
    .assert_eq(&edited(&text, &edits));
}

#[test]
fn fixing_all_imports_what_only_one_declaration_answers_and_adds_the_package() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/a/Money.kt
package a
class Money(val amount: Long)
//- /app/c/Price.kt
package c
class Price
//- /app/d/Price.kt
package d
class Price
//- /app/c/Tax.kt
package c
class Tax
//- /app/b/Use.kt root=/app
import kotlin.collections.List

fun use(money: Money, tax: Tax): Price = TODO()
"#,
    );
    let file = fixture.file("/app/b/Use.kt");
    let text = fixture.vfs.contents(file).unwrap().clone();
    let edits = analysis(&fixture).fix_all(file).unwrap();
    // `Price` is in two packages: which one is meant isn't certain.
    expect![[r#"
        package b

        import a.Money
        import c.Tax

        fun use(money: Money, tax: Tax): Price = TODO()
    "#]]
    .assert_eq(&edited(&text, &edits));
}

#[test]
fn fixing_all_in_a_file_without_imports_adds_them_after_its_new_package_line() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/a/Money.kt
package a
class Money(val amount: Long)
//- /app/b/Use.kt root=/app
fun use(money: Money): Long = money.amount
//- /app/b/Documented.kt root=/app
/** Pays. */
fun pay(money: Money) = money.amount
"#,
    );
    let fixed = |path: &str| {
        let file = fixture.file(path);
        let text = fixture.vfs.contents(file).unwrap().clone();
        edited(&text, &analysis(&fixture).fix_all(file).unwrap())
    };
    expect![[r#"
        package b

        import a.Money

        fun use(money: Money): Long = money.amount
    "#]]
    .assert_eq(&fixed("/app/b/Use.kt"));
    expect![[r#"
        /** Pays. */
        package b

        import a.Money

        fun pay(money: Money) = money.amount
    "#]]
    .assert_eq(&fixed("/app/b/Documented.kt"));
}

#[test]
fn kdoc_links_go_to_members_classes_and_functions_as_kotlin_doc_resolves_them() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/a/Money.kt
package a
class Money(val amount: Long) {
    fun doubled(): Money = TODO()
}
fun format(money: Money): String = TODO()
//- /app/c/Money.kt
package c
class Money
//- /app/b/Use.kt
package b

import a.Money
import a.format

class Wallet {
    val total: Long = 0
    val money: Long = 0

    /**
     * Adds [money] to [total] what [Money.doubled] gives — see [format], [a.format],
     * [Wallet] and [List], not [Nowhere] nor `items[total]`; https://example.com/wallet.
     * ```
     * wallet.add([total])
     * ```
     * @see c.Money
     */
    fun add(money: Money) = Unit
}
"#,
    );
    let file = fixture.file("/app/b/Use.kt");
    let text = fixture.vfs.contents(file).unwrap().clone();
    let analysis = analysis(&fixture);
    let links: Vec<String> = analysis
        .document_links(file)
        .unwrap()
        .iter()
        .map(|link| {
            let written = &text[link.range.start as usize..link.range.end as usize];
            let target = match &link.target {
                crate::LinkTarget::Url(url) => url.clone(),
                crate::LinkTarget::Declaration(target) => format!(
                    "{}.{}",
                    target.container.as_deref().unwrap_or("-"),
                    target.name
                ),
                crate::LinkTarget::LibraryDeclaration => "(library)".to_owned(),
            };
            format!("{written} -> {target}")
        })
        .collect();
    // A parameter before a member; nothing in code.
    expect![[r#"
        money -> add.money
        total -> Wallet.total
        Money.doubled -> Money.doubled
        format -> a.format
        a.format -> a.format
        Wallet -> b.Wallet
        List -> kotlin.collections.List
        https://example.com/wallet -> https://example.com/wallet
        c.Money -> c.Money"#]]
    .assert_eq(&links.join("\n"));
    let list = text.find("[List]").unwrap() + 1;
    let resolved = analysis.resolve_document_link(file, list).unwrap();
    assert_eq!(resolved.map(|target| target.name).as_deref(), Some("List"));
}

#[test]
fn a_kdoc_link_to_a_library_declaration_is_found_when_resolved() {
    let Some(jar) = newest_cached_stdlib() else {
        eprintln!("skipped: no kotlin-stdlib in the Gradle cache");
        return;
    };
    let mut fixture = Fixture::parse(
        "\n//- /app/b/Use.kt\npackage b\n/** Like [listOf], or [kotlin.collections.Map]. */\nfun names() = 1\n",
    );
    let source = base_db::LibrarySource {
        archive: jar.clone(),
        kind: base_db::ArchiveKind::Jar,
        sources: None,
    };
    let indexed = hir::index_library(&source).unwrap();
    fixture
        .database
        .set_libraries(vec![(source, indexed)], vec![vec![0]], None);
    let file = fixture.file("/app/b/Use.kt");
    let text = fixture.vfs.contents(file).unwrap().clone();
    let analysis = analysis(&fixture);
    let links = analysis.document_links(file).unwrap();
    let library_links: Vec<&str> = links
        .iter()
        .filter(|link| link.target == crate::LinkTarget::LibraryDeclaration)
        .map(|link| &text[link.range.start as usize..link.range.end as usize])
        .collect();
    assert_eq!(library_links, ["listOf", "kotlin.collections.Map"]);
    let map = text.find("kotlin.collections.Map").unwrap();
    let resolved = analysis.resolve_document_link(file, map).unwrap();
    assert_eq!(resolved.map(|target| target.name).as_deref(), Some("Map"));
}

#[test]
fn a_stopped_debugger_shows_the_frames_parameters_and_locals_up_to_its_line() {
    let fixture = Fixture::with_mini_stdlib(
        r#"
//- /app/b/Use.kt
package b

val limit = 10

fun other(unrelated: Int) = unrelated

fun total(prices: List<Int>, discount: Int): Int {
    val sum = prices.size + limit
    val doubled = prices.map { price -> price * 2 }
    if (sum > limit) { val over = sum - limit }
    for (each in prices) { val half = each / 2 }
    val discounted = sum - discount
    val later = discounted * 2
    return later
}
"#,
    );
    let file = fixture.file("/app/b/Use.kt");
    let text = fixture.vfs.contents(file).unwrap().clone();
    let stopped_at = text.find("val discounted").unwrap();
    let everything = syntax::TextRange::new(0, text.len());
    let line = |offset: u32| text[..offset as usize].matches('\n').count() + 1;
    let values: Vec<String> = analysis(&fixture)
        .inline_values(file, everything, stopped_at)
        .unwrap()
        .iter()
        .map(|value| format!("{} {}", line(value.range.start), value.name))
        .collect();
    // Not the property, not another function's parameter, nothing after
    // the line stopped on; not what a lambda, a block or a loop declared
    // and the run has left — the names around them, used inside, stay.
    expect![[r#"
        7 prices
        7 discount
        8 sum
        8 prices
        9 doubled
        9 prices
        10 sum
        10 sum
        11 prices
        12 discounted
        12 sum
        12 discount"#]]
    .assert_eq(&values.join("\n"));
}

#[test]
fn a_property_has_its_explicit_backing_fields_type_where_it_is_private() {
    // `field = …` gives the property a more specific type inside its class
    // (or, top-level, its file): `items` is a `MutableList` there and a
    // `List` outside. Not where a getter decides what it returns — a
    // written one, or an override of an open property — nor for a
    // same-named property of another class or a top-level one read from
    // another file.
    check_diagnostics(
        r#"
//- /app/b/Top.kt
package b
val shared: List<Int>
    field = newList()
//- /app/b/Use.kt
package b

fun <T> newList(): MutableList<T> = TODO()

open class Store {
    val items: List<String>
        field = newList()

    val count: Number
        field: Int = 0

    val logged: List<String>
        field = newList()
        get() {
            field.add("read")
            return field
        }

    open val opened: List<String>
        field = newList()

    fun add(item: String) {
        items.add(item)
        logged.add(item)
        opened.add(item)
    }

    fun counted(): Int = count

    inner class Nested {
        fun add(item: String) = items.add(item)
    }
}

class Other {
    val items: List<String> = TODO()
    fun add(item: String) = items.add(item)
}

val top: List<Int>
    field = newList()

fun addTop() {
    top.add(1)
    shared.add(1)
}

fun outside(store: Store): Int {
    store.items.add("x")
    return store.count
}
"#,
        crate::DiagnosticsConfig {
            experimental: true,
            ..crate::DiagnosticsConfig::default()
        },
        expect![[r#"
            [unresolved-reference] 24: Unresolved reference `add`
            [unresolved-reference] 25: Unresolved reference `add`
            [unresolved-reference] 37: Unresolved reference `add`
            [unresolved-reference] 45: Unresolved reference `add`
            [unresolved-reference] 49: Unresolved reference `add`
            [return-type-mismatch] 50: Return type mismatch: expected `Int`, actual `Number`"#]],
    );
}

#[test]
fn what_a_constructor_assigns_smart_casts_the_property() {
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b
interface Lock
@OptIn(kotlin.contracts.ExperimentalContracts::class)
inline fun <T> Lock.withLock(action: () -> T): T {
    contract { callsInPlace(action, InvocationKind.EXACTLY_ONCE) }
    return action()
}
fun load(): String = ""
fun loadOrNull(): String? = ""
fun take(text: String) {}
class Client {
    val name: String?
    val other: String?
    init {
        this.name = load()
        take(name)
        this.other = loadOrNull()
        take(other)
    }
}
fun assigned(lock: Lock): Boolean {
    val open: Boolean
    lock.withLock {
        open = true
        load()
    }
    val closed: Boolean
    lock.withLock {
        closed = true
    }
    return open
}
"#,
        crate::DiagnosticsConfig {
            only: vec![crate::Check::ValReassignment, crate::Check::TypeMismatch],
            ..crate::DiagnosticsConfig::default()
        },
        expect!["[type-mismatch] 18: Argument type mismatch: expected `String`, actual `String?`"],
    );
}

#[test]
fn a_generic_calls_class_and_every_overload_are_judged() {
    check_diagnostics(
        r#"
//- /app/b/Use.kt
package b
class Span
class Box<T>(val value: T)
fun <T> boxOf(value: T): Box<T> = Box(value)
fun <T> boxOf(vararg values: T): Box<T> = Box(values[0])
fun <T> same(value: T): T = value
class Text {
    fun part(from: Int): Text = this
    fun part(range: Span): Text = this
    fun trim(vararg chars: Char): Text = this
    fun trim(block: (Char) -> Boolean): Text = this
}
val count: Int = boxOf(1)
val fine: Box<Any> = boxOf(1)
val any: Any = boxOf(1)
val inferred: Int = same(1)
fun use(text: Text, unknown: Missing) {
    text.part(boxOf(1))
    text.part(same(1))
    text.part("a")
    text.part(1)
    text.part(unknown)
    text.trim(1, 2, 3)
    text.trim('a', 'b')
    text.trim { it == 'a' }
}
"#,
        crate::DiagnosticsConfig {
            only: vec![crate::Check::ArgumentMismatch, crate::Check::TypeMismatch],
            ..crate::DiagnosticsConfig::default()
        },
        expect![[r#"
            [type-mismatch] 13: Initializer type mismatch: expected `Int`, actual `Box<Int>`
            [argument-mismatch] 18: None of the 2 `part` overloads takes these arguments
            [argument-mismatch] 20: None of the 2 `part` overloads takes these arguments"#]],
    );
}

#[test]
fn a_name_in_a_string_template_is_renamed_from_there() {
    let files =
        "//- /app/a/A.kt\npackage a\nfun f(count: Int): String = \"$$0count of ${count}\"\n";
    let fixture = Fixture::with_mini_stdlib(files);
    let (file, offset) = fixture.cursor();
    let change = analysis(&fixture).rename(file, offset, "total");
    let mut text = fixture.vfs.contents(file).unwrap().to_string();
    let mut edits = change.unwrap().unwrap().edits.remove(0).1;
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.range.start));
    for edit in edits {
        text.replace_range(edit.range.as_range(), &edit.new_text);
    }
    assert!(
        text.contains("fun f(total: Int): String = \"$total of ${total}\""),
        "{text}"
    );
}

/// semadex: what is reported, and with which words.
#[test]
fn names_nothing_has_are_reported() {
    check_diagnostics(
        r#"
//- /app/a/Shop.kt
package a
class Shop { class Till; companion object { fun open(): Shop = Shop() } }
fun Shop.close() {}
//- /app/b/Use.kt
package b
import a.Shop
import a.Shopp
import e.f.Gone
fun use(shop: Shop, till: Shop.Tilll) {
    nope(1)
    shop.zork()
    shop.zork
    Shop.opened()
    Shop.Tills
    listOf(shop).map { it.foo }
    shop.close()
    shop::zork
    Shopp().anything()
}
"#,
        crate::DiagnosticsConfig::default(),
        expect![[r#"
            [unresolved-reference] 3: Unresolved import: `a` has no `Shopp`
            [unresolved-reference] 4: Unresolved import: `e.f.Gone` is in no source or dependency (generated by a build that hasn't run?)
            [unused-parameter] 5: Parameter `till` is never used
            [unresolved-reference] 5: Unresolved reference `Tilll`
            [unresolved-reference] 6: Unresolved reference `nope`
            [unresolved-reference] 7: Unresolved reference `zork`
            [unresolved-reference] 8: Unresolved reference `zork`
            [unresolved-reference] 9: Unresolved reference `opened`, did you mean `open`? | Change to `open`: "open"
            [unresolved-reference] 10: Unresolved reference `Tills`
            [unresolved-reference] 11: Unresolved reference `foo`
            [missing-import] 12: `close` isn't imported: `import a.close` | Import `a.close`: "import a.close\n"
            [unresolved-reference] 13: Unresolved reference `zork`"#]],
    );
}

/// semadex: each of these was taken for a name nothing has.
#[test]
fn names_found_in_unusual_places_are_not_called_unresolved() {
    check_diagnostics(
        r#"
//- /app/a/Base.java
package a;
public class Base {
    public static final int KIND = 1;
    public static int make() { return 1; }
    public Base(int kind) {}
    public String getOOBInline() { return null; }
    public boolean isClosed() { return false; }
}
//- /app/a/Marked.java
package a;
public @interface Marked { String value(); int mode(); }
//- /app/a/Parts.kt
package a
enum class Level(val code: Int) { LOW(1), HIGH(2) }
open class Builder { fun eq(other: Any?): Int = 1; val Int.twice: Int get() = this }
object Sql : Builder()
class Danger { fun paint() {} }
class Theme(val danger: Painter)
class Painter { fun invoke(text: String): Danger = Danger() }
fun interface Semigroup<A> { fun A.combine(other: A): A }
//- /app/b/Use.kt
package b
import a.Base
import a.Builder
import a.Level.*
import a.Marked
import a.Painter
import a.Semigroup
import a.Sql
import a.Sql.eq
import a.Theme

class Box<T>(val value: T)
class Chars(vararg val all: String) {
    private val String.isMark: Boolean get() = true
    val marked = all.size
    fun first(text: String) = text.isMark
}
class Closing : Base(KIND) {
    override fun isClosed(): Boolean = true
    fun code() = make()
}
class Recorder {
    fun next() = let { return this }
    fun last(): Int = 1
}
typealias Entry = Pair<String, Int>

fun levels() = LOW.code + HIGH.code
fun closed(closing: Closing) = closing.isClosed
fun inline(base: Base) = base.oobInline
fun mode(marked: Marked) = marked.mode + marked.value.length
fun eqs() = eq(1) + Sql.eq(2)
fun danger(theme: Theme, painter: Painter) { theme.danger("x").paint(); painter("x").paint() }
fun chain(recorder: Recorder) = recorder.next().last()
fun anonymous() = object : Base(make()) { fun kind() = KIND }
fun entries(all: List<Entry>) { all.map(Entry::first); all.map(Entry::second) }
fun casts(box: Box<*>, any: Any?): Int {
    if (any != null && (any as Box<*>).value != null) any.value
    box as Box<Box<Int>>
    return box.value.value
}
fun safe(recorder: Recorder?, last: (Recorder.() -> Int)) = recorder?.last()
fun strings() = Semigroup<String> { plus(it) }
fun local(all: List<String>) {
    class Seen(val name: String) { fun shown() = name.length }
    for (one in all)
        one.length
    fun Box<*>.shown() = value
    (all as? Box<*>)?.shown()
    if (1 is Int) Box<Int>::value else all
}
fun Recorder.where(block: Recorder.() -> Int): Recorder = this
fun Recorder.batch(where: Recorder.() -> Int) = where { 1 }.last()
"#,
        crate::DiagnosticsConfig {
            only: vec![crate::Check::UnresolvedReference],
            ..crate::DiagnosticsConfig::default()
        },
        expect![[""]],
    );
}

/// semadex: every error of `fixture`'s `/app/b/Use.kt`, no lints.
fn check_errors(fixture: &str, expected: Expect) {
    let only = crate::Check::ALL
        .into_iter()
        .filter(|check| check.severity() == crate::Severity::Error)
        .collect();
    let config = crate::DiagnosticsConfig {
        only,
        ..crate::DiagnosticsConfig::default()
    };
    check_diagnostics(fixture, config, expected);
}

#[test]
fn literals_conditions_and_lambdas_are_values_of_a_type() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
fun values(n: Int, s: String?) {
    val a: Double = 1
    val b: Int = 1.5
    val c: String = 'c'
    val d: Long = 5
    val e: Byte = 300
    val f: Int = if (n > 1) "a" else 2
    val g: String = when (n) { 1 -> 2; else -> "x" }
    val h: () -> Int = { "x" }
    val i: () -> Unit = { "x" }
    var j: String = ""
    j = null
    if (n) {}
    while (s) {}
    for (x in n) {}
    throw s
}
fun nothing() { return 1 }
fun <T> generic(value: T): T = 1
fun bytes(b: Byte = 1, c: Long = 0xFF, d: Float = 1f) {}
"#,
        expect![[r#"
            [type-mismatch] 3: Initializer type mismatch: expected `Double`, actual `Int`
            [type-mismatch] 4: Initializer type mismatch: expected `Int`, actual `Double`
            [type-mismatch] 7: Initializer type mismatch: expected `Byte`, actual `Int`
            [type-mismatch] 8: Initializer type mismatch: expected `Int`, actual `String`
            [type-mismatch] 9: Initializer type mismatch: expected `String`, actual `Int`
            [return-type-mismatch] 10: Return type mismatch: expected `Int`, actual `String`
            [type-mismatch] 13: Assignment type mismatch: expected `String`, actual `Nothing?`
            [type-mismatch] 14: Condition type mismatch: expected `Boolean`, actual `Int`
            [type-mismatch] 15: Condition type mismatch: expected `Boolean`, actual `String?`
            [type-mismatch] 16: `for` can't go through a `Int`: it has no `iterator()`
            [return-type-mismatch] 19: Return type mismatch: expected `Unit`, actual `Int`
            [return-type-mismatch] 20: Return type mismatch: expected `T`, actual `Int`"#]],
    );
}

#[test]
fn operators_and_components_a_type_does_not_have() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
class Plain
class Money { operator fun plus(other: Money) = this; operator fun component1() = 1 }
operator fun Money.unaryMinus() = this
fun use(p: Plain, m: Money) {
    p + p
    p[0]
    -p
    p < p
    m + m
    -m
    val (a, b) = p
    val (c) = m
    val (d, e) = m
}
"#,
        expect![[r#"
            [missing-operator] 6: `Plain` has no `plus()`, which this needs
            [missing-operator] 7: `Plain` has no `get()`, which this needs
            [missing-operator] 8: `Plain` has no `unaryMinus()`, which this needs
            [missing-operator] 9: `Plain` has no `compareTo()`, which this needs
            [missing-operator] 12: `Plain` has no `component1()`, which this needs
            [missing-operator] 12: `Plain` has no `component2()`, which this needs
            [missing-operator] 14: `Money` has no `component2()`, which this needs"#]],
    );
}

#[test]
fn type_arguments_and_bounds_decide_what_an_argument_is() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
class Box<T : Number>(val value: T)
class Two<A, B>
fun <T> same(value: T): T = value
fun <T : Any> put(value: T?) {}
fun use(text: String?) {
    Box("x")
    Box(1)
    same<String>(1)
    same<Any>(1)
    put(null)
    put(text)
    val a: Box<String>? = null
    val b: Two<Int>? = null
    val c: Two? = null
}
"#,
        expect![[r#"
            [type-mismatch] 7: Argument type mismatch: expected `Number`, actual `String`
            [type-mismatch] 9: Argument type mismatch: expected `String`, actual `Int`
            [type-arguments] 13: `T` has to be a `Number`, which `String` isn't
            [type-arguments] 14: `Two` takes 2 type arguments
            [type-arguments] 15: `Two` takes 2 type arguments"#]],
    );
}

#[test]
fn a_value_needs_every_way_to_give_one() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
fun use(n: Int, flag: Boolean) {
    val a = if (flag) 1
    val b = when (n) { 1 -> 2 }
    val c = when { flag -> 1 }
    val d = when (flag) { true -> 1; false -> 2 }
    if (flag) println("x")
    when (n) { 1 -> println("x") }
    val e: Int
    println(e)
    val f: Int
    if (flag) f = 1 else f = 2
    println(f)
}
"#,
        expect![[r#"
            [missing-else] 3: An `if` whose value is used needs an `else`
            [non-exhaustive-when] 4: A `when` whose value is used needs an `else` branch | Add an `else` branch: "; else -> TODO()"
            [non-exhaustive-when] 5: A `when` whose value is used needs an `else` branch | Add an `else` branch: "; else -> TODO()"
            [uninitialized-variable] 10: `e` has no value yet"#]],
    );
}

#[test]
fn rules_of_declarations() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
class NoBody { fun f(); val x: Int }
class AbstractIn { abstract fun f() }
class Late { lateinit var c: Int; lateinit val d: String; lateinit var ok: String }
class Twice { val a = 1; val a = 2 }
fun twice(a: Int) {}
fun twice(b: Int) {}
fun twice(b: String) {}
class Same
class Same
data class Empty()
data class Unnamed(a: Int)
class Second(val a: Int) { constructor(s: String) { }
    constructor(b: Boolean) : this(1) }
private class Secret
class Shows { fun make(): Secret? = null; private fun hidden(): Secret? = null }
internal class Inner
fun shown(inner: Inner) {}
internal fun fine(inner: Inner) {}
"#,
        expect![[r#"
            [invalid-declaration] 2: Function `f` needs a body, or to be abstract
            [invalid-declaration] 2: Property `x` needs a value, or to be abstract
            [abstract-member-not-implemented] 3: Class `AbstractIn` isn't abstract and doesn't implement abstract member `f` of `AbstractIn`
            [invalid-declaration] 3: `f` is abstract, but its class `AbstractIn` isn't
            [invalid-declaration] 4: `lateinit` isn't allowed for primitive types
            [invalid-declaration] 4: `lateinit` property `d` has to be a `var`
            [conflicting-declarations] 5: There is another property of this name: `a`
            [conflicting-declarations] 5: There is another property of this name: `a`
            [conflicting-declarations] 6: There is another function of this name and parameters: `twice`
            [conflicting-declarations] 7: There is another function of this name and parameters: `twice`
            [conflicting-declarations] 9: There is another declaration of this name: `Same`
            [conflicting-declarations] 10: There is another declaration of this name: `Same`
            [invalid-declaration] 11: A data class needs a parameter in its primary constructor
            [invalid-declaration] 12: The parameters of a data class have to be properties: add `val` or `var`
            [invalid-declaration] 13: This constructor has to call the primary one: `: this(…)`
            [invalid-declaration] 16: `make` is seen where its type `Secret` isn't, which is private
            [invalid-declaration] 18: `shown` is seen where its type `Inner` isn't, which is internal"#]],
    );
}

#[test]
fn rules_of_supertypes() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
open class Base { open fun a() = 1; fun fixed() {}; open fun r(): Int = 1; open val p: Int = 1 }
open class Other
interface Face { fun f() {} }
class Final
class A : Base() { override fun fixed() {} }
class B : Base() { override fun r(): String = "" }
class C : Base() { private override fun a() = 2 }
class D : Base(), Other()
class E : Final()
class F : Base
class G : Face()
class H : I()
open class I : H()
class Good : Base(), Face { override fun a() = 3; override fun r() = 4 }
"#,
        expect![[r#"
            [invalid-override] 6: `fixed` is final in `Base` and can't be overridden
            [invalid-override] 7: `r` gives a `String`, but overrides one of `Base` that gives a `Int`
            [invalid-override] 8: `a` can't be less visible than in `Base`
            [invalid-supertype] 9: A class can extend only one class
            [invalid-supertype] 10: `Final` is final and can't be extended
            [invalid-supertype] 11: `Base` is a class: call its constructor, `Base(…)`
            [invalid-supertype] 12: `Face` is an interface: it has no constructor
            [invalid-supertype] 13: `I` extends this class itself
            [invalid-supertype] 14: `H` is final and can't be extended
            [invalid-supertype] 14: `H` extends this class itself"#]],
    );
}

#[test]
fn rules_of_uses() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
class Owner { private val x = 1; protected val y = 2; private fun f() {}; val ok = 1 }
class Closed private constructor()
abstract class Shape
interface Face
enum class Color { RED }
class Outer { inner class In; class Nest }
suspend fun wait() {}
suspend fun waits() { wait() }
fun use(o: Owner) {
    o.x
    o.y
    o.f()
    o.ok
    Closed()
    Shape()
    Face()
    Color()
    Outer.In()
    Outer().In()
    Outer.Nest()
    wait()
    for (i in listOf(1)) { break@nowhere }
    for (i in listOf(1)) { break }
    break
}
"#,
        expect![[r#"
            [invisible-member] 11: `x` is private in `Owner`
            [invisible-member] 12: `y` is protected in `Owner`
            [invisible-member] 13: `f` is private in `Owner`
            [invisible-member] 15: The constructor of `Closed` is private
            [invalid-construction] 16: `Shape` is abstract: no instance of it can be made
            [invalid-construction] 17: `Face` is an interface: it has no constructor
            [invalid-construction] 18: `Color` is an enum: no instance of it can be made
            [invalid-construction] 19: `In` is an inner class: it is made on an instance of the class around it
            [suspend-call] 22: `wait` suspends: it can only be called from a coroutine or another `suspend` function
            [unresolved-label] 23: No loop around has the label `nowhere`
            [unresolved-label] 25: `break` is only for loops"#]],
    );
}

#[test]
fn what_is_called_operated_on_or_annotated_wrongly() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
annotation class Sized(val size: Int, val name: String = "")
@Sized fun a() {}
@Sized("s") fun b() {}
@Sized(1, name = "b") fun c() {}
object Plain
object Callable { operator fun invoke() = 1 }
fun use(n: Int) {
    Plain()
    Callable()
    n()
    n + "x"
    "x" + n
    1 + null
}
fun index(key: String) = key.length
fun shadow(): Int { val index = index("a"); return index }
fun outside() = this
fun String.inside() = this
class Has { fun here() = this }
fun depth(n: Int) = if (n > 0) depth(n + 1) else 0
fun typed(n: Int): Int = typed(n + 1)
"#,
        expect![[r#"
            [argument-mismatch] 3: No `Sized` takes these arguments
            [type-mismatch] 4: Argument type mismatch: expected `Int`, actual `String`
            [invalid-construction] 9: `Plain` is an object: it has no constructor and no `invoke()`
            [missing-operator] 11: `Int` can't be called: it has no `invoke()`
            [type-mismatch] 12: Argument type mismatch: expected `Int`, actual `String`
            [type-mismatch] 14: Argument type mismatch: expected `Int`, actual `Nothing?`
            [unresolved-label] 18: `this` has no instance to mean here
            [invalid-declaration] 21: `depth` calls itself: the type it returns has to be written"#]],
    );
}

#[test]
fn a_literal_that_is_no_element() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
class Box<out T>
fun <T> boxOf(vararg values: T): Box<T> = Box()
fun take(box: Box<String>) {}
val a: Box<String> = boxOf("a", 1)
val b: Box<Any> = boxOf("a", 1)
val c: Box<Long> = boxOf(1)
fun d(): Box<Int> = boxOf(true)
fun e() { take(boxOf("a")); take(boxOf(1)) }
"#,
        expect![[r#"
            [type-mismatch] 5: Argument type mismatch: expected `String`, actual `Int`
            [type-mismatch] 8: Argument type mismatch: expected `Int`, actual `Boolean`
            [type-mismatch] 9: Argument type mismatch: expected `String`, actual `Int`"#]],
    );
}

#[test]
fn a_private_member_leaves_its_name_to_others() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
class Owner {
    private val size = 1
    private fun name(): Int = 1
    fun own(): Int = size + name()
}
val Owner.size: String get() = ""
fun Owner.name(): String = ""
fun use(o: Owner) {
    val a: String = o.size
    val b: String = o.name()
}
"#,
        expect![[""]],
    );
}

#[test]
fn what_a_generic_call_gives_is_known_as_far_as_its_class() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
fun use(names: List<String>) {
    val numbers = listOf(1)
    val size: String = numbers.size
    val first: String = numbers.first()
    for (name in names) { val wrong: Int = name }
}
"#,
        expect![[r#"
            [type-mismatch] 4: Initializer type mismatch: expected `String`, actual `Int`
            [type-mismatch] 6: Initializer type mismatch: expected `Int`, actual `String`"#]],
    );
}

#[test]
fn what_can_not_be_equal_and_values_that_change() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
enum class Hue { RED }
class Rec(val name: Double, val file: Double?, val n: Int = 1)
data class Src(val name: String, val file: String?)
class Cnt { val pos = 0; var q = 0; fun up() { pos++; pos += 1; q++; q += 1; this.pos-- ; this.q--} }
fun e1(s: Src, h: Hue, d: Double, l: Long, i: Int) {
    Rec(name = s.name, file = s.file)
    Rec(1.0, file = s.file, n = 2)
    if (s.name == 1) return
    if (d == 1) return
    if (l == 1) return
    if (l == i) return
    if (h == "RED") return
    if (s.file == 1) return
}
fun e2(s: Src, h: Hue, d: Double, l: Long, i: Int) {
    when (s.name) { "a" -> 1; 'c' -> 2 }
    when (l) { 1 -> 1; 2L -> 2; i -> 3 }
    when (h) { Hue.RED -> 1; "x" -> 3 }
    val total = 0; total += 1; total++
    i++
    listOf(1).forEach { it++ }
    private fun local() {}
    private val loc = 1
    val later: Int; later = 1
    for (k in listOf(1)) { k++ }
}
fun e3(s: Src, a: Any) {
    if (a == 1) return
    if (a is String && a == 1) return
    val m = s.file; if (m == null) { Rec(1.0, m) }
}
"#,
        expect![[r#"
            [val-reassignment] 5: `pos` is a `val` and can't be assigned
            [val-reassignment] 5: `pos` is a `val` and can't be assigned
            [val-reassignment] 5: `pos` is a `val` and can't be assigned
            [type-mismatch] 7: Argument type mismatch: expected `Double`, actual `String`
            [type-mismatch] 7: Argument type mismatch: expected `Double?`, actual `String?`
            [type-mismatch] 8: Argument type mismatch: expected `Double?`, actual `String?`
            [type-mismatch] 9: A `String` can't be compared with a `Int`: they are never equal
            [type-mismatch] 10: A `Double` can't be compared with a `Int`: they are never equal
            [type-mismatch] 11: A `Long` can't be compared with a `Int`: they are never equal
            [type-mismatch] 12: A `Long` can't be compared with a `Int`: they are never equal
            [type-mismatch] 13: A `Hue` can't be compared with a `String`: they are never equal
            [type-mismatch] 14: A `String?` can't be compared with a `Int`: they are never equal
            [type-mismatch] 18: A `Long` can't be compared with a `Int`: they are never equal
            [type-mismatch] 18: A `Long` can't be compared with a `Int`: they are never equal
            [type-mismatch] 19: A `Hue` can't be compared with a `String`: they are never equal
            [val-reassignment] 20: `total` is a `val` and can't be assigned
            [val-reassignment] 20: `val` cannot be reassigned
            [val-reassignment] 21: `val` cannot be reassigned
            [val-reassignment] 22: `val` cannot be reassigned
            [invalid-declaration] 23: What is local can't be `private`
            [invalid-declaration] 24: What is local can't be `private`
            [val-reassignment] 26: `val` cannot be reassigned"#]],
    );
}

#[test]
fn calls_of_locals_and_what_lambdas_are_given() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
class Dd(val isScala: Double = false, val s: String = "a")
object Safety { fun size(entry: String, size: Long, artifact: String) {} }
class Ent(val compressedSize: Long, val view: Map<String, Dv>, val l: List<Dv>)
class Dv(val name: String?, val n: Int)
fun g1(e: Ent, name: String) {
    Safety.size(name, e.compressedSize,)
    fun api(a: Int, b: Int = 1) = a > 0
    api(null); api("x"); api(1); api(1, "b"); api(1, b = 2)
    val v = e.view[name]
    v.name
    val q: Int = v?.name ?: return
    val w = e.view[name] ?: return
    val z: Int = w.name
    e.l.filter { it.name }
    e.l.filter { it.n > 1 }.map { it.n }
    e.l.any { x -> x.n }
    val f: (Int) -> Unit = {}
    f(); f("a"); f(1); f(1, 2)
}
fun g2(cb: (String, Int) -> Unit, e: Ent) { cb("a"); cb("a", "b"); cb("a", 1); e.l.first().name.length }
"#,
        expect![[r#"
            [type-mismatch] 2: Initializer type mismatch: expected `Double`, actual `Boolean`
            [argument-mismatch] 7: No `size` takes these arguments
            [type-mismatch] 9: Argument type mismatch: expected `Int`, actual `Nothing?`
            [type-mismatch] 9: Argument type mismatch: expected `Int`, actual `String`
            [type-mismatch] 9: Argument type mismatch: expected `Int`, actual `String`
            [unsafe-call] 11: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `Dv?`
            [type-mismatch] 12: Initializer type mismatch: expected `Int`, actual `String`
            [type-mismatch] 14: Initializer type mismatch: expected `Int`, actual `String?`
            [return-type-mismatch] 15: Return type mismatch: expected `Boolean`, actual `String?`
            [return-type-mismatch] 17: Return type mismatch: expected `Boolean`, actual `Int`
            [argument-mismatch] 19: No `f` takes these arguments
            [type-mismatch] 19: Argument type mismatch: expected `Int`, actual `String`
            [argument-mismatch] 19: No `f` takes these arguments
            [argument-mismatch] 21: No `cb` takes these arguments
            [type-mismatch] 21: Argument type mismatch: expected `Int`, actual `String`
            [unsafe-call] 21: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `String?`"#]],
    );
}

#[test]
fn comparisons_calls_and_changes_that_are_right() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
class Rec(val name: String, val file: String?, val any: Any, val ch: CharSequence)
interface Marker
open class Node
fun <T> T.also2(block: (T) -> Unit): T = this
class Counter { operator fun inc(): Counter = this }
fun use(r: Rec, l: Long, node: Node, m: Marker, t: Int?) {
    if (r.any == 1 || r.ch == "a" || r.file == null || l == 1L) return
    if (node == m) return
    if (t == 1) return
    when (r.name) { "a" -> 1; in listOf("b") -> 2; is String -> 3 }
    when (r.any) { 1 -> 1; "x" -> 2 }
    var n = 0
    n++
    n += 1
    val f: (Int) -> Int = { it + 1 }
    f(1)
    fun local(a: Int, vararg b: String, c: Boolean = true) = a
    local(1); local(1, "a", "b"); local(1, c = false)
    val x: String = r.file ?: return
}
"#,
        expect![""],
    );
}

#[test]
fn a_choice_among_fitting_overloads_and_what_java_gives_is_known() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
fun String.trim2(): String = this
fun CharSequence.trim2(): CharSequence = this
class Pair2<A, B>(val a: A, val b: B)
fun a(s: String): Int = s.trim2()
fun b(s: CharSequence): String = s.trim2()
fun c(s: String?): Byte = s ?: "x"
fun d(): Pair2<String, Int> = Pair2(1, "a")
fun e(): Double = J.name()
fun f(): String = J.name()
//- /app/b/J.java
package b;
public class J { public static String name() { return null; } }
"#,
        expect![[r#"
            [return-type-mismatch] 5: Return type mismatch: expected `Int`, actual `String`
            [return-type-mismatch] 6: Return type mismatch: expected `String`, actual `CharSequence`
            [return-type-mismatch] 7: Return type mismatch: expected `Byte`, actual `String`
            [return-type-mismatch] 7: Return type mismatch: expected `Byte`, actual `String`
            [return-type-mismatch] 9: Return type mismatch: expected `Double`, actual `String!`"#]],
    );
}

#[test]
fn what_constructors_elements_and_variables_are_given() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
enum class Sev { BREAKING, FINE }
enum class Rule(val sev: Sev, val n: Int = 1) { A(Sev.FINE), B(), C(7), D(Sev.FINE, "x"), E, F(Sev.FINE) { override fun toString() = "" }; }
enum class Plain { X(1), Y }
open class Par(val a: Int, b: String) { constructor(x: Boolean) : this(1, "a") }
class Ch1 : Par("a", 1)
class Ch2 : Par(1)
class Ch3(p: String) : Par(p, p)
class Ch4 : Par { constructor() : super(1) ; constructor(i: Int) : super(i, "a") ; constructor(s: String) : this() ; constructor(l: Long) : this(l, 2) }
val ob = object : Par("q") {}
interface If {
 private fun f(): Int
 val k: Int
 private val z: Int }
interface Sp { val kind: Int; fun go(a: Int): Int }
class Im : Sp { val kind: Int = 1; fun go(a: Int): Int = 1 }
fun idx(a: IntArray, m: MutableMap<String, Int>, l: MutableList<Int>, r: Array<String>) {
    a[1] = "zz"; a["b"] = 1
    m["a"] = "b"
    m["a"] = null
    l[0] = "x"
    r[0] = 1
    r[0] = null
    m["a"] = 2; l[1] = 1
}
fun vars(h: Int, l: List<Int>) {
    var best = h
    best = "zz"
    var flag = true
    flag = null
    var sum = 0L
    sum = 1
    sum = "a"
    var s = l.size
    s = 1.5
    var t = "a"
    t = null
    var q = l.first()
    q = "x"
}
const val CN = null
"#,
        expect![[r#"
            [argument-mismatch] 3: No `B` takes these arguments
            [type-mismatch] 3: Argument type mismatch: expected `Sev`, actual `Int`
            [type-mismatch] 3: Argument type mismatch: expected `Int`, actual `String`
            [argument-mismatch] 3: No `E` takes these arguments
            [argument-mismatch] 4: No `X` takes these arguments
            [argument-mismatch] 6: None of the 2 `Par` overloads takes these arguments
            [argument-mismatch] 7: None of the 2 `Par` overloads takes these arguments
            [argument-mismatch] 8: None of the 2 `Par` overloads takes these arguments
            [argument-mismatch] 9: No constructor takes the arguments of `super(1)`
            [argument-mismatch] 9: No constructor takes the arguments of `this(l, 2)`
            [argument-mismatch] 10: None of the 2 `Par` overloads takes these arguments
            [invalid-declaration] 12: Function `f` needs a body: it is private
            [invalid-declaration] 14: Abstract property `z` can't be private
            [missing-override] 16: `kind` hides a member of supertype `Sp` and needs `override`
            [missing-override] 16: `go` hides a member of supertype `Sp` and needs `override`
            [type-mismatch] 18: Assignment type mismatch: expected `Int`, actual `String`
            [type-mismatch] 19: Assignment type mismatch: expected `Int`, actual `String`
            [type-mismatch] 20: Assignment type mismatch: expected `Int`, actual `Nothing?`
            [type-mismatch] 21: Assignment type mismatch: expected `Int`, actual `String`
            [type-mismatch] 22: Assignment type mismatch: expected `String`, actual `Int`
            [type-mismatch] 23: Assignment type mismatch: expected `String`, actual `Nothing?`
            [type-mismatch] 28: Assignment type mismatch: expected `Int`, actual `String`
            [type-mismatch] 30: Assignment type mismatch: expected `Boolean`, actual `Nothing?`
            [type-mismatch] 33: Assignment type mismatch: expected `Long`, actual `String`
            [type-mismatch] 35: Assignment type mismatch: expected `Int`, actual `Double`
            [type-mismatch] 37: Assignment type mismatch: expected `String`, actual `Nothing?`
            [type-mismatch] 39: Assignment type mismatch: expected `Int`, actual `String`
            [invalid-declaration] 41: A constant can't be a `Nothing?`: only primitive types and `String` are allowed"#]],
    );
}

#[test]
fn constructors_elements_and_variables_given_what_they_take() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
abstract class Base<T>(val first: T, vararg more: Int, val make: (T) -> Int = { 1 })
class Text : Base<String>("a", 1, 2, make = { it.length })
class Named(s: String) : Base<String>(first = s)
object One : Base<Int>(1)
enum class Level(val weight: Int = 0) { LOW, HIGH(2), OTHER() { override fun toString() = "" } }
open class Plain
class Child() : Plain() { constructor(a: Int) : this() }
class Oneline { fun a() {} override fun toString() = "" }
interface Shown { private fun shown(): Int = 1 }
fun use(m: MutableMap<String, Any?>, l: MutableList<CharSequence>, n: Int?) {
    m["a"] = null
    l[0] = "a"
    var a: Any = 1
    a = "b"
    var c = n
    c = null
}
"#,
        expect![""],
    );
}

/// semadex: code of well-known projects that compiles, cut down to what was reported wrongly.
#[test]
fn extensions_functions_and_type_arguments_that_do_not_fit() {
    let fixture = r#"
//- /app/b/Lib.kt
package b
interface Many<out T>
interface Row<out T> : Many<T>
fun <T> Many<T>.head(): T = TODO()
fun <T> Row<T>.head(): T = TODO()
fun <T> Many<T>.keep(predicate: (T) -> Boolean): Many<T> = this
fun String.cut(): String = this
fun String?.orNone(): String = this ?: ""
fun String.shown(): String = this
fun String?.shown(): String = this ?: ""
val String.end: Int get() = 0
open class Problem(val message: String?)
interface Root { fun paths(): String }
//- /app/b/Use.kt
package b
class Names(val all: Row<String>?, val sizes: Row<Int>)
fun element(names: Row<String>): Int = names.head()
fun fine(names: Row<String>): String = names.head()
fun cut(name: String?) = name.cut()
fun chained(names: Names?) = names?.all.head()
fun last(name: String?) = name.end
fun taken(name: String?) = name.orNone() + name.shown() + name?.cut()
fun checked(name: String?) = if (name != null) name.cut() else ""
fun filtered(names: Row<String>) = names.keep("a")
fun make(all: Row<String>, sizes: Row<Int>) = Names(sizes, all)
fun made(all: Row<String>, sizes: Row<Int>) = Names(all, sizes)
class Bytes(val data: List<Int>) { operator fun get(at: Int): Byte = data[at] }
class Failure(message: Int) : Problem(message)
class Told(message: String) : Problem(message)
class Folder : Root { private fun paths(): String = "" }
"#;
    check_errors(
        fixture,
        expect![[r#"
            [return-type-mismatch] 3: Return type mismatch: expected `Int`, actual `String`
            [unsafe-call] 5: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `String?`
            [unsafe-call] 6: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `Row<String>?`
            [unsafe-call] 7: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `String?`
            [type-mismatch] 10: Argument type mismatch: expected `(T) -> Boolean`, actual `String`
            [type-mismatch] 11: Argument type mismatch: expected `Row<String>?`, actual `Row<Int>`
            [type-mismatch] 11: Argument type mismatch: expected `Row<Int>`, actual `Row<String>`
            [return-type-mismatch] 13: Return type mismatch: expected `Byte`, actual `Int`
            [type-mismatch] 14: Argument type mismatch: expected `String?`, actual `Int`
            [missing-override] 16: `paths` hides a member of supertype `Root` and needs `override`"#]],
    );
}

#[test]
fn parts_functions_and_casts_that_do_not_fit() {
    let fixture = r#"
//- /app/b/Lib.kt
package b
class Node(val size: Int)
class Two(val name: String, val node: Node) {
    operator fun component1(): String = name
    operator fun component2(): Node = node
}
fun put(node: Node, name: String) {}
fun <T> T.taken(block: (T) -> Unit): T = this
//- /app/b/Use.kt
package b
fun parts(two: Two) { val (name, node) = two; put(name, node) }
fun right(two: Two) { val (name, node) = two; put(node, name) }
fun value(node: Node) = node.taken(Node(1))
fun function(size: Int, part: (Int) -> Int) { put(part, "a") }
fun cast(value: Any): Int = (value as? Node)?.size
fun branches(name: String): Boolean = when (name) { "a" -> "x"; else -> true }
"#;
    check_errors(
        fixture,
        expect![[r#"
        [type-mismatch] 2: Argument type mismatch: expected `Node`, actual `String`
        [type-mismatch] 2: Argument type mismatch: expected `String`, actual `Node`
        [type-mismatch] 4: Argument type mismatch: expected `(T) -> Unit`, actual `Node`
        [type-mismatch] 5: Argument type mismatch: expected `Node`, actual `(Int) -> Int`
        [return-type-mismatch] 6: Return type mismatch: expected `Int`, actual `Int?`
        [return-type-mismatch] 7: Return type mismatch: expected `Boolean`, actual `String`"#]],
    );
}

/// semadex: each call of a chain asked twice about the one before.
#[test]
fn a_long_chain_of_calls_is_checked_in_time() {
    let chain = ".next()".repeat(40);
    let chain_of_parts = ".part(1)".repeat(40);
    let fixture = format!(
        "//- /app/b/Use.kt\npackage b\nclass Step<T> {{ fun next(): Step<T> = this; fun <A> part(a: A): Step<T> = this; val size = 1 }}\nfun use(step: Step<Int>): String = step{chain}.size\nfun parts(step: Step<Int>): String = step{chain_of_parts}.next().size\n"
    );
    check_errors(
        &fixture,
        expect![[r#"
            [return-type-mismatch] 3: Return type mismatch: expected `String`, actual `Int`
            [return-type-mismatch] 4: Return type mismatch: expected `String`, actual `Int`"#]],
    );
}

#[test]
fn what_well_known_projects_write_is_right() {
    let cases = [
        (
            "an index after a safe call is in its chain",
            r#"
//- /app/Use.kt
package app
class Holder(val tags: List<Int>)
fun read(holder: Holder?) = holder?.tags[0]
"#,
        ),
        (
            "a property that is a function hides Kotlin's function of its name",
            r#"
//- /app/Use.kt
package app
val run = { value: Int -> value + 1 }
fun more(): Int = run(2)
"#,
        ),
        (
            "a parameter in the superclass's arguments isn't the member of its name",
            r#"
//- /app/Use.kt
package app
class Client
abstract class Base(val made: Client) { val client: Client = made }
class Mine(client: (Int) -> Client, version: Int) : Base(client(version))
open class Socket { open fun onClose(status: Int) {} }
class Listening : Socket() {
    val onClose: (String) -> Unit = {}
    fun close(status: String) = onClose(status)
}
fun Any?.whenPresent(block: (Any?) -> Unit) = block(this)
fun give(value: Any?): Any? = value
fun use() = give { 1 }
"#,
        ),
        (
            "guards of a when",
            r#"
//- /app/Use.kt
package app
interface Shape
class Circle(val radius: Int, val note: String?) : Shape
class Square(val side: Int) : Shape
fun use(shape: Shape): Int = when (shape) {
    is Circle if shape.radius > 1 -> shape.radius
    is Circle if shape.note != null -> shape.note.length
    is Circle -> shape.radius
    is Square -> shape.side
    else -> 0
}
fun again(text: String?): Int = when (text) {
    null if false -> 0
    else -> 1
}
"#,
        ),
        (
            "an extension isn't chosen for a class of a missing library",
            r#"
//- /app/Use.kt
package app
import com.missing.Base
class Mine : Base()
class Other
class Wrong
class Right { val text: String = "" }
fun Other.convert(): Wrong = TODO()
fun Base.convert(): Right = TODO()
val Other.part: Wrong get() = TODO()
val Base.part: Right get() = TODO()
fun use(mine: Mine) {
    mine.convert().text.length
    mine.part.text.length
}
"#,
        ),
        (
            "names under a receiver that isn't known",
            r#"
//- /app/Use.kt
package app
import com.missing.build
val name: Int = 1
fun close(all: Boolean) {}
fun use(text: Int) {}
fun use() {
    build {
        first.second()
        val text: String = name
        close()
        use(name, 1)
    }
}
"#,
        ),
        (
            "one of two types",
            r#"
//- /app/Use.kt
package app
interface Openable { fun open(): Int }
class Box<T> : Openable { override fun open(): Int = 1 }
class Crate<T> : Openable { override fun open(): Int = 2 }
fun use(value: Any): Int {
    if (value is Box<*> || value is Crate<*>) return value.open()
    return 0
}
"#,
        ),
        (
            "an accessor of a Java record",
            r#"
//- /app/Point.java
package app;
public record Point(int left, String right) { }
//- /app/Use.kt
package app
fun use(point: Point): Int = point.left() + point.right.length
"#,
        ),
        (
            "a type parameter that is never null",
            r#"
//- /app/Use.kt
package app
fun <T> given(value: T?, other: T & Any): T & Any = value ?: other
fun <T> plain(value: T & Any): Any = value
"#,
        ),
        (
            "a function type with a receiver that is called with it",
            r#"
//- /app/Use.kt
package app
class Scope { fun add(name: String) {} }
class Module(val definition: Scope.(Int) -> Unit) {
    fun load(scope: Scope) { definition(scope, 1) }
}
"#,
        ),
        (
            "a property of a function type before a function further out",
            r#"
//- /app/Use.kt
package app
fun handler(name: String): String = name
class Server(val handler: (Int) -> Int) {
    fun run(): Int = handler(1)
}
"#,
        ),
        (
            "a class declared in a function",
            r#"
//- /app/Use.kt
package app
class Item(val outer: String)
fun use() {
    class Item(val inner: Int)
    val item: Item = Item(1)
    item.inner
}
"#,
        ),
        (
            "a protected member of another class gives way to an extension",
            r#"
//- /app/Use.kt
package app
open class Base { protected val size: String = "" }
val Base.size: Int get() = 1
fun use(base: Base): Int = base.size
"#,
        ),
        (
            "a delegate that is provided",
            r#"
//- /kotlin/reflect/KProperty.kt
package kotlin.reflect
interface KProperty<out V>
//- /app/Use.kt
package app
import kotlin.reflect.KProperty
class Value { operator fun getValue(owner: Any?, property: KProperty<*>): Int = 1 }
class Provider { operator fun provideDelegate(owner: Any?, property: KProperty<*>): Value = Value() }
val number: Int by Provider()
class Holder { val inside by Provider() }
fun use(): Int = Holder().inside
"#,
        ),
        (
            "bounds of bounds",
            r#"
//- /app/Use.kt
package app
open class Node { fun remove(): Boolean = true }
fun <N : Node, T : N> use(value: T): Boolean = value.remove()
"#,
        ),
        (
            "an annotation is an annotation",
            r#"
//- /kotlin/Annotation.kt
package kotlin
interface Annotation
//- /app/Use.kt
package app
annotation class Named(val name: String)
fun take(annotation: Annotation) {}
fun use(named: Named) { take(named) }
"#,
        ),
        (
            "external members of an external class",
            r#"
//- /app/Use.kt
package app
external class Element {
    fun click()
    val name: String
    companion object { fun make(): Element }
}
"#,
        ),
        (
            "names of Kotlin's own under a Java import",
            r#"
//- /java/util/List.java
package java.util;
public interface List<E> { E get(int index); }
//- /java/util/Scanner.java
package java.util;
public class Scanner { }
//- /app/Use.kt
package app
import java.util.*
fun make(): kotlin.collections.List<String> = TODO()
fun use(scanner: Scanner): List<String> = make()
"#,
        ),
        (
            "a function before what makes an interface of it",
            r#"
//- /app/Use.kt
package app
fun interface Provider<T> : () -> T?
class Login(val name: String)
fun custom(header: String, provider: () -> Login?): String = header
object Basic {
    operator fun invoke(provider: () -> Login?) = custom("a", provider)
    operator fun invoke(provider: Provider<Login>) = Basic(provider::invoke)
    operator fun invoke(login: Login): String = Basic { login }
}
"#,
        ),
        (
            "a property of the file named after `::`",
            r#"
//- /app/Use.kt
package app
val top: Int get() = 77
fun <T> every(vararg found: T): T = TODO()
class Holder {
    fun use() {
        every(::top)
        every<Any>(::top)
    }
}
"#,
        ),
        (
            "a value whose type parameter is a function",
            r#"
//- /app/Use.kt
package app
class Slot<T : Any>(val captured: T)
fun <T : () -> R, R> Slot<T>.call(): R = captured.invoke()
fun <T : (A) -> R, R, A> Slot<T>.call(given: A): R = captured(given)
"#,
        ),
        (
            "a property of an object that overrides without a type",
            r#"
//- /app/Use.kt
package app
interface Counter { val value: Int; fun increment(): Int }
fun counter() = object : Counter {
    override var value = 0
    override fun increment(): Int { value = 2; return value }
}
"#,
        ),
        (
            "context parameters",
            r#"
//- /app/Use.kt
package app
class Logger { fun log(text: String) {} }
context(logger: Logger) val tag: Int get() { logger.log(""); return 1 }
fun <R> within(logger: Logger, block: context(Logger) () -> R): R = block(logger)
fun use() { within(Logger()) { 1 } }
"#,
        ),
        (
            "infix functions of a body",
            r#"
//- /app/Use.kt
package app
fun use() {
    infix fun String.should(other: String) = println(other)
    "a" should "b"
}
"#,
        ),
        (
            "a parameter called on a receiver before a function of the name",
            r#"
//- /app/Use.kt
package app
fun String.change(): Int = 1
fun use(text: String?, change: String.() -> String): String? = text?.change()
"#,
        ),
        (
            "an object that extends two and is an argument",
            r#"
//- /app/Use.kt
package app
interface Runs<T> { val statement: T }
abstract class Statement(val type: Int)
fun <T> run(given: T): T = given
fun use() {
    run(object : Statement(1), Runs<Statement> {
        override val statement: Statement
            get() = this
    })
}
"#,
        ),
        (
            "infix `get` after a lambda",
            r#"
//- /app/Use.kt
package app
class Found { infix fun get(key: Int): Int = key }
fun insert(block: (Int) -> Unit): Found = Found()
fun use(): Int {
    val id = insert {
        println(it)
    } get (1)
    return id
}
"#,
        ),
        (
            "a nested class of what an object extends",
            r#"
//- /app/Tables.kt
package tables
open class Table {
    inner class PrimaryKey(vararg val columns: Any)
    open val primaryKey: PrimaryKey? = null
}
abstract class IdTable<T : Any> : Table()
//- /app/Use.kt
package app
import tables.IdTable
fun use(): Any {
    val inferred = object : IdTable<String>() {
        override val primaryKey = PrimaryKey(1)
    }
    return object : IdTable<String>() {
        override val primaryKey: PrimaryKey = PrimaryKey(inferred)
    }
}
"#,
        ),
        (
            "a class with the name of what it extends inside",
            r#"
//- /app/Use.kt
package app
interface Browser { fun go() }
class Web : Browser {
    override fun go() {}
    private enum class Browser { FIRST }
}
"#,
        ),
        (
            "a nested class further out than one of the name",
            r#"
//- /app/Use.kt
package app
class Content {
    class Meta
    class Part {
        class Content
        val meta: app.Content.Meta? = null
        val same: Content.Meta? = null
    }
}
"#,
        ),
        (
            "a class whose property has its name",
            r#"
//- /app/Use.kt
package app
enum class Kind { ALL, ONE }
class Projection(val names: List<String>, val Kind: Kind) {
    companion object { fun all(names: List<String>): Projection = Projection(names, Kind.ALL) }
}
class Nested(val Kind: Kind) {
    object Defaults { val all = Kind.ALL }
}
"#,
        ),
        (
            "a class that is a function",
            r#"
//- /app/Use.kt
package app
interface Ready : () -> Int { val name: String }
fun use(all: List<Ready>): List<Int> = all.map { check -> check() }
"#,
        ),
        (
            "a member of an object's generic superclass, imported",
            r#"
//- /app/Json.kt
package json
class Lens<T> { fun <R> map(block: (T) -> R): Lens<R> = TODO() }
class Body { companion object }
open class Json<NODE : Any> {
    fun Body.Companion.json(): Lens<NODE> = TODO()
}
class Node { val isArray: Boolean = TODO() }
object Jackson : Json<Node>()
//- /app/Use.kt
package app
import json.Body
import json.Jackson.json
fun use(): Any = Body.json().map { node -> node.isArray }
"#,
        ),
        (
            "a class and a function imported under one name",
            r#"
//- /app/First.kt
package first
class Text
class Assistant(val contents: List<Text> = emptyList())
//- /app/Second.kt
package second
class Part
class Message { companion object { fun Assistant(contents: List<Part>, name: String? = null): Message = Message() } }
//- /app/Use.kt
package app
import first.Assistant
import second.Message
import second.Message.Companion.Assistant
import second.Part
fun use(parts: List<Part>): Message = Assistant(parts)
fun named(parts: List<Part>): Message = Assistant(parts, "a")
"#,
        ),
        (
            "a function that gives way to every other",
            r#"
//- /app/Use.kt
package app
annotation class LowPriorityInOverloadResolution
open class Column<T>
class Money<T> : Column<T>() { val amount: Int = 1 }
open class Table {
    @LowPriorityInOverloadResolution
    fun <T : Any, C : Column<T>> C.nullable(): Column<T?> = TODO()
}
fun <T> Money<T>.nullable(): Money<T?> = TODO()
object Account : Table() { val money = Money<Int>().nullable() }
fun use(): Int = Account.money.amount
"#,
        ),
        (
            "an object of a class that needs opting in",
            r#"
//- /app/Use.kt
package app
@RequiresOptIn annotation class Internal
@Internal abstract class Databases { fun primary(): Int = 1 }
class Manager {
    @OptIn(Internal::class)
    private val databases = object : Databases() {}
    fun own(): Int = databases.primary()
}
"#,
        ),
        (
            "a private constructor beside another one",
            r#"
//- /app/Model.kt
package app
class Value private constructor(val a: Int) {
    constructor(b: String) : this(1)
    constructor(b: List<Int>) : this(2)
}
//- /app/Use.kt
package app
import com.missing.Thing
fun use(thing: Thing): Value = Value(thing)
"#,
        ),
        (
            "a missing library's class that Kotlin has one of",
            r#"
//- /app/Use.kt
package app
import com.missing.Comparator
import com.missing.Pair
fun use(): Pair<Int> = Pair(1)
fun other(): Comparator = Comparator("a", 1)
"#,
        ),
        (
            "an `else` with a guard",
            r#"
//- /app/Use.kt
package app
fun ready(): Boolean = TODO()
fun use(type: String?): Int = when (type) {
    "a" -> 1
    else if ready() -> 2
    else -> 3
}
"#,
        ),
        (
            "a function of a body beside one of the name further out",
            r#"
//- /app/Use.kt
package app
fun row(first: String, second: String): Int = 1
fun use(): Int {
    fun row(given: Int): Int = row("a", "b")
    return row(1)
}
"#,
        ),
        (
            "a private property whose getter a Java class has",
            r#"
//- /app/Model.kt
package app
class Own : com.missing.Settings() {
    private var names = "a"
    override fun getNames(): String = names
}
//- /app/Use.kt
package app
fun use(own: Own): String = own.names
"#,
        ),
        (
            "a script for a shell",
            r##"
//- /app/tool.kt
#!/usr/bin/env kotlin
package app
println("hello")
"##,
        ),
    ];
    let mut wrong = Vec::new();
    for (what, text) in cases {
        let fixture = Fixture::with_mini_stdlib(text);
        let file = if text.contains("/app/tool.kt") {
            "/app/tool.kt"
        } else {
            "/app/Use.kt"
        };
        let found: Vec<String> = analysis(&fixture)
            .diagnostics(fixture.file(file), &crate::DiagnosticsConfig::default())
            .unwrap()
            .into_iter()
            .filter(|diagnostic| {
                diagnostic.severity == crate::Severity::Error
                    && !diagnostic.message.contains("missing")
            })
            .map(|diagnostic| diagnostic.message)
            .collect();
        if !found.is_empty() {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn what_calls_with_lambdas_and_pairs_give_is_known() {
    let fixture = r#"
//- /app/b/Library.kt
package b
class Row(val name: String?, val size: Int)
fun up(text: String): String = text
fun size(value: Int): Int = value
//- /app/b/Use.kt
package b
fun length(row: Row): Int = row.name?.let { it.length }
fun text(row: Row): Int = row.let { it.name }
fun held(rows: List<Row>): List<String> = rows.map { it.size }
fun inside(row: Row): String = with(row) { size }
fun paired(row: Row): Pair<String, Int> = row.name to row.size
fun made(row: Row): Pair<Int, Int> = Pair(up("a"), row.size)
fun sum(row: Row): Byte = row.size + 1
fun named(row: Row) = row.name.let(::up)
fun other(row: Row) = row.size.let(::up)
// right
fun length2(row: Row): Int? = row.name?.let { it.length }
fun number(row: Row): Long = row.let { 1 }
fun wide(rows: List<Row>): List<Any?> = rows.map { it.size }
fun pair(row: Row): Pair<Any, Any?> = row.size to row.name
fun long(row: Row): Pair<Long, Int?> = Pair(1, row.size)
fun checked(row: Row): String { val name = row.name; return if (name != null) name.let(::up) else "" }
fun chosen(row: Row): Int = row.size.let(::size)
"#;
    check_errors(
        fixture,
        expect![[r#"
        [return-type-mismatch] 2: Return type mismatch: expected `Int`, actual `Int?`
        [return-type-mismatch] 3: Return type mismatch: expected `Int`, actual `String?`
        [return-type-mismatch] 4: Return type mismatch: expected `List<String>`, actual `List<Int>`
        [return-type-mismatch] 5: Return type mismatch: expected `String`, actual `Int`
        [return-type-mismatch] 6: Return type mismatch: expected `Pair<String, Int>`, actual `Pair<String?, Int>`
        [return-type-mismatch] 7: Return type mismatch: expected `Pair<Int, Int>`, actual `Pair<String, Int>`
        [return-type-mismatch] 8: Return type mismatch: expected `Byte`, actual `Int`
        [type-mismatch] 9: Argument type mismatch: expected `(String?) -> R`, actual `(String) -> String`
        [type-mismatch] 10: Argument type mismatch: expected `(Int) -> R`, actual `(String) -> String`"#]],
    );
}

#[test]
fn a_function_that_is_not_infix_is_no_infix_call() {
    let fixture = r#"
//- /app/b/Use.kt
package b
class Field
class Name { fun plus(other: Any?): Name = this }
infix fun Name.plus(field: Field): Field = field
fun wanted(field: Field) {}
fun use(name: Name, field: Field) = wanted(name plus field)
"#;
    check_errors(fixture, expect![[""]]);
}

#[test]
fn what_is_looked_for_in_a_collection_is_of_its_type() {
    let fixture = r#"
//- /lib/kotlin/collections/More.kt
package kotlin.collections
interface MutableSet<E> : Collection<E> { fun add(element: E): Boolean }
operator fun <T> Iterable<T>.contains(element: T): Boolean = true
operator fun <K, V> Map<out K, V>.get(key: K): V? = null
operator fun <K, V> MutableMap<K, V>.set(key: K, value: V) {}
//- /app/b/Use.kt
package b
fun has(names: List<String>, size: Int) = size in names
fun read(sizes: Map<String, Int>, size: Int) = sizes[size]
fun write(sizes: MutableMap<String, Int>, key: String?) { sizes[key] = 1 }
fun add(names: MutableSet<String>) { names.add(null) }
fun right(names: List<String>, sizes: MutableMap<String, Int>, any: Any) {
    any in names
    "a" in names
    sizes["a"]
    sizes["a"] = 1
}
"#;
    check_errors(
        fixture,
        expect![[r#"
        [type-mismatch] 2: Argument type mismatch: expected `String`, actual `Int`
        [type-mismatch] 3: Argument type mismatch: expected `String`, actual `Int`
        [type-mismatch] 4: Argument type mismatch: expected `String`, actual `String?`
        [type-mismatch] 5: Argument type mismatch: expected `String`, actual `Nothing?`"#]],
    );
}

#[test]
fn objects_and_classes_in_functions_override_what_they_have_to() {
    let fixture = r#"
//- /app/b/Listener.kt
package b
interface Listener<T> { val name: String; fun on(event: T); fun off() {} }
abstract class Base : Listener<Int> { override val name: String = "" }
//- /app/b/Use.kt
package b
val nothing = object : Listener<String> { override val name: String = "" }
val wrong = object : Listener<String> {
    override val name: String = ""
    override fun on(event: Int) {}
}
fun use(other: Listener<Int>) {
    val hidden = object : Base() { fun on(event: Int) {} }
    class Local : Base()
    class Named(override val name: String) : Listener<Int> { override fun on(event: Int) {}
        override fun gone() {} }
}
// right
fun right(other: Listener<Int>) {
    val a = object : Listener<String> { override val name = ""; override fun on(event: String) {} }
    val b = object : Listener<Int> by other { override fun off() {} }
    val c = object : Base(), Listener<Int> { override fun on(event: Int) {}
        fun on(event: String) {} }
    abstract class Local : Base()
    class Whole : Local() { override fun on(event: Int) {} }
    class Generic<T> : Listener<T> { override val name = ""; override fun on(event: T) {} }
}
"#;
    check_errors(
        fixture,
        expect![[r#"
        [abstract-member-not-implemented] 2: This `object` doesn't implement abstract member `on` of `Listener`
        [abstract-member-not-implemented] 3: This `object` doesn't implement abstract member `on` of `Listener`
        [nothing-to-override] 5: `on` overrides nothing
        [missing-override] 8: `on` hides a member of supertype `Listener` and needs `override`
        [abstract-member-not-implemented] 9: Class `Local` isn't abstract and doesn't implement abstract member `on` of `Listener`
        [nothing-to-override] 11: `gone` overrides nothing"#]],
    );
}

#[test]
fn calls_that_no_function_or_more_than_one_takes() {
    let fixture = r#"
//- /app/b/Library.kt
package b
fun over(value: String?) = 1
fun over(value: Int?) = 2
fun <T : Comparable<T>> largest(first: T, second: T): T = first
open class Money : Comparable<Money> { override fun compareTo(other: Money): Int = 0 }
class Coin : Money()
class Note : Money()
//- /java/b/Worker.java
package b;
public class Worker {
    public String getName() { return ""; }
    public void setName(String name) {}
}
//- /app/b/Use.kt
package b
fun two() = over(null)
fun one(size: Int?) = over(size)
fun compared() = largest("a", 1)
fun same() = largest(Coin(), Note())
fun left(name: String?): String { name.let { return it } }
fun leftRight(name: String?): String? { name.let { return it } }
fun set(worker: Worker) { worker.name = 1 }
fun setRight(worker: Worker) { worker.name = "a" }
"#;
    check_errors(
        fixture,
        expect![[r#"
            [argument-mismatch] 2: 2 `over` overloads take these arguments and none is the closest
            [argument-mismatch] 4: No `largest` takes these arguments
            [return-type-mismatch] 6: Return type mismatch: expected `String`, actual `String?`
            [type-mismatch] 8: Assignment type mismatch: expected `String!`, actual `Int`"#]],
    );
}

#[test]
fn a_comparison_with_the_compiler_found_these() {
    let fixture = r#"
//- /app/a/Elsewhere.kt
package a
class Elsewhere
//- /app/b/Library.kt
package b
class Builder(val size: Int) { fun number(): Double = 1.0 }
class Pair2(val first: Int) { operator fun component1(): Int = first }
class Tagged(val tags: List<Int>?)
fun <T, R> withIt(value: T, block: T.() -> R): R = value.block()
fun <T, R> T.pass(block: (T) -> R): R = block(this)
//- /app/b/Use.kt
package b
val List<*>.half: Int
    get() = size / 2
fun missing(value: Elsewhere) {}
fun text(): String = withIt(Builder(1)) {
    size
    number()
}
fun calls(block: (() -> Int)?) = block.invoke()
fun parts(pair: Pair2?) { pair.pass { (first) -> first } }
fun rest(value: Any): Int = when (value) { is Int -> 1; is String -> 2 }
fun all(value: Any): Int = when (value) { is Int -> 1; is Any -> 2 }
fun index(holder: Tagged?) = holder?.tags[0]
class Counter {
    val count: Int = 1
        private set
}
fun List<Int>?.many(): Int = size
fun List<Int>?.manyRight(): Int { if (this == null) return 0; return size }
fun number(value: Int): Int { when (value) { 1 -> return 2 } }
fun numberRight(value: Int): Int { when (value) { 1 -> return 2; else -> return 3 } }
"#;
    check_errors(
        fixture,
        expect![[r#"
            [missing-operator] 3: `Int` has no `div()`, which this needs
            [missing-import] 4: `Elsewhere` isn't imported: `import a.Elsewhere` | Import `a.Elsewhere`: "\nimport a.Elsewhere\n"
            [return-type-mismatch] 7: Return type mismatch: expected `String`, actual `Double`
            [unsafe-call] 9: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `(() -> Int)?`
            [missing-operator] 10: `Pair2?` has no `component1()`, which this needs
            [non-exhaustive-when] 11: A `when` whose value is used needs an `else` branch | Add an `else` branch: "; else -> TODO()"
            [missing-operator] 13: `List<Int>?` has no `get()`, which this needs
            [invalid-declaration] 16: `count` is a `val`: it can't have a setter
            [unsafe-call] 18: Only safe (`?.`) or non-null asserted (`!!.`) calls are allowed on a receiver of type `List<Int>?`
            [missing-return] 20: Missing `return` statement"#]],
    );
}

/// semadex: what is wrong in the script at `path`.
fn check_script(path: &str, text: &str, expected: Expect) {
    let fixture = Fixture::with_mini_stdlib(&format!("//- {path}\n{text}"));
    let config = crate::DiagnosticsConfig::default();
    check_file_diagnostics(path, fixture, config, expected);
}

/// semadex: one that `kotlin` runs is judged like any other code, but
/// Gradle may give a script more names than are known.
#[test]
fn scripts_are_judged_by_what_runs_them() {
    let text = r#"fun twice(n: Int) = n.plus(n)
println(twice("b"))
missing()
if (args.size > 1) { val n: Int = "a"; println(n.nothing) }
fun late(): Int = "a"
fun later() = missing()
"#;
    check_script(
        "/tools/make.main.kts",
        text,
        expect![[r#"
        [type-mismatch] 2: Argument type mismatch: expected `Int`, actual `String`
        [unresolved-reference] 3: Unresolved reference `missing`
        [type-mismatch] 4: Initializer type mismatch: expected `Int`, actual `String`
        [unresolved-reference] 4: Unresolved reference `nothing`
        [return-type-mismatch] 5: Return type mismatch: expected `Int`, actual `String`
        [unresolved-reference] 6: Unresolved reference `missing`"#]],
    );
    check_script("/tools/make.gradle.kts", text, expect![[r#""#]]);
}

/// semadex: what `kotlin` gives a script, and names it takes apart.
#[test]
fn a_right_script_has_no_errors() {
    let text = r#"#!/usr/bin/env kotlin
@file:DependsOn("a:b:1")
@file:Repository("https://repo.example.com")
data class Two(val number: Int, val text: String)
val name: String? = if (args.size > 0) "a" else null
val (count, label) = Two(1, "one")
println(count.plus(1) + label.length)
println(__FILE__)
fun later(): Int = number + label.length
val (number, _) = Two(4, "four")
if (name == null) {
    println("none")
} else {
    println(name.length)
}
var total = 0
while (total < 3) total++
class Box(val value: Int) { fun more() = value + total }
println(Box(2).more())
fun fail(): Nothing = TODO()
fail()
fun after(): Int = "s".length
"#;
    check_script("/tools/make.main.kts", text, expect![""]);
}

/// What Kotest writes.
#[test]
fn chains_contracts_and_overloads_of_kotest_are_right() {
    check_errors(
        r#"
//- /app/b/Use.kt
package b
interface Terms { infix fun Unit.implies(b: Boolean); fun returns() }
fun contract(f: Terms.() -> Unit) {}
interface Matcher<in T>
infix fun <T> T.should(m: Matcher<T>) {}
inline fun <reified T> beA() = object : Matcher<Any?> {}
fun <T : Any> T.beString() = this should beA<String>()
fun afterwards() {}

sealed interface Exit { class Cancelled(val reason: String) : Exit; object Done : Exit }
fun Exit.beCancelled(): Exit.Cancelled {
    contract { returns() implies (this@beCancelled is Exit.Cancelled) }
    return this as Exit.Cancelled
}
fun Exit.beCancelled(why: String): Exit.Cancelled {
    return beCancelled().also { reason.length }
}

interface Scope
interface Built { fun config(n: Int, f: Scope.() -> Unit) }
abstract class Root : Scope { abstract fun test(name: String): Built }
fun <T> Root.each(name: (T) -> String, t: T, test: Scope.(T) -> Unit) {
    test(name(t)).config(1) { this.test(t) }
}

interface Closed<T> { val start: T }
class Ints(override val start: Int) : Closed<Int>
class Moment
fun Closed<Moment>.random(): Moment = start
fun Ints.random(): String = ""
fun number(ints: Ints): Int = ints.random().length

class Stream
object System { val out = Stream(); val err = Stream(); fun setOut(s: Stream) {}; fun setErr(s: Stream) {} }
class Streams(val out: Stream, val err: Stream)
fun last(): Streams? = null
fun restore() {
    val installed = last()
    // only what is ours
    if (installed != null) {
        if (System.out === installed.out) System.setOut(installed.out)
        if (System.err === installed.err) System.setErr(installed.err)
    }
}
fun <T> scoped(f: () -> T): T {
    try {
        return f()
    } finally {
        val installed = last()
        // only what is ours
        if (installed != null) {
            if (System.out === installed.out) System.setOut(installed.out)
            if (System.err === installed.err) System.setErr(installed.err)
        }
    }
}
fun cleaned(f: () -> String?): Int {
    val text = f()
    var other: String? = null
    try {
        if (text == null) return 0
        other = f()
    } finally {
        other = "x"
    }
    return text.length + other.length
}
class Ior { fun isRight() = true }
fun <T> softly(t: T, f: T.(T) -> Unit): T = t
fun <K, V, C : Map<K, V>> C.forOne(f: (Map.Entry<K, V>) -> Unit): C = this
fun <T> Array<T>.forOne(f: (T) -> Unit): Array<T> = this
fun <T, C : Collection<T>> C.forOne(f: (T) -> Unit): C = this
fun ior(all: List<Ior>) {
    softly(all) { forOne { it.isRight() } }
}
"#,
        expect![[r#""#]],
    );
}

/// What a class that isn't found may have, and what a file says it knows to
/// be hidden, is no error; what is only misspelled still is.
#[test]
fn names_that_may_come_from_what_is_not_found_are_left_alone() {
    let fixture = r#"
//- /app/a/A.kt
package a
enum class Side { BUY }
open class Known
"#;
    let text = |supertype: &str, import: &str| {
        format!(
            "{fixture}
//- /app/b/Use.kt
package b
import a.Side.values
import a.Side.valuez
import a.Known
{import}
class Marker : {supertype}() {{
    fun info(): Info? = null
    val other = object : {supertype}() {{ fun info(): Infos? = null }}
}}
fun outside(): Info? = null
"
        )
    };
    check_errors(
        &text("Contributor", "import plugin.Contributor"),
        expect![[r#"
            [unresolved-reference] 3: Unresolved import: `a.Side` has no `valuez`
            [unresolved-reference] 5: Unresolved import: `plugin.Contributor` is in no source or dependency (generated by a build that hasn't run?)
            [unresolved-reference] 10: Unresolved reference `Info`"#]],
    );
    check_errors(
        &text("Known", ""),
        expect![[r#"
            [unresolved-reference] 3: Unresolved import: `a.Side` has no `valuez`
            [unresolved-reference] 7: Unresolved reference `Info`
            [unresolved-reference] 8: Unresolved reference `Infos`
            [unresolved-reference] 10: Unresolved reference `Info`"#]],
    );
    let annotated = |suppressed: &str| {
        format!(
            "
//- /app/b/Use.kt
@file:Suppress(\"{suppressed}\")
package b
class Outer
fun <@Outer.OnlyInput T> same(one: T) {{}}
"
        )
    };
    check_errors(&annotated("INVISIBLE_REFERENCE"), expect![[""]]);
    check_errors(
        &annotated("unused"),
        expect!["[unresolved-reference] 4: Unresolved reference `OnlyInput`"],
    );
}

#[test]
fn a_library_says_what_is_public_and_of_which_type() {
    let code = "\
class A(val p: Int, private val q: Int) {
    constructor() : this(1, 2)
    @Suppress(\"x\") fun f() = 1
    public fun h() { fun local() = 1 }
    public val w get() = 1
    public val typed: Int = 1
    internal fun i() = 1
    @PublishedApi internal fun pub() = 1
    override fun toString() = \"a\"
}
public data class D(val a: Int) { val b: Int = 1 }
public enum class E { X { fun inX() = 1 } }
interface I { fun a() }
internal class Hidden { fun f() = 1 }
typealias T = String
public abstract class Base { internal abstract fun emit(): Int }
public open class Middle : Base() { override fun emit() = 1 }
public class Last : Middle() { override fun emit() = 2 }
";
    let expected = expect![[r#"
        [explicit-api] 2: Visibility must be specified in explicit API mode | Add `public`: "public "
        [explicit-api] 2: Visibility must be specified in explicit API mode | Add `public`: "public "
        [explicit-api] 3: Visibility must be specified in explicit API mode | Add `public`: "public "
        [explicit-api] 4: Visibility must be specified in explicit API mode | Add `public`: "public "
        [explicit-api] 4: Return type must be specified in explicit API mode
        [explicit-api] 6: Return type must be specified in explicit API mode
        [explicit-api] 9: Return type must be specified in explicit API mode
        [explicit-api] 10: Return type must be specified in explicit API mode
        [explicit-api] 14: Visibility must be specified in explicit API mode | Add `public`: "public "
        [explicit-api] 14: Visibility must be specified in explicit API mode | Add `public`: "public "
        [explicit-api] 16: Visibility must be specified in explicit API mode | Add `public`: "public ""#]];
    let of = |words: &str| format!("//- /app/b/Use.kt{words}\npackage b\n{code}");
    let config = crate::DiagnosticsConfig {
        only: vec![crate::Check::ExplicitApi],
        ..Default::default()
    };
    check_diagnostics(&of(" explicit-api"), config.clone(), expected);
    check_diagnostics(&of(""), config, expect![""]);
}

#[test]
fn an_extension_of_one_type_argument_is_none_of_a_type_parameter() {
    let fixture = "\
//- /app/a/Use.kt
package a
class Opt<A, E, V>
typealias Nul<E, V> = Opt<E?, E, V>
fun <I : Any, V : Any> Nul<I, I>.convert(s: String? = null, f: (I) -> V): Nul<V, V> = TODO()
fun <O> Opt<Boolean, Boolean, Boolean>.convert(f: (Boolean) -> O): Opt<O, O, O> = TODO()
fun <T : Comparable<T>> Opt<T?, T, T>.limit(): Opt<T?, T, T> = conv$0ert { it }
fun own(o: Opt<Boolean, Boolean, Boolean>) = o.convert { it }
";
    let of = |code: &str| format!("{}\n{code}", base_db::fixture::MINI_STDLIB);
    check_definition(&of(fixture), expect!["/app/a/Use.kt:4:convert"]);
    let own = fixture
        .replace("$0", "")
        .replace("o.convert", "o.conv$0ert");
    check_definition(&of(&own), expect!["/app/a/Use.kt:5:convert"]);
}

#[test]
fn the_name_that_was_meant_is_told_and_offered() {
    let code = "\
//- /app/util/Basket.kt
package util
class Basket
//- /app/b/Use.kt
package b
class Cart(val price: Int) { fun total() = price }
fun String.shout() = this
fun use(cart: Cart, name: String): Int {
    val amount = cart.totl()
    cart.prize
    name.shuot()
    val basket: Baskt? = null
    cart.price()
    return amuont + nothing
}
";
    let config = crate::DiagnosticsConfig {
        only: vec![crate::Check::UnresolvedReference],
        ..Default::default()
    };
    check_diagnostics(
        code,
        config,
        expect![[r#"
        [unresolved-reference] 5: Unresolved reference `totl`, did you mean `total`? | Change to `total`: "total"
        [unresolved-reference] 6: Unresolved reference `prize`, did you mean `price`? | Change to `price`: "price"
        [unresolved-reference] 7: Unresolved reference `shuot`, did you mean `shout`? | Change to `shout`: "shout"
        [unresolved-reference] 8: Unresolved reference `Baskt`, did you mean `Basket`? | Change to `Basket`: "Basket"
        [unresolved-reference] 10: Unresolved reference `amuont`, did you mean `amount`? | Change to `amount`: "amount"
        [unresolved-reference] 10: Unresolved reference `nothing`"#]],
    );
}

/// The lines that `rename` of the name at `$0` to `renamed` changes, as they are then.
fn lines_after_rename(fixture: &str) -> String {
    let marked = Fixture::with_mini_stdlib(fixture);
    let (file, offset) = marked.cursor();
    let change = match analysis(&marked).rename(file, offset, "renamed").unwrap() {
        Ok(change) => change,
        Err(error) => return error.to_string(),
    };
    let mut lines = Vec::new();
    for (file, mut edits) in change.edits {
        let mut text = marked.vfs.contents(file).unwrap().to_string();
        edits.sort_by_key(|edit| std::cmp::Reverse(edit.range.start));
        for edit in edits {
            let range = edit.range.start as usize..edit.range.end as usize;
            text.replace_range(range, &edit.new_text);
        }
        lines.extend(
            text.lines()
                .filter(|line| line.contains("renamed"))
                .map(str::to_owned),
        );
    }
    lines.join("\n")
}

#[test]
fn labels_go_with_what_they_name() {
    let class = r#"
//- /A.kt
class La$0b(val size: Int) {
    fun f() = run { this@Lab.size }
    inner class In { fun g() = this@Lab.size }
}
fun <T> run(block: () -> T): T = block()
"#;
    expect![[r#"
        class renamed(val size: Int) {
            fun f() = run { this@renamed.size }
            inner class In { fun g() = this@renamed.size }"#]]
    .assert_eq(&lines_after_rename(class));
    let function = r#"
//- /A.kt
inline fun mine(f: () -> Unit) = f()
fun String.own() = this@own.length
fun use(a: Boolean): Int {
    mine { if (a) return@mi$0ne }
    mine mine@{ if (a) return@mine }
    return 2
}
"#;
    expect![[r#"
        inline fun renamed(f: () -> Unit) = f()
            renamed { if (a) return@renamed }
            renamed mine@{ if (a) return@mine }"#]]
    .assert_eq(&lines_after_rename(function));
}

#[test]
fn an_alias_is_renamed_where_its_class_is_made() {
    let fixture = r#"
//- /A.kt
class Real(val a: Int)
typealias Ali$0as = Real
val made: Alias = Alias(1)
"#;
    expect![[r#"
        typealias renamed = Real
        val made: renamed = renamed(1)"#]]
    .assert_eq(&lines_after_rename(fixture));
}

#[test]
fn type_parameters_are_renamed_where_they_are_seen() {
    let of_class = r#"
//- /A.kt
class En<T$0 : Comparable<T>>(val type: List<T>) where T : Any {
    fun <K : T> a(k: K): T { return k as T }
    inner class In { fun x(t: T): T = t }
    class Nested<T>(val t: T)
    companion object { fun <T> make(t: T) = Nested<T>(t) }
}
"#;
    expect![[r#"
        class En<renamed : Comparable<renamed>>(val type: List<renamed>) where renamed : Any {
            fun <K : renamed> a(k: K): renamed { return k as renamed }
            inner class In { fun x(t: renamed): renamed = t }"#]]
    .assert_eq(&lines_after_rename(of_class));
    let reified = r#"
//- /A.kt
inline fun <reified R$0 : Any> kind(r: R?): Any { println(r); return R::class }
"#;
    expect!["inline fun <reified renamed : Any> kind(r: renamed?): Any { println(r); return renamed::class }"]
        .assert_eq(&lines_after_rename(reified));
}

#[test]
fn members_of_local_classes_and_anonymous_objects_are_known() {
    let fixture = r#"
//- /A.kt
class El { fun g$0o(a: Int): Int = a }
abstract class Abs(val given: El) { abstract fun a(): Int; fun based(): El = given }
private val one = object : Abs(El()) {
    private val d: El = El()
    private var late: El? = null
    override fun a(): Int = d.go(1) + based().go(2) + this.d.go(3)
    fun twice(): Int {
        late = El()
        reset()
        if (late == null) return 1
        return helper(late ?: d).go(4)
    }
    private fun reset() { late = null }
    private fun helper(e: El) = e
}
fun local() {
    class L(val p: El, q: El, private val o: El? = null) {
        val d = El()
        val r = q.go(5)
        fun x() = d.go(6) + p.go(7)
        fun y(): Int { if (o != null) return o.go(8); return 0 }
        fun z(other: L) = other.d.go(9) + this@L.d.go(10)
    }
    L(El(), El()).d.go(11)
    val o = object { val q = El() }
    o.q.go(12)
}
"#;
    let marked = Fixture::with_mini_stdlib(fixture);
    let (file, offset) = marked.cursor();
    let found = analysis(&marked).references(file, offset, false).unwrap();
    assert_eq!(found.len(), 12, "{found:?}");
    assert_eq!(analysis(&marked).unsure_uses(file, offset).unwrap(), []);
    expect!["This may be used in `return o.q + unknown.q` too, where what is before the name has a type that isn't known"].assert_eq(&lines_after_rename(
        r#"
//- /A.kt
fun use(unknown: Missing): Int {
    val o = object { val q$0 = 1 }
    return o.q + unknown.q
}
"#,
    ));
}

#[test]
fn what_a_builder_makes_is_known_from_what_it_is_given() {
    let fixture = r#"
//- /A.kt
interface Sink<in T> { fun yield(value: T); fun all(values: List<T>) }
class Bag<E> { fun add(element: E): Boolean = true; fun size(): Int = 0 }
fun <E> bag(fill: Bag<E>.() -> Unit): List<E> = TODO()
fun <T> flow(fill: Sink<T>.() -> Unit): List<T> = TODO()
fun <E> pass(bag: Bag<E>) {}
class El { fun g$0o(a: Int): Int = a }
val one = bag { add(El()) }
val two = flow { yield(El()) }
val every = flow { all(one) }
val nested = bag { add(bag { add(El()) }) }
val nullable = bag { add(null); this.add(El()) }
val given = bag { add(El()); pass(this) }
fun use(missing: Missing) {
    one.first().go(1)
    two.first().go(2)
    every.first().go(3)
    nested.first().first().go(4)
    nullable.first()?.go(5)
    given.first().go(6)
    missing.go(7)
    missing.go(7, 8)
    "a".go(9)
}
fun <T> List<T>.first(): T = TODO()
"#;
    let marked = Fixture::with_mini_stdlib(fixture);
    let (file, offset) = marked.cursor();
    let lines = |found: Vec<crate::FileRange>| -> Vec<usize> {
        let text = marked.vfs.contents(file).unwrap();
        let line = |start: u32| text[..start as usize].matches('\n').count() + 1;
        found.iter().map(|found| line(found.range.start)).collect()
    };
    let known = analysis(&marked).references(file, offset, false).unwrap();
    assert_eq!(lines(known), [14, 15, 16, 17, 18]);
    // What `pass` puts in isn't known, and `missing` isn't at all.
    let unsure = analysis(&marked).unsure_uses(file, offset).unwrap();
    assert_eq!(lines(unsure), [19, 20]);
}

#[test]
fn a_name_in_backticks_is_the_name_in_an_import_too() {
    let fixture = r#"
//- /A.kt
package a
class `-Wr$0iter` { companion object { fun String.own() = 1 } }
//- /B.kt
package b
import a.`-Writer`
import a.`-Writer`.Companion.own
val made = `-Writer`()
val own = "".own()
"#;
    expect![[r#"
        class renamed { companion object { fun String.own() = 1 } }
        import a.renamed
        import a.renamed.Companion.own
        val made = renamed()"#]]
    .assert_eq(&lines_after_rename(fixture));
}

#[test]
fn completion_knows_what_is_before_the_name_everywhere() {
    let start = "\
//- /A.kt
package a
class Pen(var color: String) { class Cap; fun draw(): Int = 1; companion object { val made = 1 } }
fun Pen.sketch() = 1
fun Pen.scribble() = 1
fun String.other() = 1
//- /B.kt
package b
import a.Pen
import a.sketch
";
    let at = |code: &str, take: usize, expected: Expect| {
        check_completions(&format!("{start}{code}"), take, expected);
    };
    at(
        "fun use(p: Pen) { p.$0color = \"\" }",
        3,
        expect![[r#"
            color Field
            draw Method
            toString Method"#]],
    );
    at("val c: Pen.$0Cap", 3, expect!["Cap Class"]);
    at(
        "val f = Pen::$0draw",
        3,
        expect![[r#"
            class Property
            color Field
            draw Method"#]],
    );
    at("fun use(p: Pen) = p::dr$0aw", 3, expect!["draw Method"]);
    at(
        "fun use(p: Pen) = p.sk$0etch()",
        3,
        expect!["sketch Function"],
    );
    at(
        "fun use(p: Pen) = p.sc$0()",
        3,
        expect!["scribble Function +import a.scribble"],
    );
    at(
        "class In<Txy> { class Nested; fun f(a: Ne$0) {} }",
        3,
        expect!["Nested Class"],
    );
    at(
        "class In<Txy> { fun f(a: Tx$0) {} }",
        3,
        expect!["Txy Class"],
    );
    at(
        "class In { class Nested; fun f() = Nes$0ted() }",
        3,
        expect!["Nested Class"],
    );
    at(
        "class In { fun Pen.paint() = 1; fun f(p: Pen) = p.pa$0int() }",
        3,
        expect!["paint Method"],
    );
    at("val d: a.Pe$0", 3, expect!["Pen Class"]);
    at("import a.Pen.Ca$0", 3, expect!["Cap Class"]);
    at(
        "@Marked(Pen::cl$0ass) fun f() = 1",
        3,
        expect!["class Property"],
    );
    at(
        "abstract class Ab { abstract fun f(): Any }\nfun f(p: Pen) = object : Ab() { override fun f() = p.dr$0aw() }",
        3,
        expect!["draw Method"],
    );
}

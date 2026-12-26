//! `//~ check` marks the lines that a check has to tell; it says nothing
//! about the others.

use base_db::fixture::Fixture;

use crate::diagnostics::{Check, DiagnosticsConfig, diagnostics};

/// What the checks know of libraries by its name.
const LIBRARIES: &str = r#"
//- /lib/kotlin/Numbers.kt
package kotlin
class LongRange
open class Throwable(message: String)
class IllegalStateException(message: String) : Throwable(message)
fun <R> synchronized(lock: Any, block: () -> R): R = TODO()
//- /lib/kotlin/ranges/Ranges.kt
package kotlin.ranges
infix fun Int.until(to: Int): Iterable<Int> = TODO()
infix fun Int.step(by: Int): Iterable<Int> = TODO()
//- /lib/kotlin/collections/More.kt
package kotlin.collections
interface MutableSet<E> : Collection<E> { fun remove(element: E): Boolean }
fun <T> mutableListOf(vararg elements: T): MutableList<T> = TODO()
fun <T> setOf(vararg elements: T): Collection<T> = TODO()
fun <K, V> mapOf(vararg pairs: Pair<K, V>): Map<K, V> = TODO()
fun <T> Iterable<T>.sorted(): List<T> = TODO()
fun <E> MutableList<E>.remove(element: E): Boolean = TODO()
fun <E> MutableList<E>.removeAt(index: Int): E = TODO()
val Collection<*>.indices: Iterable<Int> get() = TODO()
//- /lib/kotlin/text/Strings.kt
package kotlin.text
class Regex(val pattern: String)
fun String.toRegex(): Regex = TODO()
fun String.trim(): String = TODO()
fun String.uppercase(): String = TODO()
fun String.format(vararg args: Any?): String = TODO()
//- /lib/kotlin/io/Files.kt
package kotlin.io
fun print(message: Any?) {}
fun java.io.File.inputStream(): java.io.FileInputStream = TODO()
fun java.io.FileInputStream.readBytes(): Int = TODO()
fun <T> java.io.FileInputStream.use(block: (java.io.FileInputStream) -> T): T = TODO()
//- /lib/java/io/File.java
package java.io;
public class File { public File(String path) {} }
//- /lib/java/io/FileInputStream.java
package java.io;
public class FileInputStream {
    public FileInputStream(String path) {}
    public int read() { return 0; }
    public void close() {}
}
//- /lib/java/lang/Thread.java
package java.lang;
public class Thread { public static void sleep(long millis) {} }
//- /lib/java/math/BigDecimal.java
package java.math;
public class BigDecimal { public BigDecimal(double value) {} public BigDecimal(String value) {} }
//- /lib/java/text/SimpleDateFormat.java
package java.text;
public class SimpleDateFormat { public SimpleDateFormat(String pattern) {} }
//- /lib/kotlinx/coroutines/Coroutines.kt
package kotlinx.coroutines
interface Deferred<T> { suspend fun await(): T }
fun <T> async(block: suspend () -> T): Deferred<T> = TODO()
fun <T> runBlocking(block: suspend () -> T): T = TODO()
suspend fun <T> withContext(block: suspend () -> T): T = TODO()
"#;

/// The checks of `mistakes`.
fn own_checks() -> Vec<Check> {
    let first = Check::ALL
        .iter()
        .position(|check| *check == Check::UnusedExpression)
        .unwrap();
    Check::ALL[first..].to_vec()
}

fn check(code: &str) {
    let fixture = Fixture::with_mini_stdlib(&format!(
        "{LIBRARIES}\n//- /app/a/Use.kt\npackage a\n{code}"
    ));
    let file = fixture.file("/app/a/Use.kt");
    let config = DiagnosticsConfig {
        only: own_checks(),
        ..DiagnosticsConfig::default()
    };
    let text = fixture.vfs.contents(file).unwrap().clone();
    let mut found: Vec<(usize, String)> = diagnostics(&fixture.database, file, &config)
        .iter()
        .map(|one| {
            let line = text[..one.range.start as usize].matches('\n').count();
            (line, one.check.name().to_owned())
        })
        .collect();
    found.sort();
    let mut wanted = Vec::new();
    for (line, code) in text.lines().enumerate() {
        let marks = code.split_once("//~").map_or("", |(_, marks)| marks);
        wanted.extend(marks.split_whitespace().map(|one| (line, one.to_owned())));
    }
    wanted.sort();
    let shown = |all: &[(usize, String)]| -> Vec<String> {
        let lines: Vec<&str> = text.lines().collect();
        all.iter()
            .map(|(line, name)| format!("{name}: {}", lines[*line].trim()))
            .collect()
    };
    assert_eq!(shown(&found), shown(&wanted));
}

#[test]
fn values_that_go_nowhere() {
    check(
        r#"
data class Name(val first: String, val last: String)
fun close() = { println("closed") }
fun open() { println("open") }
fun values(i: Int, text: String, names: List<Int>, name: Name): Int {
    i == 3 //~ unused-expression
    i //~ unused-expression
    "text" //~ unused-expression
    val sum = i
        + 3 //~ unused-expression
    close() //~ unused-expression
    close()()
    open()
    names.sorted() //~ ignored-result
    text.trim() //~ ignored-result
    name.copy(first = "a") //~ ignored-result
    IllegalStateException("x") //~ throwable-not-thrown
    when (i) {
        1 -> i //~ unused-expression
        else -> open()
    }
    if (i == 1) i else { sum } //~ unused-expression unused-expression
    val used = when (i) {
        1 -> i
        else -> { open(); sum }
    }
    names.map { it }
    val sorted = names.map { it; it } //~ unused-expression
    if (i == 2) throw IllegalStateException("x")
    return if (i == 1) used else sorted.size
}
"#,
    );
}

#[test]
fn loops_that_change_what_they_go_through() {
    check(
        r#"
fun loops(xs: MutableList<Int>, i: Int) {
    for (x in xs) { xs.remove(x) } //~ modified-while-iterated
    for (x in xs) { if (x == 1) { xs.remove(x); break } }
    for (x in xs) { if (x == 1) { xs.add(x) } } //~ modified-while-iterated
    for (x in xs) { run { xs.add(x) } }
    for (j in 10..0 step 2) println(j) //~ empty-range
    for (j in 0..10) println(j)
    for (j in xs.size - 1..0) println(j) //~ empty-range
    for (j in xs.indices) { if (xs[j] == 1) xs.removeAt(j) } //~ remove-in-loop
    for (j in xs.indices) { if (xs[j] == 1) { xs.removeAt(j); return } }
    for (j in 0..xs.size) println(xs[j]) //~ index-out-of-bounds
    for (j in 0..xs.size) { if (j < xs.size) println(xs[j]) }
    for (j in 0 until xs.size) println(xs[j])
    if (i == 1) println(1) else if (i == 2) println(2) else if (i == 1) println(3) //~ duplicate-condition
}
"#,
    );
}

#[test]
fn numbers_texts_and_arrays() {
    check(
        r#"
fun values(i: Int, text: String, ints: IntArray, others: IntArray, long: Long, d: Double) {
    println(i / 0) //~ division-by-zero
    println(i % 1)
    println(d / 0)
    println(i shl 33) //~ shift-out-of-range
    println(long shl 33)
    if (ints == others) println("$ints") //~ array-equals array-to-string
    if (ints === others) println("${ints.size}")
    print(ints) //~ array-to-string
    if (text.uppercase() == "abc") println(1) //~ mismatched-case
    if (text.uppercase() == "ABC") println(1)
    if (i == i) println(1) //~ self-comparison
    if (d != d) println(1)
    println(java.math.BigDecimal(0.1)) //~ inexact-decimal
    println(java.math.BigDecimal(0.5))
    println(java.text.SimpleDateFormat("YYYY-MM-dd")) //~ suspicious-date-format
    println(java.text.SimpleDateFormat("yyyy-MM-dd HH:mm"))
    println(Regex("(a")) //~ invalid-regex
    println("[".toRegex()) //~ invalid-regex
    println(Regex("""\d+(a|b)"""))
    println("%d %s".format(1)) //~ malformed-format-string
    println("%d".format("a")) //~ malformed-format-string
    println("%s".format(1, 2)) //~ malformed-format-string
    println("%d %s%%".format(1, 2))
    println(mapOf("a" to 1, "b" to 2, "a" to 3)) //~ overwritten-key
    println(setOf(1, 2, 1)) //~ duplicate-element
    synchronized(text) { println(1) } //~ sync-on-shared-value
}
"#,
    );
}

#[test]
fn classes_and_their_members() {
    check(
        r#"
data class Page(val bytes: IntArray, val size: Int) //~ array-in-data-class
data class Name(val first: String, val last: String)
class Good(private val id: Int) {
    override fun equals(other: Any?) = other is Good && other.id == id
    override fun hashCode() = id
}
class Half(val id: Int) {
    override fun equals(other: Any?) = other is Half && other.id == id //~ equals-hash-code
}
open class Base { override fun equals(other: Any?) = other is Base }  //~ equals-hash-code
class Cached : Base() { override fun hashCode() = 1 }
class Wrong(val id: Int) {
    fun equals(other: Wrong) = other.id == id //~ covariant-equals
    val self: Int get() = self //~ infinite-recursion
    val size: Int get() = id
    var level: Int = 1
        set(value) { level = value } //~ infinite-recursion
    var stored: Int = 1
        set(value) { field = value }
    private var count = 1
    fun set(count: Int) { this.count = count }
    fun keep(level: Int) { count = count } //~ self-assignment unused-parameter
    fun loop(): Int = loop() //~ infinite-recursion
    fun ends(n: Int): Int = if (n == 0) 0 else ends(n)
    fun of(all: List<Int>): Int = of(*all.toArray())
    fun of(vararg all: Int): Int = all.size
    fun List<Int>.toArray(): IntArray = TODO()
    private fun gone() = 1 //~ unused-private-member
    private val hidden = 1 //~ unused-private-member
    @Suppress("unused") private val meant = 1
    fun later(what: Int): Int = TODO()
    open fun hook(what: Int) = 1
}
fun parts(name: Name) {
    val (last, first) = name //~ destructuring-wrong-name destructuring-wrong-name
    val (one, two) = name
    println(first.plus(last).plus(one).plus(two))
}
"#,
    );
}

#[test]
fn exceptions_files_and_coroutines() {
    check(
        r#"
import kotlinx.coroutines.*
import java.io.*
fun tries(): Int {
    try { println(1) } catch (e: IllegalStateException) { throw e } //~ catch-rethrows
    try { println(1) } catch (e: IllegalStateException) { throw e } catch (e: Throwable) { println(2) }
    try { println(1) } finally { return 1 } //~ abrupt-finally
}
fun files() {
    println(File("a").inputStream().readBytes()) //~ resource-not-closed
    File("a").inputStream().use { println(it.readBytes()) }
    val open = FileInputStream("a") //~ resource-not-closed
    println(open.read())
    val closed = FileInputStream("a")
    closed.close()
    val given = FileInputStream("a")
    println(given)
}
suspend fun waits() {
    Thread.sleep(10) //~ blocking-in-suspend
    runBlocking { println(1) } //~ blocking-in-suspend
    withContext { Thread.sleep(10) }
    async { 1 } //~ deferred-result-unused
    println(async { 1 }.await()) //~ redundant-async
    val later = async { 1 }
    println(later.await())
}
"#,
    );
}

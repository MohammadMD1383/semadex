use test_fixture::fixture;

fn converted(text: &str) -> Result<String, String> {
    let fx = fixture(text);
    super::convert(&fx.db, fx.files[0].source)
}

#[track_caller]
fn check(java: &str, kotlin: &str) {
    let actual = converted(java).unwrap_or_else(|it| format!("refused: {it}"));
    assert_eq!(actual.trim(), kotlin.trim(), "\n{actual}");
}

#[test]
fn fields_become_properties_and_getters_go() {
    check(
        r##"package a;

import java.util.ArrayList;
import java.util.List;

/**
 * A person with a {@link String} name.
 *
 * @param <T> what it holds
 */
public class Person<T> {
    private final String name;
    private int age;
    private final List<T> things = new ArrayList<>();

    public Person(String name, int age) {
        this.name = name;
        this.age = age;
    }

    public String getName() {
        return name;
    }

    public int getAge() {
        return age;
    }

    public void setAge(int age) {
        this.age = age;
    }

    public List<T> getThings() {
        return things;
    }

    @Override
    public String toString() {
        return name + " (" + age + ")";
    }
}"##,
        r##"package a

import java.util.ArrayList

/**
 * A person with a [String] name.
 *
 * @param T what it holds
 */
class Person<T>(val name: String, var age: Int) {
    val things: MutableList<T> = ArrayList()

    override fun toString(): String {
        return name + " (" + age + ")"
    }
}
"##,
    );
}

#[test]
fn static_members_go_to_the_companion() {
    check(
        r##"package a;

public class Limits {
    public static final int MAX = 10;
    private static int used = 0;

    public static boolean use(int count) {
        if (used + count > MAX) {
            return false;
        }
        used += count;
        return true;
    }

    int left() {
        return MAX - used;
    }
}"##,
        r##"package a

class Limits {
    internal fun left(): Int {
        return MAX - used
    }

    companion object {
        const val MAX = 10
        private var used = 0

        @JvmStatic
        fun use(count: Int): Boolean {
            if (used + count > MAX) {
                return false
            }
            used += count
            return true
        }
    }
}
"##,
    );
}

#[test]
fn loops_and_jumps() {
    check(
        r##"package a;

public class Loops {
    public int count(int[] all, String text) {
        int found = 0;
        for (int i = 0; i < all.length; i++) {
            if (all[i] == 0) continue;
            found++;
        }
        for (int i = 10; i > 0; i -= 3) {
            if (i == found) break;
        }
        outer:
        for (String part : text.split(",")) {
            do {
                if (part.isEmpty()) continue outer;
                part = part.substring(1);
            } while (part.length() > 2);
        }
        return found;
    }
}"##,
        r##"package a

class Loops {
    fun count(all: IntArray, text: String): Int {
        var found = 0
        for (i in 0 until all.size) {
            if (all[i] == 0) continue
            found++
        }
        for (i in 10 downTo 0 + 1 step 3) {
            if (i == found) break
        }
        outer@ for (part in text.split(",".toRegex()).dropLastWhile { it.isEmpty() }.toTypedArray()) {
            var part = part
            do {
                if (part.isEmpty()) continue@outer
                part = part.substring(1)
            } while (part.length > 2)
        }
        return found
    }
}
"##,
    );
}

#[test]
fn switches_become_when() {
    check(
        r##"package a;

public class Switches {
    enum Color { RED, GREEN, BLUE }

    public int old(Color color) {
        int result = 0;
        switch (color) {
            case RED:
            case GREEN:
                result = 1;
                break;
            default:
                result = 2;
        }
        return result;
    }

    public String modern(Color color) {
        return switch (color) {
            case RED -> "r";
            case GREEN -> "g";
            case BLUE -> {
                String b = "b";
                yield b + b;
            }
        };
    }
}"##,
        r##"package a

class Switches {
    enum class Color {
        RED,
        GREEN,
        BLUE
    }

    fun old(color: Color): Int {
        var result = 0
        when (color) {
            Color.RED, Color.GREEN -> {
                result = 1
            }
            else -> {
                result = 2
            }
        }
        return result
    }

    fun modern(color: Color): String {
        return when (color) {
            Color.RED -> "r"
            Color.GREEN -> "g"
            Color.BLUE -> {
                val b = "b"
                b + b
            }
        }
    }
}
"##,
    );
}

#[test]
fn what_can_be_null_is_nullable() {
    check(
        r##"package a;

public class Nulls {
    private String name;

    public void setName(String name) {
        this.name = name;
    }

    public int length(String other) {
        if (name == null) {
            return other == null ? 0 : other.length();
        }
        return name.length();
    }

    public void forget() {
        name = null;
    }
}"##,
        r##"package a

class Nulls {
    private var name: String? = null

    fun setName(name: String) {
        this.name = name
    }

    fun length(other: String?): Int {
        if (name == null) {
            return if (other == null) 0 else other.length
        }
        return name!!.length
    }

    fun forget() {
        name = null
    }
}
"##,
    );
}

#[test]
fn records_and_patterns() {
    check(
        r##"package a;

public sealed interface Shape permits Circle, Square {}

record Circle(double radius) implements Shape {}

record Square(double side) implements Shape {
    Square {
        if (side < 0) throw new IllegalArgumentException("side");
    }

    static double area(Shape shape) {
        return switch (shape) {
            case Circle c -> Math.PI * c.radius() * c.radius();
            case Square s -> s.side() * s.side();
        };
    }

    static boolean isBig(Object it) {
        return it instanceof Square s && s.side() > 10;
    }
}"##,
        r##"package a

sealed interface Shape

@JvmRecord
internal data class Circle(val radius: Double) : Shape

@JvmRecord
internal data class Square(val side: Double) : Shape {
    init {
        if (side < 0) throw IllegalArgumentException("side")
    }

    companion object {
        @JvmStatic
        fun area(shape: Shape): Double {
            return when (shape) {
                is Circle -> Math.PI * shape.radius * shape.radius
                is Square -> shape.side * shape.side
            }
        }

        @JvmStatic
        fun isBig(it: Any?): Boolean {
            return it is Square && it.side > 10
        }
    }
}
"##,
    );
}

#[test]
fn resources_locks_and_exceptions() {
    check(
        r##"package a;

import java.io.BufferedReader;
import java.io.FileReader;
import java.io.IOException;

public class Files {
    private final Object lock = new Object();

    public String first(String path) throws IOException {
        try (BufferedReader reader = new BufferedReader(new FileReader(path))) {
            return reader.readLine();
        } catch (IllegalStateException | IllegalArgumentException e) {
            throw new IOException(e);
        } finally {
            synchronized (lock) {
                System.out.println("done");
            }
        }
    }
}"##,
        r##"package a

import java.io.BufferedReader
import java.io.FileReader
import java.io.IOException

class Files {
    private val lock = Any()

    @Throws(IOException::class)
    fun first(path: String): String {
        try {
            BufferedReader(FileReader(path)).use { reader ->
                return reader.readLine()
            }
        } catch (e: IllegalStateException) {
            throw IOException(e)
        } catch (e: IllegalArgumentException) {
            throw IOException(e)
        } finally {
            synchronized(lock) {
                println("done")
            }
        }
    }
}
"##,
    );
}

#[test]
fn lambdas_and_anonymous_classes() {
    check(
        r##"package a;

public class Lambdas {
    public interface Order<T> {
        int compare(T a, T b);
    }

    public Runnable run(Runnable before) {
        return () -> {
            before.run();
            System.out.println("after");
        };
    }

    public Order<String> byLength() {
        return new Order<String>() {
            @Override
            public int compare(String a, String b) {
                return a.length() - b.length();
            }
        };
    }

    public Order<String> byText() {
        return String::compareTo;
    }

    public int use(Order<String> by) {
        return by.compare("a", "b") + use((a, b) -> b.length() - a.length());
    }
}"##,
        r##"package a

class Lambdas {
    fun interface Order<T> {
        fun compare(a: T, b: T): Int
    }

    fun run(before: Runnable): Runnable {
        return Runnable {
            before.run()
            println("after")
        }
    }

    fun byLength(): Order<String> {
        return object : Order<String> {
            override fun compare(a: String, b: String): Int {
                return a.length - b.length
            }
        }
    }

    fun byText(): Order<String> {
        return Order<String> { a, b -> a.compareTo(b) }
    }

    fun use(by: Order<String>): Int {
        return by.compare("a", "b") + use { a, b -> b.length - a.length }
    }
}
"##,
    );
}

#[test]
fn numbers_keep_their_meaning() {
    check(
        r##"package a;

public class Numbers {
    public long mix(int a, long b, char c, byte d) {
        long sum = a + b;
        sum += c;
        int bits = (a & 0xFF) << 2 | d >>> 1;
        double half = a / 2.0;
        a++;
        return sum + bits + (int) half + (c - '0') + a;
    }

    public boolean same(String x, String y) {
        return x == y || x.equals(y);
    }
}"##,
        r##"package a

class Numbers {
    fun mix(a: Int, b: Long, c: Char, d: Byte): Long {
        var a = a
        var sum = a + b
        sum += c.code
        val bits = (a and 0xFF) shl 2 or (d.toInt() ushr 1)
        val half = a / 2.0
        a++
        return sum + bits + half.toInt() + (c - '0') + a
    }

    fun same(x: String, y: String): Boolean {
        return x === y || x == y
    }
}
"##,
    );
}

#[test]
fn assignments_used_as_values() {
    check(
        r##"package a;

public class Values {
    private int next;

    public int take(java.util.Iterator<Integer> it) {
        int value, sum = 0;
        while ((value = next(it)) > 0) {
            sum += value;
        }
        int a, b;
        a = b = sum;
        return a + b + next++;
    }

    private int next(java.util.Iterator<Integer> it) {
        return it.hasNext() ? it.next() : 0;
    }
}"##,
        r##"package a

class Values {
    private var next: Int = 0

    fun take(it: MutableIterator<Int>): Int {
        var value: Int = 0
        var sum = 0
        while (next(it).also { value = it } > 0) {
            sum += value
        }
        val a: Int
        var b: Int = 0
        b = sum
        a = b
        return a + b + next++
    }

    private fun next(it: MutableIterator<Int>): Int {
        return if (it.hasNext()) it.next() else 0
    }
}
"##,
    );
}

#[test]
fn inner_nested_and_enum_classes() {
    check(
        r##"package a;

public class Outer {
    private int count;

    class Inner {
        int count() { return count; }
    }

    static abstract class Nested {
        protected abstract int size();
    }

    enum Op {
        ADD("+") {
            @Override int apply(int a, int b) { return a + b; }
        },
        SUB("-") {
            @Override int apply(int a, int b) { return a - b; }
        };

        final String sign;

        Op(String sign) { this.sign = sign; }

        abstract int apply(int a, int b);
    }

    Inner inner() { return new Inner(); }
}"##,
        r##"package a

class Outer {
    private var count: Int = 0

    inner class Inner {
        internal fun count(): Int {
            return count
        }
    }

    abstract class Nested {
        protected abstract fun size(): Int
    }

    enum class Op(@JvmField internal val sign: String) {
        ADD("+") {
            override fun apply(a: Int, b: Int): Int {
                return a + b
            }
        },
        SUB("-") {
            override fun apply(a: Int, b: Int): Int {
                return a - b
            }
        };

        abstract fun apply(a: Int, b: Int): Int
    }

    internal fun inner(): Inner {
        return Inner()
    }
}
"##,
    );
}

#[test]
fn comments_stay() {
    check(
        r##"package a;

// About the class.
public class Comments {
    // Before the field.
    private int a = 1; // after it

    /* Before the method. */
    public int a() {
        // First.
        int b = a; // second

        // On its own.

        return b;
        // Last.
    }
}"##,
        r##"package a

// About the class.
class Comments {
    // Before the field.
    private val a = 1 // after it

    /* Before the method. */
    fun a(): Int {
        // First.
        val b = a // second

        // On its own.

        return b
        // Last.
    }
}
"##,
    );
}

#[test]
fn names_that_kotlin_keeps_for_itself() {
    check(
        r##"package a;

public class Words {
    private String object = "";

    public String fun(String val, int in) {
        String when = val + in;
        return object + when + "$" + "a$b";
    }
}"##,
        r##"package a

class Words {
    private val `object` = ""

    fun `fun`(`val`: String, `in`: Int): String {
        val `when` = `val` + `in`
        return `object` + `when` + "\$" + "a\$b"
    }
}
"##,
    );
}

#[test]
fn annotations() {
    check(
        r##"package a;

import java.lang.annotation.ElementType;
import java.lang.annotation.Retention;
import java.lang.annotation.RetentionPolicy;
import java.lang.annotation.Target;

@Retention(RetentionPolicy.RUNTIME)
@Target({ElementType.METHOD, ElementType.TYPE})
public @interface Mark {
    String value() default "";

    Class<?>[] types() default {};

    int level();
}"##,
        r##"package a

import java.lang.annotation.Retention
import java.lang.annotation.RetentionPolicy

@Retention(RetentionPolicy.RUNTIME)
@Target(AnnotationTarget.FUNCTION, AnnotationTarget.PROPERTY_GETTER, AnnotationTarget.PROPERTY_SETTER, AnnotationTarget.CLASS)
annotation class Mark(
    val value: String = "",
    val types: Array<kotlin.reflect.KClass<*>> = [],
    val level: Int
)
"##,
    );
}

#[test]
fn a_raw_super_class_with_a_bound_of_itself_is_refused() {
    check(
        r##"package a;

class Base<S extends Base<S>> {}

class Below extends Base {}"##,
        r##"refused: line 5: a raw type is extended whose type arguments can't be written; name them first
"##,
    );
}

#[test]
fn type_patterns_with_a_guard() {
    check(
        r##"package a;

public class Guards {
    public String text(Object it) {
        return switch (it) {
            case null -> "null";
            case String s when s.length() > 3 -> s;
            case Integer i -> "int " + i;
            default -> "other";
        };
    }
}"##,
        r##"package a

class Guards {
    fun text(it: Any?): String {
        return when {
            it == null -> "null"
            it is String && it.length > 3 -> it
            it is Int -> "int " + it
            else -> "other"
        }
    }
}
"##,
    );
}

#[test]
fn what_only_the_package_sees_is_internal() {
    check(
        r##"package a;

class Hidden {
    int size;

    static void help() {}
}

public class Shown {
    Hidden hidden = new Hidden();

    void call() {
        Hidden.help();
        hidden.size++;
    }

    protected Hidden give() {
        return hidden;
    }
}"##,
        r##"package a

internal class Hidden {
    @JvmField var size: Int = 0

    companion object {
        @JvmStatic
        fun help() {}
    }
}

class Shown {
    @JvmField internal var hidden: Hidden = Hidden()

    internal fun call() {
        Hidden.help()
        hidden.size++
    }

    @Suppress("EXPOSED_FUNCTION_RETURN_TYPE")
    protected fun give(): Hidden {
        return hidden
    }
}
"##,
    );
}

#[test]
fn an_empty_class() {
    check("package a;\n\nclass A {}", "package a\n\ninternal class A");
}

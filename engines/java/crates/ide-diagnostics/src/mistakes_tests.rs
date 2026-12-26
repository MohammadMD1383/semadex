//! semadex: tests of [`mistakes`](crate::mistakes), [`control`](crate::control),
//! [`leaks`](crate::leaks) and what they share with older checks.
//!
//! A line that ends with `//~ code` must have just that report; every other
//! line must have none of the codes that are used anywhere in the tests.

use test_fixture::fixture;

use crate::{diagnostics, DiagnosticsConfig};

/// The parts of the library that the small one of the fixtures lacks.
const LIBRARY: &str = r#"
//- /java/math/BigDecimal.java
package java.math;
public class BigDecimal extends Number {
    public static final BigDecimal TEN = null;
    public BigDecimal(double value) {}
    public BigDecimal(int value) {}
    public BigDecimal(String value) {}
    public BigDecimal divide(BigDecimal by) { return null; }
    public BigDecimal divide(BigDecimal by, int rounding) { return null; }
    public int intValue() { return 0; }
    public long longValue() { return 0; }
    public double doubleValue() { return 0; }
}
//- /java/util/regex/Pattern.java
package java.util.regex;
public final class Pattern {
    public static final int LITERAL = 16;
    public static Pattern compile(String regex) { return null; }
    public static Pattern compile(String regex, int flags) { return null; }
}
//- /java/text/SimpleDateFormat.java
package java.text;
public class SimpleDateFormat {
    public SimpleDateFormat(String pattern) {}
}
//- /java/util/Comparator.java
package java.util;
@FunctionalInterface
public interface Comparator<T> {
    int compare(T a, T b);
}
//- /java/util/Arrays.java
package java.util;
public class Arrays {
    public static <T> List<T> asList(T... a) { return null; }
    public static int hashCode(int[] a) { return 0; }
}
//- /java/util/concurrent/CopyOnWriteArrayList.java
package java.util.concurrent;
public class CopyOnWriteArrayList<E> extends java.util.ArrayList<E> {}
//- /java/util/concurrent/locks/Lock.java
package java.util.concurrent.locks;
public interface Lock {
    void lock();
    void unlock();
    boolean tryLock();
}
//- /java/util/concurrent/locks/Condition.java
package java.util.concurrent.locks;
public interface Condition {
    void await();
}
//- /java/io/InputStream.java
package java.io;
public abstract class InputStream implements AutoCloseable {
    public int read() throws IOException { return 0; }
    public void close() throws IOException {}
}
//- /java/io/FileInputStream.java
package java.io;
public class FileInputStream extends InputStream {
    public FileInputStream(String name) {}
}
//- /java/io/BufferedInputStream.java
package java.io;
public class BufferedInputStream extends InputStream {
    public BufferedInputStream(InputStream in) {}
}
//- /java/io/File.java
package java.io;
public class File {
    public File(String name) {}
    public boolean delete() { return false; }
}
//- /java/util/stream/BaseStream.java
package java.util.stream;
public interface BaseStream<T, S extends BaseStream<T, S>> extends AutoCloseable {
    void close();
}
//- /java/nio/file/Path.java
package java.nio.file;
public interface Path {}
//- /java/nio/file/Files.java
package java.nio.file;
public class Files {
    public static java.util.stream.Stream<String> lines(Path path) { return null; }
}
//- /org/slf4j/Logger.java
package org.slf4j;
public interface Logger {
    void info(String message, Object... values);
}
"#;

/// Checks the class `p.Main` with these members against its `//~` marks.
fn check(members: &str) {
    let source = format!(
        "//- /p/Main.java\npackage p;\nimport java.io.*;\nimport java.math.*;\nimport java.nio.file.*;\nimport java.text.*;\nimport java.util.*;\nimport java.util.concurrent.*;\nimport java.util.concurrent.locks.*;\nimport java.util.regex.*;\npublic class Main {{\n{members}\n}}\n{LIBRARY}"
    );
    let fx = fixture(&source);
    let file = fx.file().source;
    let text: &str = file.text(&fx.db);
    assert!(text.contains("class Main"));
    let line_of = |offset: usize| text[..offset].matches('\n').count();
    let expected: Vec<(usize, String)> = text
        .lines()
        .enumerate()
        .filter_map(|(line, it)| Some((line, it.split_once("//~ ")?.1)))
        .flat_map(|(line, codes)| codes.split(' ').map(move |it| (line, it.to_owned())))
        .collect();
    let mut found: Vec<(usize, String)> = diagnostics(&fx.db, file, &DiagnosticsConfig::default())
        .iter()
        .filter(|it| !IGNORED.contains(&it.code.as_str()))
        .map(|it| {
            (
                line_of(it.range.start().into()),
                it.code.as_str().to_owned(),
            )
        })
        .collect();
    found.sort();
    let show = |list: &[(usize, String)]| -> Vec<String> {
        list.iter()
            .map(|(line, code)| {
                format!(
                    "{code}: {}",
                    text.lines().nth(*line).unwrap_or_default().trim()
                )
            })
            .collect()
    };
    assert_eq!(show(&found), show(&expected));
}

/// Codes that say nothing about what is tested here.
const IGNORED: &[&str] = &[
    "unused-local",
    "unused-parameter",
    "unused-private-member",
    "unused-import",
    "unresolved-import",
    "unresolved-type",
    "method-may-be-static",
    "unused-assignment",
    "field-may-be-final",
    "constant-condition",
    "redundant-local",
    "raw-type",
    "self-assignment",
    "unhandled-exception",
    "lambda-to-method-ref",
    "try-with-resources",
];

#[test]
fn calls_that_never_do_what_they_say() {
    check(
        r#"
    static final String KEY = "k";
    void numbers(BigDecimal a, BigDecimal b) {
        new BigDecimal(0.1); //~ inexact-decimal
        new BigDecimal(0.5);
        new BigDecimal("0.1");
        BigDecimal c = a.divide(b); //~ division-without-rounding
        BigDecimal d = a.divide(b, 4);
        BigDecimal e = a.divide(BigDecimal.TEN);
        BigDecimal f = a.divide(new BigDecimal(8));
        int g = (int) Math.random(); //~ random-cast
        int h = (int) (Math.random() * 10);
    }
    void texts(String s, String t) {
        boolean a = s.toLowerCase().equals("Foo"); //~ mismatched-case
        boolean b = "foo".equals(s.toUpperCase()); //~ mismatched-case
        boolean c = s.toLowerCase().equals("foo 1");
        boolean d = s.toLowerCase().equals(t);
        String[] e = s.split("."); //~ suspicious-regex
        String[] f = s.split("\\.");
        String[] g = s.split(",");
        String h = s.replaceAll(".", ""); //~ suspicious-regex
        String i = s.replaceAll(".", "*");
        boolean j = s.matches("[a-z"); //~ invalid-regex
        Pattern k = Pattern.compile("(a|b"); //~ invalid-regex
        Pattern l = Pattern.compile("(a|b", Pattern.LITERAL);
        StringBuilder m = new StringBuilder('a'); //~ char-as-capacity
        StringBuilder n = new StringBuilder("a");
        char o = s.charAt(s.length()); //~ index-out-of-bounds
        char p = s.charAt(s.length() - 1);
        boolean q = s.equals(null); //~ equals-null
        System.out.println(n.append(m).append(o).append(p).append(k).append(l));
    }
    void dates() {
        SimpleDateFormat a = new SimpleDateFormat("YYYY-MM-dd"); //~ suspicious-date-format
        SimpleDateFormat b = new SimpleDateFormat("yyyy-mm-dd"); //~ suspicious-date-format
        SimpleDateFormat c = new SimpleDateFormat("yyyy-MM-DD"); //~ suspicious-date-format
        SimpleDateFormat d = new SimpleDateFormat("yyyy-MM-dd'T'HH:mm:ss");
        SimpleDateFormat e = new SimpleDateFormat("YYYY-'W'ww");
    }
    void log(org.slf4j.Logger log, Exception e, Object o, Object[] many) {
        log.info("a {} b {}", "x"); //~ logger-arguments
        log.info("a {}", "x");
        log.info("a", e);
        log.info("a {}", "x", e);
        log.info("a", "x"); //~ logger-arguments
        log.info("a {}", many);
        log.info("a", o);
    }
"#,
    );
}

#[test]
fn collections_used_wrongly() {
    check(
        r#"
    List<String> items = new ArrayList<>();
    static final String KEY = "k";
    void loops(List<String> list) {
        for (int i = 0; i < list.size(); i++) {
            if (list.get(i).isEmpty()) list.remove(i); //~ remove-in-loop
        }
        for (int i = 0; i < list.size(); i++) {
            if (list.get(i).isEmpty()) { list.remove(i); i--; }
        }
        for (int i = 0; i < list.size(); i++) {
            if (list.get(i).isEmpty()) { list.remove(i); break; }
        }
        for (int i = list.size() - 1; i >= 0; i--) list.remove(i);
        for (String s : items) {
            if (s.isEmpty()) items.remove(s); //~ modified-while-iterated
        }
        for (String s : items) {
            if (s.isEmpty()) { items.remove(s); return; }
        }
    }
    void indexed(List<String> wanted, Map<String, List<String>> all) {
        for (int i = 0; i < 3; i++) {
            List<String> values = new ArrayList<>(wanted);
            values.remove(i);
            System.out.println(values);
            all.get("a").remove(i);
        }
    }
    void shadowed(List<String> items) {
        for (String s : items) this.items.add(s);
        for (String s : this.items) this.items.add(s); //~ modified-while-iterated
    }
    void fixed() {
        List<String> a = List.of("a");
        a.add("b"); //~ unmodifiable-modified
        List<String> b = new ArrayList<>(List.of("a"));
        b.add("b");
        Arrays.asList("a").set(0, "b");
        Arrays.asList("a").add("b"); //~ unmodifiable-modified
        Set<String> c = Set.of("a", "b", "a"); //~ duplicate-element
        loops(b);
        System.out.println(c);
    }
    void puts(Map<String, String> map, int[] values, int i) {
        map.put("a", "1");
        map.put("b", "2");
        map.put("a", "3"); //~ overwritten-key
        map.put(KEY, "1");
        map.put(KEY, "1"); //~ overwritten-key
        map.put("b", map.get("b") + "c");
        values[0] = 1;
        values[0] = 2; //~ overwritten-key
        values[1] = values[0];
        values[0] = 3;
        values[i++] = 1;
        values[i++] = 2;
    }
    void arrays(int[] a, List<Integer> list) {
        int b = a.hashCode(); //~ array-hash-code
        int c = a[-1]; //~ index-out-of-bounds
        int d = a[a.length]; //~ index-out-of-bounds
        int[] e = new int[2];
        int f = e[2]; //~ index-out-of-bounds
        int g = e[1];
        List<int[]> h = Arrays.asList(a); //~ primitive-array-as-element
        String[] i = list.toArray(new String[0]); //~ suspicious-array-copy
        Integer[] j = list.toArray(new Integer[0]);
    }
    void unread() {
        StringBuilder a = new StringBuilder(); //~ mismatched-collection
        a.append("a").append("b");
        StringBuilder b = new StringBuilder();
        b.append("a");
        System.out.println(b);
        int[] c = new int[2]; //~ mismatched-collection
        c[0] = 1;
        int[] d = new int[2];
        d[0] = 1;
        d[1] = d[0];
    }
    void ignored(File file) {
        file.delete(); //~ ignored-result
        if (!file.delete()) return;
    }
"#,
    );
    // A list that may be changed by anyone at any time.
    check(
        r#"
    List<String> items = new CopyOnWriteArrayList<>();
    void loops() {
        for (String s : items) items.remove(s);
    }
"#,
    );
}

#[test]
fn operators_with_a_known_result() {
    check(
        r#"
    void numbers(int x, long y, byte b) {
        int a = x << 32; //~ shift-out-of-range
        long c = y << 32;
        int d = x << 31;
        int e = 1000 * 60 * 60 * 24 * 30; //~ numeric-overflow
        long f = 1000L * 60 * 60 * 24 * 30;
        int g = 0x7fffffff * 31;
        int h = x / 0; //~ division-by-zero
        double i = 1.0 / 0;
        int j = x * 1; //~ pointless-arithmetic
        int k = 0 + x; //~ pointless-arithmetic
        long l = x * 1L;
        String m = "" + 0;
        x =+ 1; //~ suspicious-assignment
        x = -1;
        x=-1;
    }
"#,
    );
}

#[test]
fn a_comparison_that_is_decided_by_the_type() {
    let codes = |condition: &str| {
        let fx = fixture(&format!(
            "class Main {{ boolean f(int x, byte b, char c, long y, String s, int[] a) {{ return {condition}; }} }}"
        ));
        let file = fx.file().source;
        diagnostics(&fx.db, file, &DiagnosticsConfig::default())
            .iter()
            .filter(|it| it.code.as_str() == "constant-condition")
            .map(|it| it.message.clone())
            .collect::<Vec<_>>()
    };
    for always in [
        "b == 200",
        "x > 2147483647",
        "s.length() < 0",
        "a.length == -1",
        "c < 0",
        "2147483648L < x",
    ] {
        assert!(
            codes(always).iter().all(|it| it.contains("false")) && !codes(always).is_empty(),
            "{always}"
        );
    }
    for always in [
        "b != 200",
        "s.length() >= 0",
        "0 <= a.length",
        "y <= 9223372036854775807L",
    ] {
        assert!(
            codes(always).iter().all(|it| it.contains("true")) && !codes(always).is_empty(),
            "{always}"
        );
    }
    for open in [
        "b == 127",
        "x == 2147483647",
        "s.length() == 0",
        "a.length > 0",
        "c == 65535",
        "x < 0",
        "y > 5",
    ] {
        assert_eq!(codes(open), Vec::<String>::new(), "{open}");
    }
}

#[test]
fn declarations_that_look_right() {
    check(
        r#"
    static int count;
    String name;
    String title;
    Optional<String> none() { return null; } //~ null-for-optional
    Optional<String> some() { return Optional.empty(); }
    String getName() { return title; } //~ suspicious-accessor
    void setTitle(String title) { this.name = title; } //~ suspicious-accessor
    String getTitle() { return title; }
    public boolean equals(Main other) { return other != null; } //~ covariant-equals
    int through(Main other) { return other.count + Main.count; } //~ static-through-instance
    Class<?> type() { return String.class.getClass(); } //~ class-of-class
    Comparator<String> a() { return (x, y) -> x.length() > 3 ? 1 : 0; } //~ suspicious-comparator
    Comparator<String> b() { return (x, y) -> x.length() > y.length() ? 1 : 0; } //~ suspicious-comparator
    Comparator<String> c() { return (x, y) -> x.length() - y.length(); }
    Comparator<String> d() { return (x, y) -> 0; }
    static class Both {
        public boolean equals(Both other) { return true; }
        public boolean equals(Object other) { return other instanceof Both; }
        public int hashCode() { return 1; }
    }
"#,
    );
}

#[test]
fn control_flow_that_loses_something() {
    check(
        r#"
    Object helper;
    volatile Object safe;
    int[] numbers;
    void work() throws IOException {}
    int inFinally() {
        try { work(); return 1; }
        catch (IOException e) { return 3; }
        finally {
            for (int i = 0; i < 3; i++) { if (i == 1) break; }
            return 2; //~ abrupt-finally
        }
    }
    void rethrown() throws IOException {
        try { work(); } catch (IOException e) { throw e; } //~ catch-rethrows
        try { work(); } catch (RuntimeException e) { throw e; } catch (Exception e) { work(); }
    }
    void loops(int n) {
        while (n > 0) { //~ loop-runs-once
            n--;
            break;
        }
        while (n > 0) {
            n--;
            if (n == 5) continue;
            break;
        }
        while (true) {
            if (n > 3) work2();
            break;
        }
        for (int i = 0; i < 10; i--) work2(); //~ wrong-loop-direction
        for (int i = 10; i > 0; i--) work2();
        for (int i = 0; 10 > i; i += 2) work2();
        assert n++ > 0; //~ assertion-side-effect
        boolean on = false;
        assert on = true;
    }
    void work2() {}
    void locks(Lock lock, Condition full, String text, Integer number) throws Exception {
        synchronized (text) { work2(); } //~ sync-on-shared-value
        synchronized (number) { work2(); } //~ sync-on-shared-value
        synchronized (this) { work2(); }
        if (helper == null) { //~ double-checked-locking
            synchronized (this) {
                if (helper == null) helper = new Object();
            }
        }
        if (safe == null) {
            synchronized (this) {
                if (safe == null) safe = new Object();
            }
        }
        full.await(); //~ wait-outside-loop
        while (helper == null) full.await();
        lock.lock(); //~ lock-not-released
        work2();
        lock.unlock();
        lock.lock();
        try { work2(); } finally { lock.unlock(); }
        lock.lock();
        int n = 1;
        lock.unlock();
    }
"#,
    );
}

#[test]
fn what_is_opened_and_never_closed() {
    check(
        r#"
    InputStream kept;
    int unclosed() throws IOException {
        InputStream in = new FileInputStream("a"); //~ resource-not-closed
        return in.read();
    }
    int wrapped() throws IOException {
        InputStream in = new BufferedInputStream(new FileInputStream("a")); //~ resource-not-closed
        return in.read();
    }
    int at_once() throws IOException {
        return new FileInputStream("a").read(); //~ resource-not-closed
    }
    long lines(Path path) {
        return Files.lines(path).filter(it -> it.isEmpty()).count(); //~ resource-not-closed
    }
    InputStream given() throws IOException {
        InputStream in = new FileInputStream("a");
        in.read();
        return in;
    }
    void closed() throws IOException {
        InputStream in = new FileInputStream("a");
        try { in.read(); } finally { in.close(); }
        try (InputStream other = new FileInputStream("b")) { other.read(); }
    }
    void kept() throws IOException {
        InputStream in = new FileInputStream("a");
        kept = in;
        kept = new FileInputStream("b");
        use(new FileInputStream("c"));
    }
    void use(InputStream in) {}
"#,
    );
}

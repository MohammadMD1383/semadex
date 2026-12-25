// 和 enum_record_rules.java 对应的合法写法：一条错误诊断都不该有。
enum Color {
    RED, GREEN;
    private Color() { }
    @Override public String toString() { return name(); }
    int readConstant() { return MAX; }
    static final int MAX = 10;
    static class Nested { int z = MAX; }
}

enum More {
    A;
    private More(int x) { }
    More() { this(0); }
}

record Point(int x, String y) {
    static final int ORIGIN = 0;
    Point { if (x < 0) { x = -x; } }
    public int x() { return x; }
    public String y() { return y; }
    int sum() { return x + y.length() + ORIGIN; }
}

record Box<T extends Comparable<T>>(T value) {
    @Override public T value() { return value; }
}

record Names(String... values) {
    @Override public String[] values() { return values; }
}

record Equals(int equals) { }

interface HasName { CharSequence name(); }

record Person(String name) implements HasName {
    @Override public String name() { return name; }
}

@interface Anno {
    int value() default 0;
    public String text();
    abstract Class<?> type() default Object.class;
}

//? diag none

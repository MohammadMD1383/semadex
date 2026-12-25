// 合法的记录：紧凑构造器、额外的 static 字段、显式访问器（返回类型和组件一致）、
// 泛型记录，以及协变覆写接口方法的访问器。
record Point(int x, int y) {
    static final int ORIGIN = 0;
    static int count;

    Point {
        if (x < 0 || y < 0) throw new IllegalArgumentException();
        count++;
    }

    @Override public int x() { return x; }

    int sum() { return x + y; }
}

record Box<T extends Comparable<T>>(T value) {
    static final Box<String> EMPTY = new Box<>("");

    @Override public T value() { return value; }
}

record Pair<A, B>(A first, B second) {
    static int created;

    Pair {
        created++;
    }

    public A first() { return first; }
    public B second() { return second; }
}

interface HasName {
    CharSequence name();
}

record Person(String name) implements HasName {
    @Override public String name() { return name; }
}

record Holder<T>(java.util.List<T> items) {
    @Override public java.util.List<T> items() { return items; }
}

record Names(String... values) {
    @Override public String[] values() { return values; }
}

//? diag none

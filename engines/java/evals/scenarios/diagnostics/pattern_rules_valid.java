import java.util.AbstractMap;
import java.util.Collection;
import java.util.List;
import java.util.Map;
import java.util.function.Supplier;

class Main {
    record Point(int x, int y) {}

    record Line(Point from, Point to) {}

    record Box<T>(T value) {}

    record Empty() {}

    record Counter(int count) {
        static int created;
    }

    boolean records(Object o) {
        return o instanceof Point(var x, var y)
                || o instanceof Line(Point(int x1, int y1), var to)
                || o instanceof Box(var value)
                || o instanceof Box<?>(String s)
                || o instanceof Empty()
                || o instanceof Counter(int count)
                || o instanceof Line(_, Point(_, var y2));
    }

    void separateConditions(Object a, Object b) {
        if (a instanceof String k) {
            System.out.println(k);
        }
        if (b instanceof Integer k) {
            System.out.println(k);
        }
        if (!(a instanceof String s)) {
            return;
        }
        System.out.println(s);
        if (a instanceof String _ && b instanceof Integer _) {}
        boolean x = (a instanceof String m) == (b instanceof Integer m);
        boolean y = a instanceof String n & b instanceof Integer n;
        Supplier<Boolean> later = () -> b instanceof Integer k && k > 0;
        if (a instanceof CharSequence k && later.get()) {}
    }

    void ownScopes(Object a, Object b) {
        if (a instanceof String k || b instanceof Integer j) {}
        if (!(a instanceof String k) && b instanceof Integer k) {
            System.out.println(k);
        }
        boolean z = a instanceof String k ? k.isEmpty() : b instanceof Integer i && i > 0;
    }

    void switchGuards(Object o, Object other) {
        switch (o) {
            case Point(var x, var y) when x > y -> {}
            case Box(var value) when other instanceof String s && s.equals(value) -> {}
            case String s when !s.isEmpty() -> {}
            default -> {}
        }
    }

    static <T extends List<String>> T strings() {
        return null;
    }

    record Bounded<T extends Number>(T value) {}

    boolean safeGenerics(Object o) {
        return o instanceof List<? extends Object> list
                || o instanceof Bounded<? extends Number>(var value)
                || strings() instanceof List<String> names;
    }

    void localRecordLater(Object o) {
        {
            class Point {}
        }
        if (o instanceof Point(var x, var y)) {}
    }

    <T> boolean generics(Object o, Collection<String> names, T value) {
        return o instanceof List<?> list
                || o instanceof Map<?, ?> map
                || o instanceof Map.Entry<?, ?> entry
                || o instanceof AbstractMap.SimpleEntry<?, ?> simple
                || names instanceof List<String> strings
                || value instanceof CharSequence chars;
    }
}
//? diag none

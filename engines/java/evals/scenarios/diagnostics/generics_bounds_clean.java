import java.util.ArrayList;
import java.util.List;

class Legal {
    static <T> T self(T x) { return x; }
    static <T extends Number> T num() { return null; }
    static <T extends Number> List<T> nums() { return null; }

    List<String> diamond = new ArrayList<>(List.of("a"));
    List<Number> widened = new ArrayList<>(List.of(1));
    List<Object> upcast = new ArrayList<>(List.of("a"));
    Number n = num();
    Integer i = num();
    int x = num();
    CharSequence cs = num();
    Comparable<Integer> c = num();
    List<Integer> xs = nums();
    Object explicit = Legal.<String>self("x");

    static class Base { void f(List<String> l) { } }
    static class Sub extends Base { @Override void f(List<String> l) { } }
}

@FunctionalInterface interface One { void a(); }

interface WithDefault { void a(); default void b() {} }

@FunctionalInterface interface Defaults extends WithDefault { void a(); }
//? diag none

import java.util.Arrays;
import java.util.Collection;
import java.util.List;
import java.util.Map;

class Main {
    interface Proc {}
    static class A implements Proc {}
    static class B implements Proc {}
    static final A PA = new A();
    static final B PB = new B();

    static <T> T choose(T a, T b) { return a; }
    static String pick(A a) { return ""; }
    static int pick(Proc p) { return 0; }

    Main(String... names) {}
    Main(Collection<Proc> procs, int n) {}

    void lub() {
        var /*@list*/xs = Arrays.asList(PA, PB);
        xs.set(0, PB);
        int /*@chosen*/chosen = pick(choose(PA, PB));
        new /*@ctor*/Main(Arrays.asList(PA, PB), 2);
        List<Proc> /*@lp*/lp = Arrays.asList(PA, PB);
    }

    static <K, V> V get(K key, Map<K, V> map) { return map.get(key); }

    // 第一个实参给出 K = String，第二个实参的 Map<Object, String> 把它放宽成 Object
    void reverse(Map<Object, String> map) {
        String /*@reverse*/s = get("key", map);
    }

    static <T> String f(T a) { return ""; }
    static <E> Integer f(Iterable<? extends E> a) { return 1; }
    static <T extends Throwable> Long f(T a) { return 1L; }

    static <X> void bounded(Iterable<X> v, Iterable<? extends X> it) {
        var /*@r2*/r2 = f(v);
        var /*@r3*/r3 = f(it);
        r2.intValue();
    }

    interface F2 { default boolean m(Integer i) { return true; } boolean m(String s); }
    interface F3 { boolean m(String s); default boolean m(Integer i) { return true; } }
    interface FA { boolean m(String s); }
    interface FB extends FA { default boolean m(Integer i) { return true; } }

    void lambdas() {
        F2 f2 = /*@p2*/p2 -> p2.isEmpty();
        F3 f3 = /*@p3*/p3 -> p3.isEmpty();
        FB fb = /*@p*/p -> p.isEmpty();
    }
}
//? hover list ~ "List<Main.Proc> xs"
//? hover chosen ~ "int chosen"
//? hover ctor ~ "Main(Collection<Main.Proc> procs, int n)"
//? hover lp ~ "List<Main.Proc> lp"
//? hover reverse ~ "String s"
//? hover r2 ~ "Integer r2"
//? hover r3 ~ "Integer r3"
//? hover p2 ~ "String p2"
//? hover p3 ~ "String p3"
//? hover p ~ "String p"
//? diag none

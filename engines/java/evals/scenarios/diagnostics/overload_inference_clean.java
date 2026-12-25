import java.util.Arrays;
import java.util.Collection;
import java.util.List;

class Main {
    static <T> T first(T a, T b) { return a; }
    static <T extends Number> T max(T a, T b) { return a; }
    static <T extends Comparable<? super T>> T cmp(T a, T b) { return a; }
    static <E extends Throwable> E rethrow(E e) throws E { throw e; }

    interface G<T> { boolean m(T t); void other(String s); }
    interface H extends G<String> { default boolean m(String s) { return true; } }

    void run(List<String> strings, List<Integer> ints) {
        String s = first("a", "b");
        Integer i = max(1, 2);
        Number n = max(1, 2.0);
        String c = cmp("a", "b");
        Exception e = rethrow(new RuntimeException());
        Collection<? extends Number> numbers = Arrays.asList(1, 2.0);
        List<String> same = Arrays.asList("a", "b");
        H h = /*@q*/q -> q.isEmpty();
        System.out.println(s + i + n + c + e + numbers + same);
    }
}
//? hover q ~ "String q"
//? diag none

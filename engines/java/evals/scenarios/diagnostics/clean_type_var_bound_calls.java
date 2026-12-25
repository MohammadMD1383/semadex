import java.util.List;

class CleanTypeVarBoundCalls {
    interface Keyed<K> {
        K key();

        void set(K key);
    }

    static <T extends Number> void number(T t) {
        t.intValue();
        t.doubleValue();
        t.toString();
        t.equals(t);
        t.hashCode();
    }

    static <T extends Keyed<String>> void keyed(T t, String s) {
        t.set(s);
        String k = t.key();
        k.length();
    }

    static <T extends Comparable<T>> void comparable(T t) {
        t.compareTo(t);
    }

    static <T extends Number & Comparable<T>> void intersection(T t) {
        t.intValue();
        t.compareTo(t);
    }

    static <T extends List<String>> void list(T t, String s) {
        t.add(s);
        s.length();
    }
}
//? diag none

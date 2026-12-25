import java.util.ArrayList;
import java.util.List;

class Main<T, U extends Number> {
    @SuppressWarnings("unchecked")
    void valid(T t, U u, ArrayList<String> strings, List raw, List<? extends Number> numbers, int[] ints) {
        Object a = (Object) ints;
        Cloneable b = (Cloneable) ints;
        java.io.Serializable c = (java.io.Serializable) ints;
        List<String> d = (List<String>) strings;
        List<?> e = (List<?>) strings;
        List f = (List) strings;
        List<String> g = (List<String>) raw;
        List<Integer> h = (List<Integer>) numbers;
        String i = (String) t;
        Object j = (Object) t;
        Integer k = (Integer) u;
        Comparable<?> l = (Comparable<?>) u;
        Runnable m = (Runnable) u;
        Object[] n = (Object[]) new String[0];
        String[] o = (String[]) new Object[0];
        Comparable[] p = (Comparable[]) new Number[0];
        int[] q = (int[]) (Object) ints;
        Object r = (Object) 1;
        Number s = (Number) 1;
        Integer v = (Integer) 1;
    }
}
//? diag none

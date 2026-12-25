import java.util.ArrayList;
import java.util.List;

class Main<T extends Number> {
    void invalid(T t, int[] ints, List<Object> objects) {
        Object[] a = (Object[]) /*@a1*/ints;
        Integer[] b = (Integer[]) /*@a2*/new int[0];
        long[] c = (long[]) /*@c1*/new int[0];
        List<Integer> d = (List<Integer>) /*@d1*/new ArrayList<String>();
        List<Integer> e = (List<Integer>) /*@e1*/objects;
        String f = (String) /*@f1*/t;
        Runnable g = (Runnable) /*@g1*/ints;
    }
}
//? diag type-mismatch a1
//? diag type-mismatch a2
//? diag type-mismatch c1
//? diag type-mismatch d1
//? diag type-mismatch e1
//? diag type-mismatch f1
//? diag type-mismatch g1
//? diag exact

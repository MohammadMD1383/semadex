import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

class Main {
    static <T> T[] id(T[] x) { return x; }
    static <T> T id2(T x) { return x; }

    void iterables(List<String> list, String[] names, int[] numbers) {
        for (int i : numbers) { }
        for (Integer i : numbers) { }
        for (String s : names) { }
        for (String s : list) { }
        for (Object o : new ArrayList<>()) { }
    }

    void declarators() {
        int[] c, d;
        int e, f[];
        c = new int[1];
        d = new int[1];
        e = 1;
        f = new int[1];
    }

    void arrays() {
        int[] a = new int[] {1}.clone();
        Object o = new int[] {1}.clone();
        Cloneable cl = new String[] {"a"}.clone();
        String[] s = new String[] {"a"}.clone();
        Object[] objs = new String[] {"a"}.clone();
        Object nullArray = (int[]) null;
        Object nullThrowable = (Throwable) null;
        int unboxed = (int) (Integer) null;
        System.out.println(a.length + o.hashCode() + cl.hashCode() + s.length + objs.length
                + nullArray.hashCode() + nullThrowable.hashCode() + unboxed);
    }

    void genericResults() {
        Integer[] a = id(new Integer[] {1});
        int[] b = id2(new int[] {2});
        Integer[] c = Arrays.copyOf(new Integer[] {1}, 2);
        Object[] d = Arrays.copyOf(new String[] {"a"}, 1);
        System.out.println(a.length + b.length + c.length + d.length);
    }

    void conditions(boolean b, int x, String s) {
        if (b = true) { }
        while (b = false) { }
        if ((b = true)) { }
        if ((x = 1) == 1) { }
        for (; (s = "a").isEmpty(); ) { }
    }
}
//? diag none

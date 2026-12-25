import java.util.Comparator;
import java.util.Iterator;
import java.util.TreeMap;
import java.util.function.Function;

class Main {
    void m() {
        Comparator<String> ok = new Comparator<>() {
            public int compare(String a, String b) { return a.length() - b.length(); }
        };
        Iterator<String> it = new Iterator<>() {
            public boolean hasNext() { return false; }
            public String next() { return ""; }
        };
        Function<String, Integer> f = new Function<>() {
            public Integer apply(String s) { return s.length(); }
        };
        System.out.println(ok.compare("a", "b") + f.apply("x") + (it.hasNext() ? 1 : 0));
    }

    // 构造器实参位置上的菱形匿名类：父类型的类型实参来自构造器的形参类型
    static class Holder {
        Holder(Function<String, Class<?>> resolver) {}
    }

    Holder holder() {
        return new Holder(new Function<>() {
            @Override
            public Class<?> apply(String name) { return null; }
        });
    }

    TreeMap<String, Integer> sorted() {
        return new TreeMap<String, Integer>(new Comparator<>() {
            public int compare(String a, String b) { return a.length() - b.length(); }
        });
    }
}
//? diag none

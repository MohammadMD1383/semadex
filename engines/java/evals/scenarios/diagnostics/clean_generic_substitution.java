import java.util.*;
import java.util.function.Supplier;

class Main {
    void inner() {
        OuterQ<String> o = new OuterQ<>();
        OuterQ<String>.Inner i = o.new Inner();
        String a = i.get();
        String b = i.v;
        OuterQ<String>.Inner c = o.new Inner();
        String d = new OuterQ<String>().new Inner().get();
        OuterQ<String>.Inner e = o.new Inner<>();
        System.out.println(a + b + c + d + e);
    }

    void lower(
        List<? super Integer> sink,
        Iterator<? super Integer> it,
        Optional<? super Integer> opt,
        Supplier<? super Integer> sup,
        List<? extends Number> nums
    ) {
        Object a = sink.get(0);
        Object b = it.next();
        Object c = opt.get();
        Object d = sup.get();
        sink.add(1);
        sink.addAll(null);
        Number n = nums.get(0);
        String s = sink.get(0).toString();
        int h = sink.get(0).hashCode();
        boolean eq = sink.get(0) == null;
        String joined = sink.get(0) + "";
        boolean isString = sink.get(0) instanceof String;
        String cast = (String) sink.get(0);
        System.out.println(a + "" + b + c + d + n + s + h + eq + joined + isString + cast);
    }

    void explicit() {
        Two<String> a = new Two<String>("a");
        Two<String> b = new Two<>("a");
        List<String> c = new ArrayList<String>(List.of("a"));
        System.out.println(a.hashCode() + b.hashCode() + c.size());
    }
}

class OuterQ<T> {
    class Inner {
        T v;
        T get() { return null; }
    }
}

class Two<T> {
    <X> Two(X x) { }
    Two(String s) { }
}
//? diag none

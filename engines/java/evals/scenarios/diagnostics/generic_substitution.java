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
        var /*@innerMember*/e = i.get();
        var /*@innerField*/f = i.v;
        OuterQ<String>.Inner /*@innerCreate*/g = o.new Inner();
        System.out.println(a + b + c + d);
    }

    void lower(
        List<? super Integer> sink,
        Iterator<? super Integer> it,
        Optional<? super Integer> opt,
        Supplier<? super Integer> sup
    ) {
        Object a = sink.get(0);
        Object b = it.next();
        Object c = opt.get();
        Object d = sup.get();
        sink.add(1);
        Integer bad = /*@sinkBad*/sink.get(0);
        Number bad2 = /*@sinkBad2*/sink.get(0);
        var /*@sinkCapture*/e = sink.get(0);
        System.out.println(a + "" + b + c + d + e);
    }

    void explicit() {
        Two<String> a = new /*@two*/Two<String>("a");
        Two<String> b = new /*@twoDiamond*/Two<>("a");
        List<String> c = new /*@arrayList*/ArrayList<String>(List.of("a"));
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
//? diag type-mismatch sinkBad
//? diag type-mismatch sinkBad2
//? diag exact
//? hover innerMember ~ "String e"
//? hover innerField ~ "String f"
//? hover innerCreate ~ "OuterQ<String>.Inner g"
//? hover sinkCapture ~ "? super Integer"
//? hover two ~ "Two(String s)"
//? hover twoDiamond ~ "Two(String s)"
//? hover arrayList ~ "ArrayList(Collection<? extends String>"

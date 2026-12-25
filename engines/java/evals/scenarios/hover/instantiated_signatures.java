import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.stream.Collectors;

class Main {
    int run(Map<String, Integer> counts, List<String> names) {
        Integer n = counts./*@get*/get("a");
        List<Integer> sizes = names.stream()./*@map*/map(String::length).collect(Collectors.toList());
        names./*@add*/add("x");
        String joined = String./*@join*/join(",", names);
        return n + sizes.size() + joined.length();
    }

    void wildcards(List<? extends Number> numbers, List<? super Integer> integers) {
        Number n = numbers./*@upper*/get(0);
        Object o = integers./*@lower*/get(0);
        numbers./*@nested*/iterator();
    }

    static class Gen<T> { Gen(T t) {} Gen(T t, List<T> more) {} }
    class Inner<X> { Inner(X x) {} }
    static class Outer<A> { class Member<B> { Member(A a, B b) {} } }
    static class Child extends Outer<String> {
        void f() { new /*@outerParam*/Member<Integer>("s", 1); }
    }
    static class Two<T> { <U> Two(T t, U u) {} }

    @SuppressWarnings({"unchecked", "rawtypes"})
    void constructors(List<String> src) {
        List<String> a = new /*@ctor*/ArrayList<String>(src);
        Gen<String> g = new /*@gen*/Gen<String>("a", src);
        Gen<String> d = new /*@diamond*/Gen<>("a");
        List r = new /*@raw*/ArrayList(src);
        Inner<String> i = this.new /*@qualified*/Inner<String>("i");
        Two<String> t = new /*@genericCtor*/Two<String>("a", 1);
    }
}
//? hover get ~ "Integer get(Object key)"
//? hover get ~ "V get(Object key)"
//? hover map ~ "Stream<Integer> map(Function<? super String, ? extends Integer> mapper)"
//? hover add ~ "boolean add(String e)"
//? hover join ~ "static String join(CharSequence delimiter, Iterable<? extends CharSequence> elements)"
//? hover upper ~ "Number get(int"
//? hover upper !~ "? extends Number get("
//? hover lower ~ "Object get(int"
//? hover nested ~ "Iterator<? extends Number> iterator()"
//? hover ctor ~ "public ArrayList(Collection<? extends String> c)"
//? hover gen ~ "Gen(String t, List<String> more)"
//? hover diamond ~ "Gen(String t)"
//? hover diamond !~ "Gen(T t)"
//? hover raw ~ "public ArrayList(Collection<? extends E> c)"
//? hover raw !~ "Object"
//? hover qualified ~ "Inner(X x)"
//? hover qualified !~ "Inner(Object"
//? hover outerParam ~ "Member(A a, B b)"
//? hover outerParam !~ "Member(A a, Integer"
//? hover genericCtor ~ "<U> Two(T t, U u)"
//? hover genericCtor !~ "Two(String"
//? diag none

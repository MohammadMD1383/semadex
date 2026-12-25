import java.io.Serializable;

interface G { <T> void f(T t); }
interface Fn<T> { int apply(T t); }

class C<T extends Comparable<T>> {
    void f(T t) {
        t.compareTo(t);
    }
}
class D<T extends Number & Comparable<T>> {
    void g(T t) {
        t.compareTo(t);
        int i = t.intValue();
    }
}

class U {
    void ok() {
        Fn<String> good = String::length;
        G anon = new G() { public <T> void f(T t) { } };
        Object a = (Runnable & Serializable & Cloneable) () -> { };
        Object b = (Serializable & Runnable) () -> { };
        Object c = (Serializable & Comparable<String>) "x";
        C<String> c1 = new C<>();
        c1.f("x");
    }
}

class Ctor {
    <T> Ctor(T t) { }
}
class UseCtor {
    void f() {
        Ctor good = new Ctor("a");
        Ctor good2 = new <String>Ctor("a");
    }
}

class A<T> { void f(T t) { } }
class B extends A<String> { @Override void f(String s) { } }
class B2 extends A<String> { void f(Integer i) { } }
class E<T extends Number> { void f(T t) { } }
class F extends E<Integer> { @Override void f(Integer i) { } }
//? diag none

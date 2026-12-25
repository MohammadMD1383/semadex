import java.io.Serializable;

@FunctionalInterface
interface G { <T> void f(T t); }
interface Fn<T> { int apply(T t); }

class C502<T extends Comparable<T>> {
    void f(T t) {
        t./*@cmp1*/compareTo(1);
    }
}
class D502<T extends Number & Comparable<T>> {
    void g(T t) {
        t./*@cmp2*/compareTo(1);
    }
}

class U503 {
    void lam() {
        G lam = /*@g1*/x -> { };
    }
    void mref() {
        Fn<String> mref = /*@g2*/String::valueOf;
    }
}

class C504 {
    <T> C504(T t) { }
}
class Use504 {
    void f() {
        C504 bad = new <String>/*@c1*/C504(1);
    }
}

class Use505 {
    void bad() {
        Object s = (Runnable & Runnable) /*@r1*/() -> { };
    }
}

class Use506 {
    void bad() {
        Object u = (Cloneable & Serializable & Comparable<String>) /*@x1*/"x";
    }
}

class A507<T> { void f(T t) { } }
class B507 extends A507<String> { @/*@ov*/Override void /*@n1*/f(Object o) { } }
class B507b extends A507<String> { void /*@n2*/f(Object o) { } }
//? diag argument-mismatch cmp1
//? diag argument-mismatch cmp2
//? diag type-mismatch g1
//? diag type-mismatch g2
//? diag argument-mismatch c1
//? diag type-mismatch r1
//? diag type-mismatch x1
//? diag invalid-override ov
//? diag name-clash n1
//? diag name-clash n2
//? diag exact

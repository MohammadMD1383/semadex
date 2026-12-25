interface I { default void f() { } }
class C implements I {
    public void f() { I.super.f(); }
    class Inner {
        String s() { return C.super.toString(); }
    }
}
interface A { default void f() { } }
class E implements A { public void f() { A.super.f(); } }
//? diag none

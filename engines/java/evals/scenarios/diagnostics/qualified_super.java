interface I { default void f() { } static void s() { } }
interface J { }
class C implements J {
    void a() { /*@not_super*/I.super.f(); }
    void b() { /*@static_via_super*/I.super.s(); }
}
interface A { default void f() { } }
interface B extends A { }
class D implements B {
    public void f() { /*@not_direct*/A.super.f(); }
}
interface S { static void s() { } }
class E implements S {
    void g() { S.super./*@static_direct*/s(); }
}
//? diag not-enclosing-class not_super
//? diag not-enclosing-class static_via_super
//? diag not-enclosing-class not_direct
//? diag static-context static_direct
//? diag exact

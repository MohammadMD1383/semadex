// Local declarations and `_` at language level 13:
// - local enum / interface / record are gated at 16,
// - a local annotation type is never allowed,
// - `_` may only be declared in unnamed positions,
// - `yield(3);` is a call of the method named `yield` before Java 14.
class Main {
    int f() { return 1; }
    void yield(int x) { }
    void m() {
        /*@local_enum*/enum E { A }
        /*@local_interface*/interface I { }
        /*@local_ann*/@interface A { }
        /*@local_record*/record R(int x) { }
        int /*@decl*/_ = f();
        /*@assign*/_ = 2;
        int y = /*@read*/_;
        try { } catch (Exception /*@catch*/_) { }
        for (var /*@foreach*/_ : new int[0]) { }
        yield(3); // a method call at 13: no diagnostic
    }
    void p(int /*@param*/_) { }
}
//? level 13
//? diag feature-not-available local_enum
//? diag feature-not-available local_interface
//? diag not-allowed-here local_ann
//? diag feature-not-available local_record
//? diag feature-not-available decl
//? diag underscore-not-allowed assign
//? diag underscore-not-allowed read
//? diag feature-not-available catch
//? diag feature-not-available foreach
//? diag underscore-not-allowed param
//? diag exact

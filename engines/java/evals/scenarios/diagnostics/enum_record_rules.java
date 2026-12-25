// 枚举 / 记录声明层面的规则（#427-#435），每条都对应 javac 的一个错误。
enum E427 { A; }
class Use427 {
    E427 e = /*@enum_new*/new E427();
}

enum E428 { /*@A*/A; E428(int x) { } }

enum E429 {
    A { void f() { } },
    /*@abstract_constant*/B;
    abstract void f();
}

enum E430 {
    A;
    {
        int y = /*@enum_static*/X;
    }
    static int X = 1;
}

enum E431 {
    A;
    public static E431[] /*@implicit_values*/values() { return null; }
    public static E431 /*@implicit_value_of*/valueOf(String name) { return null; }
}

enum E432 {
    A;
    public /*@enum_public_ctor*/E432() { }
    final /*@enum_final_ctor*/E432(int x) { }
    static /*@enum_static_ctor*/E432(String s) { }
}

@interface A432 {
    static int /*@anno_static*/v();
}

record R432(int x) {
    native int /*@record_native*/x();
}

record R433(int /*@object_component*/hashCode) { }

record R434<T>(T x) {
    public String /*@generic_accessor*/x() { return ""; }
}

record R435(int x) {
    /*@compact_return*/R435 { return; }
}

//? diag abstract-instantiation enum_new
//? diag argument-mismatch A
//? diag missing-implementation abstract_constant
//? diag illegal-enum-static-reference enum_static
//? diag duplicate-variable implicit_values
//? diag duplicate-variable implicit_value_of
//? diag illegal-modifiers enum_public_ctor
//? diag illegal-modifiers enum_final_ctor
//? diag illegal-modifiers enum_static_ctor
//? diag illegal-modifiers anno_static
//? diag illegal-modifiers record_native
//? diag illegal-record-component-name object_component
//? diag type-mismatch generic_accessor
//? diag invalid-compact-constructor compact_return
//? diag exact

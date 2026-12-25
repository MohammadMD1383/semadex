class C {
    static /*@static_ctor*/C() { }
    final /*@final_ctor*/C(int x) { }
    native /*@native_ctor*/C(String s);
    static final native /*@all_ctor*/C(char c, long n) {}
}
//? diag illegal-modifiers static_ctor
//? diag illegal-modifiers final_ctor
//? diag illegal-modifiers native_ctor
//? diag illegal-modifiers all_ctor
//? diag only illegal-modifiers
//? diag exact

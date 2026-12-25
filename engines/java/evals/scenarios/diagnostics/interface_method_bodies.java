interface I {
    void /*@implicit_body*/f() { }
    abstract void /*@explicit_body*/e() { }
    private void /*@private_no_body*/g();
    default void /*@default_no_body*/h();
    static void /*@static_no_body*/s();
    private static void /*@private_static_no_body*/ps();
}

@interface A {
    int /*@annotation_body*/bad() { return 1; }
}
//? diag illegal-modifiers implicit_body
//? diag illegal-modifiers explicit_body
//? diag illegal-modifiers private_no_body
//? diag illegal-modifiers default_no_body
//? diag illegal-modifiers static_no_body
//? diag illegal-modifiers private_static_no_body
//? diag illegal-modifiers annotation_body
//? diag only illegal-modifiers
//? diag exact

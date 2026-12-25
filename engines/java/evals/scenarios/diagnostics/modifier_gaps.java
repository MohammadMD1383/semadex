class C {
    final volatile int /*@final_volatile*/x = 1;
    transient void /*@transient_method*/f() {}
    public protected void /*@public_protected_method*/g() {}
    public protected class /*@public_protected_class*/N {}
    public protected int /*@public_protected_field*/y;
    public protected /*@public_protected_ctor*/C() {}
}

static class /*@static_top*/D {}
private class /*@private_top*/E {}
protected class /*@protected_top*/F {}
//? diag illegal-modifiers final_volatile
//? diag illegal-modifiers transient_method
//? diag illegal-modifiers public_protected_method
//? diag illegal-modifiers public_protected_class
//? diag illegal-modifiers public_protected_field
//? diag illegal-modifiers public_protected_ctor
//? diag illegal-modifiers static_top
//? diag illegal-modifiers private_top
//? diag illegal-modifiers protected_top

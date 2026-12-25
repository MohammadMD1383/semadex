interface I {
    protected void /*@prot_method*/f();
    private int /*@priv_field*/X = 1;
    synchronized void /*@sync_method*/g();
    native void /*@native_method*/h();
    final void /*@final_method*/fin();
    protected int /*@prot_field*/pf = 2;
    transient int /*@trans_field*/tf = 3;
    volatile int /*@vol_field*/vf = 4;
    protected final synchronized native void /*@all_method*/many();
    private protected transient volatile int /*@all_field*/all = 5;
    private int /*@declarator_a*/da = 6, /*@declarator_b*/db = 7;
}
@interface Anno {
    protected int /*@anno_prot*/a();
    native int /*@anno_native*/b();
}
interface Outer {
    interface Inner { private int /*@inner_field*/bad = 8; }
}
//? diag illegal-modifiers prot_method
//? diag illegal-modifiers priv_field
//? diag illegal-modifiers sync_method
//? diag illegal-modifiers native_method
//? diag illegal-modifiers final_method
//? diag illegal-modifiers prot_field
//? diag illegal-modifiers trans_field
//? diag illegal-modifiers vol_field
//? diag illegal-modifiers all_method
//? diag illegal-modifiers all_field
//? diag illegal-modifiers declarator_a
//? diag illegal-modifiers declarator_b
//? diag illegal-modifiers anno_prot
//? diag illegal-modifiers anno_native
//? diag illegal-modifiers inner_field
//? diag only illegal-modifiers
//? diag exact

interface I {
    default void d() {}
    static void s() {}
    private void p() {}
    private static void ps() {}
    abstract void a();
    void i();
    public void pub();
}

@interface A {
    int value();
    int withDefault() default 0;
    public abstract int other();
}
//? diag none

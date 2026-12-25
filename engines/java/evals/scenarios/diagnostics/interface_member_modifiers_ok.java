@interface Marker {}
interface Clean {
    public static final int A = 1;
    @Marker static final int B = 2;
    int C = 3;
    private void priv() {}
    default void def() {}
    static void stat() {}
    abstract void abs();
    void imp();
    public void pub();
    class Nested {
        private int f = 1;
        protected void prot() {}
        synchronized void sync() {}
        native void nat();
        final void fin() {}
    }
    @interface A { int value(); }
}
//? diag none

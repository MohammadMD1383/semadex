class Main {
    interface Fn { int apply(int x); }
    Runnable field = (() -> {});
    Runnable[] array = { (() -> {}) };

    Runnable make(boolean c) {
        Runnable local = ((() -> {}));
        local = (() -> {});
        take((() -> {}));
        take(c ? (() -> {}) : () -> {});
        Fn f = (Fn) (x -> x + 1);
        ((Runnable) () -> {}).run();
        int n = ((Fn) x -> x).apply(1) + 1;
        Object o = (Runnable) () -> {};
        Runnable r = switch (n) { case 1 -> () -> {}; default -> (() -> {}); };
        String s = "" + o + r + local + f + n;
        take(this::make2);
        return (() -> {});
    }

    void make2() {}

    void take(Runnable r) {}
}
//? diag none

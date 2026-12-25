final class Closed {
    static final int LIMIT = 1;
    final int value = 2;
    volatile int shared;
    final void locked() {}
    private final void helper() {}
    static final void util() {}
    native void nativeMethod();
    synchronized final void sync() {}
}

abstract class Base {
    static final int CONST = 3;
    abstract void run();
    protected abstract int size();
    final void done() {}
}

class Impl extends Base {
    void run() {}
    protected int size() { return 1; }
}

interface Api {
    int X = 1;
    void call();
    default void d() {}
    static void s() {}
    private void p() {}
    private static void ps() {}
}

interface Sub extends Api {
    void more();
}

enum Color {
    RED, GREEN;

    static final int COUNT = 2;
    final void describe() {}
}

enum Mode implements Api {
    A;

    public void call() {}
}

record Point(int x, int y) {
    final int sum() { return x + y; }
}

final record Frozen(int x) {}

@interface Marker {
    int value();
    String name() default "";
}

class Outer {
    private abstract static class NestedBase {
        abstract void go();
    }

    static final class NestedImpl extends NestedBase {
        void go() {}
    }
}

class LocalHolder {
    void m() {
        final class Local {}
        new Local();
        abstract class LocalBase { abstract void f(); }
        class LocalImpl extends LocalBase { void f() {} }
        new LocalImpl();
    }
}

abstract class Task {
    abstract void run();
}

class UseTask {
    Task t = new Task() {
        void run() {}
    };
}

class Parent {}
class Child extends Parent {}
//? diag none

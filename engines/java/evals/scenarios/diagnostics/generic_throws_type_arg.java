// 泛型方法的 `throws X` 要代入调用写出的类型实参：`Main.<E1>f()` 抛的是 E1。
class Main {
    static class E1 extends Exception {}

    static <X extends Throwable> void f() throws X {
        throw (X) new E1();
    }

    void repro() {
        Main.<E1>/*@explicit*/f();
    }

    void inTry() {
        try {
            Main.<E1>f();
        } catch (E1 e) {
            System.out.println(e);
        }
    }

    void declared() throws E1 {
        Main.<E1>f();
    }
}
//? diag unhandled-exception explicit
//? diag exact

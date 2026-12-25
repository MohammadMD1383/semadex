// 不写类型实参时 X 推断为 RuntimeException（JLS §18.4）；显式写 RuntimeException、
// catch 住 E1 或者在方法上声明 throws E1 都不该报未处理的异常。
class Main {
    static class E1 extends Exception {}

    static <X extends Throwable> void f() throws X {
        throw (X) new E1();
    }

    void inferred() {
        f();
    }

    void runtime() {
        Main.<RuntimeException>f();
    }

    void caught() {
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
//? diag none

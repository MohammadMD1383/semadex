import java.util.concurrent.Callable;

class LambdaNoApplicableOverloadClean {
    static void f(Runnable x) { }
    static void f(Callable<String> x) { }

    static void g(Runnable x) { }
    static void g(Callable<Integer> x) { }

    void use() {
        f(() -> {});
        f(() -> "s");
        g(() -> 1);
    }
}
//? diag none

import java.util.concurrent.Callable;

class LambdaNoApplicableOverload {
    static void f(Runnable x) { }
    static void f(Callable<String> x) { }

    static void g(Runnable x) { }
    static void g(Callable<Integer> x) { }

    void use() {
        // `() -> 1` 对 Runnable（void，表达式体不是语句表达式）和 Callable<String>
        // （体返回 int，不是 String）都不适用：javac 报 no suitable method found
        /*@noOverload*/f(() -> 1);
        // 下面三个都有唯一相容的候选
        f(() -> {});
        f(() -> "s");
        g(() -> 1);
    }
}
//? diag argument-mismatch noOverload
//? diag exact

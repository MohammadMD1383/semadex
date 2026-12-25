import java.util.function.*;

interface NotFn {
}

sealed class /*@sealed_class*/Root {
}

class Main {
    static boolean flag = true;

    Supplier<Integer> missingReturn = () -> /*@missing_return*/{ if (flag) return 1; };
    Function<Integer, Integer> boxing = (int x) -> /*@param_boxing*/x;
    Function<String, Integer> unrelated = (Integer x) -> /*@param_unrelated*/1;
    NotFn notFn = () -> /*@not_functional*/{ };
    Function<Integer, Integer> self = x -> /*@self_ref*/self.apply(x);

    Supplier<Integer> complete = () -> { if (flag) return 1; return 2; };
    Supplier<Integer> throwing = () -> { throw new RuntimeException(); };
    Function<Integer, Integer> exact = (Integer x) -> x;
    Function<? super Integer, Integer> wildcard = (Number x) -> 1;
    Runnable runnable = () -> { };
    Runnable voidReturn = () -> { if (flag) return; };
    Function<Integer, Integer> ok = x -> x;
    Function<Integer, Integer> qualified = x -> this.qualified.apply(x);
}
//? diag sealed-subtype sealed_class
//? diag type-mismatch missing_return
//? diag type-mismatch param_boxing
//? diag type-mismatch param_unrelated
//? diag type-mismatch not_functional
//? diag illegal-forward-reference self_ref
//? diag exact

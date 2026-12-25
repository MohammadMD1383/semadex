import java.util.function.*;

sealed interface Shape permits Circle, Square {
}

final class Circle implements Shape {
}

final class Square implements Shape {
}

sealed class Root {
}

final class Leaf extends Root {
}

class Main {
    static boolean flag = true;

    Supplier<Integer> complete = () -> { if (flag) return 1; return 2; };
    Supplier<Integer> throwing = () -> { throw new RuntimeException(); };
    Supplier<Integer> looping = () -> { while (true) { } };
    Supplier<Integer> ifElse = () -> { if (flag) return 1; else throw new RuntimeException(); };

    Function<Integer, Integer> exact = (Integer x) -> x;
    Function<? super Integer, Integer> lower = (Number x) -> 1;
    Function<? extends Number, Integer> upper = (Integer x) -> 1;
    Consumer<?> unbounded = (String s) -> { };
    Function<int[], Integer> varargs = (int... x) -> 1;
    Function<int[], Integer> array = (int[] x) -> 1;

    Runnable runnable = () -> { };
    Runnable voidReturn = () -> { if (flag) return; };
    Function<Integer, Integer> ok = x -> x;
    Function<Integer, Integer> qualified = x -> this.qualified.apply(x);
}
//? diag none

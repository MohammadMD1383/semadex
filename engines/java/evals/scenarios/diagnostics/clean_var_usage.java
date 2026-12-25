import java.io.StringReader;
import java.util.List;
import java.util.function.Function;
import java.util.function.IntBinaryOperator;
import java.util.function.IntUnaryOperator;
import java.util.function.Supplier;

record Pair(Object left, Object right) {}

class Names {
    int var = 1;
    static Object var() { return null; }
    void take(int var) { System.out.println(var); }
    <X> void var(X x) {}
}

class Uses {
    int locals(String[] words, List<String> list, Object o) throws Exception {
        var count = 0;
        var copy = new int[] {1, 2};
        for (var word : words) {
            count += word.length();
        }
        try (var reader = new StringReader("")) {
            count += reader.read();
        }
        IntBinaryOperator add = (var a, var b) -> a + b;
        IntBinaryOperator addFinal = (final var a, var b) -> a + b;
        IntBinaryOperator sub = (a, b) -> a - b;
        IntBinaryOperator mul = (int a, int b) -> a * b;
        IntUnaryOperator neg = (var a) -> -a;
        IntBinaryOperator escaped = (var a, \u0076ar b) -> a + b;
        Function<String[], String> first = (var s) -> s[0];
        if (o instanceof Pair(var left, var right)) {
            count += left.hashCode() + right.hashCode();
        }
        count += switch (o) {
            case Pair(var l, var r) -> 1;
            default -> 0;
        };
        return count + copy.length + add.applyAsInt(1, 2) + addFinal.applyAsInt(1, 2)
                + sub.applyAsInt(1, 2) + escaped.applyAsInt(1, 2) + mul.applyAsInt(1, 2) + neg.applyAsInt(1)
                + first.apply(words).length() + list.size();
    }

    int variableNamedVar(Names names) {
        int var = 1;
        var = var + 1;
        int[] arr = {var};
        Object obj = arr;
        Supplier<String> ref = obj::toString;
        IntUnaryOperator implicit = var2 -> var2 + 1;
        IntBinaryOperator named = (var1, x) -> var1 + x;
        IntBinaryOperator typed = (int var1, int x) -> var1 + x;
        boolean less = var < arr[0];
        long widened = (long) (var);
        int paren = (var) + 1;
        label: for (;;) {
            break label;
        }
        Names.var();
        names.var("");
        names.<String>var("");
        return names.var + paren + (less ? 1 : 0) + (int) widened + ref.get().length()
                + implicit.applyAsInt(1) + named.applyAsInt(1, 2) + typed.applyAsInt(1, 2)
                + (obj instanceof Integer ? 1 : 0);
    }
}
//? diag none

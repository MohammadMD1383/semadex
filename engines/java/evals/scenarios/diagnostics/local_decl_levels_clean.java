// Legal companions: unnamed variables / patterns in every allowed position, and
// local enum / interface / record at level 25 (16+).
import java.util.function.BiFunction;
import java.util.function.IntUnaryOperator;

class Main {
    int f() { return 1; }

    void m() {
        var _ = f();
        var _ = f();
        BiFunction<Integer, Integer, Integer> a = (_, _) -> 1;
        BiFunction<Integer, Integer, Integer> b = (Integer _, Integer y) -> y;
        BiFunction<Integer, Integer, Integer> c = (var _, var y) -> y;
        IntUnaryOperator d = _ -> 1;
        try { } catch (Exception _) { }
        try (var _ = new java.io.StringReader("")) { }
        for (var _ : new int[0]) { }
        for (int _ : new int[0]) { }
        Object o = "x";
        switch (o) { case String _ -> { } default -> { } }
        if (o instanceof String _) { }

        enum E { A }
        interface I { }
        record R(int x) { }
        class C { }
    }
}
//? level 25
//? diag none

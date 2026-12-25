import java.util.List;

class Main<T extends Number> {
    void parameterized(List<String> strings, List<Integer> integers) {
        boolean a = /*@generic*/strings instanceof List<Integer>;
        boolean b = strings instanceof List<String>;
        boolean c = strings instanceof List<?>;
        boolean d = strings instanceof List;
        boolean e = integers instanceof List<? extends Number>;
        boolean g = /*@plain*/"s" instanceof Integer;
        System.out.println("" + a + b + c + d + e + g);
    }

    void typeVariable(T t, Object o) {
        boolean a = t instanceof T;
        boolean b = t instanceof Object;
        boolean c = t instanceof Number;
        boolean d = o instanceof /*@typevar*/T;
        System.out.println("" + a + b + c + d);
    }
}
//? diag type-mismatch generic
//? diag type-mismatch plain
//? diag type-mismatch typevar
//? diag exact

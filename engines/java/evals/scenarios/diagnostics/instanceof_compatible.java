import java.util.List;

class Main<T extends Number> {
    void parameterized(List<String> strings, List<Integer> integers) {
        boolean a = strings instanceof List<String>;
        boolean b = strings instanceof List<?>;
        boolean c = strings instanceof List;
        boolean d = strings instanceof List<? extends CharSequence>;
        boolean e = integers instanceof List<? extends Number>;
        boolean f = integers instanceof List<? super Integer>;
        System.out.println("" + a + b + c + d + e + f);
    }

    void typeVariable(T t) {
        boolean a = t instanceof Object;
        boolean b = t instanceof Number;
        System.out.println("" + a + b);
    }
}
//? diag none

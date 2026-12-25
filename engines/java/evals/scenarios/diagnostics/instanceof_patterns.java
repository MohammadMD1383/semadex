import java.util.ArrayList;
import java.util.List;

class Main {
    void f(Object o, List<String> strings, List<?> wild) {
        boolean a = /*@object*/o instanceof List<String> l;
        boolean b = /*@strings*/strings instanceof List<Integer> l;
        boolean c = o instanceof List<?> l;
        boolean d = o instanceof List l;
        boolean e = strings instanceof List<String> l;
        boolean f = o instanceof String s;
        boolean g = /*@object_arraylist*/o instanceof ArrayList<String> l;
        boolean h = strings instanceof ArrayList<String> l;
        boolean i = o instanceof ArrayList<?> l;
        boolean j = /*@object_list_extends*/o instanceof List<? extends String> l;
        boolean k = /*@wild*/wild instanceof ArrayList<String> l;
        System.out.println("" + a + b + c + d + e + f + g + h + i + j + k);
    }
}
//? diag type-mismatch object
//? diag type-mismatch strings
//? diag type-mismatch object_arraylist
//? diag type-mismatch object_list_extends
//? diag type-mismatch wild
//? diag exact

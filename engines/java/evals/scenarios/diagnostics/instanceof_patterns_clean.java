import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

class Main {
    void f(Object o, List<String> strings, Map<String, Integer> map) {
        boolean a = o instanceof List<?> l;
        boolean b = o instanceof List l;
        boolean c = strings instanceof List<String> l;
        boolean d = o instanceof String s;
        boolean e = strings instanceof ArrayList<String> l;
        boolean f = map instanceof HashMap<String, Integer> l;
        boolean g = strings instanceof List<? extends CharSequence> l;
        boolean h = o instanceof ArrayList<?> l;
        boolean i = o instanceof List<? extends Object> l;
        System.out.println("" + a + b + c + d + e + f + g + h + i);
    }
}
//? diag none

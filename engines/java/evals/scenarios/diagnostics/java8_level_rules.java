//- /app/Java8LevelRules.java
package app;

import java.io.StringReader;
import java.util.ArrayList;

class Java8LevelRules {
    class Inner {
        /*@field*/static int x = 1;
        /*@method*/static void f() { }
        static final int K = 1;
        /*@iface*/interface I { }
    }

    void twr() throws Exception {
        StringReader r = new StringReader("a");
        try (/*@res*/r) { }
        try (StringReader ok = new StringReader("a")) { }
    }

    void anon() {
        ArrayList<String> anon = new ArrayList</*@anon*/>() { };
        ArrayList<String> explicit = new ArrayList<String>() { };
        ArrayList<String> plain = new ArrayList<>();
    }

    void arr() {
        int[] b;
        b = /*@arr*/{1};
        b = new int[]{1};
        int[] ok = {1};
    }
}
//? level 8
//? diag feature-not-available field
//? diag feature-not-available method
//? diag feature-not-available iface
//? diag feature-not-available res
//? diag feature-not-available anon
//? diag syntax-error arr
//? diag exact

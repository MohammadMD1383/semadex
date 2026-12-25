//- /app/Java8LevelRulesRelaxed.java
package app;

import java.io.StringReader;
import java.util.ArrayList;

class Java8LevelRulesRelaxed {
    class Inner {
        static int x = 1;
        static void f() { }
        static { }
        static class N { }
        interface I { }
    }

    void twr() throws Exception {
        StringReader r = new StringReader("a");
        try (r) { }
    }

    void anon() {
        ArrayList<String> anon = new ArrayList<>() { };
    }
}
//? level 25
//? diag none

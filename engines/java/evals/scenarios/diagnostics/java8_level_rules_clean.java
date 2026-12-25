//- /app/Java8LevelRulesClean.java
package app;

import java.io.StringReader;
import java.util.ArrayList;

class Java8LevelRulesClean {
    class Inner {
        static final int K = 1;
        static final String S = "s";
    }

    void twr() throws Exception {
        try (StringReader r = new StringReader("a")) { }
    }

    void anon() {
        ArrayList<String> explicit = new ArrayList<String>() { };
        ArrayList<String> plain = new ArrayList<>();
    }

    void arr() {
        int[] a = {1};
        int[][] b = {{1}, {2}};
        a = new int[]{3};
    }
}
//? level 8
//? diag none

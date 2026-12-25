//- /Record.java
package app;

public class Record {
}
//- /Main.java
package app;

import java.util.List;
import java.util.Map;
;

public class Main implements Comparable<Main>, Runnable {
    List<String> names;
    Map<String, String> values;

    public int compareTo(Main other) {
        return 0;
    }

    public void run() {
    }
}

interface Named {
    String toString();

    boolean equals(Object other);

    default String describe() {
        return "named";
    }

    static String text() {
        return "";
    }
}

interface Pair<A, B> extends Comparable<Pair<A, B>> {
}

class Custom extends Record {
}

enum Kind implements Named {
    A;

    public String describe() {
        return "kind";
    }
}

record Point(int x) implements Named {
}

class Shadow {
    void f() {
        class Enum {
        }
        class Sub extends Enum {
        }
    }
}
//? diag none

//- /p/Nest.java
package p;

public class Nest {
    interface I {
        String x = "";
    }

    static class P {
        private int x;
    }

    static class C extends P implements I {
        int f() {
            return x.length();
        }
    }
}
//- /p/Outer.java
package p;

public class Outer {
    String x = "";

    static class Q {
        public int x;
    }

    static class P extends Q {
        private int x;
    }

    class C extends P {
        int f() {
            return x.length();
        }
    }
}
//- /p/Base.java
package p;

public class Base {
    int x;
}
//- /q/Sub.java
package q;

public class Sub extends p.Base implements Names {
    int f() {
        return x.length();
    }
}

interface Names {
    String x = "";
}
//- /q/Middle.java
package q;

public class Middle extends p.Base {}
//- /p/Back.java
package p;

public class Back extends q.Middle implements Named {
    int f() {
        return x.length();
    }
}

interface Named extends Deep {}

interface Deep {
    String x = "";
}
//? diag none

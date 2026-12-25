//- /app/a/S.java
package app.a;

public class S {
    protected S() { }
    public S(int x) { }
    protected static class N { }
    protected class I { }
    public static class P { public P() { } }
}
//- /app/a/Same.java
package app.a;

class Same {
    void ok(S s) {
        new S();
        new S.N();
        s.new I();
        new S.P();
    }
}
//- /app/b/C.java
package app.b;

import app.a.S;

public class C extends S {
    void ok() {
        new S() { };
        new N() { };
        new I() { };
        new C();
    }
}
//- /app/b/D.java
package app.b;

import app.a.S;

public class D {
    void okAnonymous() {
        new S() { };
        new S.P();
    }
}
//- /Q.java
class A {
    private A() { }

    static class Nested {
        A a = new A();
    }

    void ok() { new A(); }
}
//? diag none

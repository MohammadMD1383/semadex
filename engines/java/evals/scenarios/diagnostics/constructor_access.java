//- /app/a/S.java
package app.a;

public class S {
    protected S() { }
    protected static class N { }
    protected class I { }
}
//- /app/a/Same.java
package app.a;

class Same {
    void ok(S s) {
        new S();
        new S.N();
        s.new I();
    }
}
//- /app/b/C.java
package app.b;

import app.a.S;

public class C extends S {
    void bad() {
        new /*@protected_ctor*/S();
        new /*@protected_nested*/N();
        new /*@protected_inner*/I();
    }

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
    void okAnonymous() { new S() { }; }
}
//- /Q.java
class A {
    private A() { }

    static class Nested {
        A a = new A();
    }
}

class B {
    A a = new /*@private_ctor*/A();
}
//? diag inaccessible-member protected_ctor
//? diag inaccessible-member protected_nested
//? diag inaccessible-member protected_inner
//? diag inaccessible-member private_ctor
//? diag exact

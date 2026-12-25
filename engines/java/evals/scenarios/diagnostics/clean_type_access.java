//- /app/a/S.java
package app.a;

class S { }
//- /app/a/A.java
package app.a;

public class A {
    public static class N { }
    protected static class M { }
    protected class I { }

    M own;
    I ownInstance;
}
//- /app/a/Use.java
package app.a;

class Use {
    S s;
    A.N n;
    A.M m;
    A.I i;
}
//- /app/b/Sub.java
package app.b;

import app.a.A;

class Sub extends A {
    N n;
    M m;
    I i;
    A.N an;
    A.M am;
    A.I ai;
}
//? diag none

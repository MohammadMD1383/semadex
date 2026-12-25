//- /app/a/S.java
package app.a;

class S { }
//- /app/a/A.java
package app.a;

public class A {
    static class N { }
}
//- /app/a/P.java
package app.a;

public class P {
    protected static class M { }
}
//- /app/b/C.java
package app.b;

import app.a.S;
import app.a.A;
import app.a.P;

class C extends /*@top_level*/S { }

class D {
    A./*@package_nested*/N n;
    P./*@protected_nested*/M m;
}
//? diag inaccessible-member top_level
//? diag inaccessible-member package_nested
//? diag inaccessible-member protected_nested
//? diag exact

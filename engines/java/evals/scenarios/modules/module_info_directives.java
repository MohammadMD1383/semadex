//- /src/module-info.java
package /*@pkg*/p;

module r2.bad {
    requires /*@static*/static java.base;
    requires /*@requires_dup*/java.base;
    exports p;
    exports /*@exports_dup*/p;
    exports q to java.base, /*@exports_to*/java.base;
    opens p;
    opens /*@opens_dup*/p;
    opens q to java.base, /*@opens_to*/java.base;
    uses p.Svc;
    uses /*@uses_dup*/p.Svc;
    provides p.Svc with p.Impl, /*@provider*/p.Impl;
    provides /*@provides_dup*/p.Svc with p.Impl2;
}
//- /src/p/Q.java
package p;

public class Q {}
//- /src/p/Svc.java
package p;

public interface Svc {}
//- /src/p/Impl.java
package p;

public class Impl implements Svc {}
//- /src/p/Impl2.java
package p;

public class Impl2 implements Svc {}
//- /src/q/Q.java
package q;

public class Q {}
//? diag syntax-error pkg
//? diag illegal-modifiers static
//? diag duplicate-module-directive requires_dup
//? diag duplicate-module-directive exports_dup
//? diag duplicate-module-directive exports_to
//? diag duplicate-module-directive opens_dup
//? diag duplicate-module-directive opens_to
//? diag duplicate-module-directive uses_dup
//? diag duplicate-module-directive provider
//? diag duplicate-module-directive provides_dup
//? diag exact

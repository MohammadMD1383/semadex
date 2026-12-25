//- /src/module-info.java
module r2.clean {
    requires transitive static java.logging;
    requires static transitive java.sql;
    exports p;
    opens p;
    opens no.such.pkg;
    uses p.Svc;
    provides p.Svc with p.Impl;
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
//? diag exact

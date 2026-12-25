//? module app
//- /app/module-info.java
module app {
    requires java.base;
    uses /*@uses_missing*/no.such.Service;
    uses /*@uses_unread*/java.sql.Driver;
    provides /*@provides_unread*/java.sql.Driver with p.SqlImpl;
    provides /*@provides_missing*/no.such.Svc with p.Impl;
    provides p.Svc1 with /*@not_subtype*/p.NotSubtype;
    provides p.Svc2 with /*@provider_missing*/p.Missing;
    provides p.Svc3 with /*@abstract*/p.AbsImpl;
    provides p.Svc4 with /*@ctor*/p.PrivImpl;
    provides p.Svc5 with /*@inner*/p.Outer.InnerImpl;
    provides p.Svc6 with /*@no_default_ctor*/p.LoaderImpl;
}
//- /app/p/Impl.java
package p;

public class Impl {}
//- /app/p/SqlImpl.java
package p;

public class SqlImpl {}
//- /app/p/Svc1.java
package p;

public interface Svc1 {}
//- /app/p/NotSubtype.java
package p;

public class NotSubtype {}
//- /app/p/Svc2.java
package p;

public interface Svc2 {}
//- /app/p/Svc3.java
package p;

public interface Svc3 {}
//- /app/p/AbsImpl.java
package p;

public abstract class AbsImpl implements Svc3 {}
//- /app/p/Svc4.java
package p;

public interface Svc4 {}
//- /app/p/PrivImpl.java
package p;

public class PrivImpl implements Svc4 {
    private PrivImpl() {}
}
//- /app/p/Svc5.java
package p;

public interface Svc5 {}
//- /app/p/Outer.java
package p;

public class Outer {
    public class InnerImpl implements Svc5 {}
}
//- /app/p/Svc6.java
package p;

public interface Svc6 {}
//- /app/p/LoaderImpl.java
package p;

public class LoaderImpl implements Svc6 {
    public LoaderImpl(int x) {}
}
//? diag unresolved-type uses_missing
//? diag inaccessible-member uses_unread
//? diag inaccessible-member provides_unread
//? diag unresolved-type provides_missing
//? diag invalid-service-provider not_subtype
//? diag unresolved-type provider_missing
//? diag invalid-service-provider abstract
//? diag invalid-service-provider ctor
//? diag invalid-service-provider inner
//? diag invalid-service-provider no_default_ctor
//? diag exact

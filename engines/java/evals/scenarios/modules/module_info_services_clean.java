//? module app
//- /app/module-info.java
module app {
    requires java.base;
    uses p.SvcA;
    provides p.SvcA with p.Concrete;
    provides p.SvcB with p.Factory;
    provides p.SvcC with p.Outer.StaticImpl;
    provides p.SvcD with p.ExplicitCtor;
}
//- /app/p/SvcA.java
package p;

public interface SvcA {}
//- /app/p/Concrete.java
package p;

public class Concrete implements SvcA {}
//- /app/p/SvcB.java
package p;

public interface SvcB {}
//- /app/p/Factory.java
package p;

public class Factory implements SvcB {
    private Factory() {}

    public static SvcB provider() {
        return new Factory();
    }
}
//- /app/p/SvcC.java
package p;

public interface SvcC {}
//- /app/p/Outer.java
package p;

public class Outer {
    public static class StaticImpl implements SvcC {}
}
//- /app/p/SvcD.java
package p;

public interface SvcD {}
//- /app/p/ExplicitCtor.java
package p;

public class ExplicitCtor implements SvcD {
    public ExplicitCtor() {}
}
//? diag none

//- /app/src/main/java/module-info.java
module m.app {
    requires m.core;
    requires m.other;
}
//- /app/src/main/java/app/Main.java
package app;

import other.api.T;

import java.util.List;

public class Main {
    T t;
    Local local;
    List<String> list;
    Runnable runnable = () -> { };

    void f(other.api.Nx nx) { }

    int g(core.api.Api api) { api.setFn(x -> x + 1); return 1; }

    Object h() { return (other.api.T) null; }
}
//- /app/src/main/java/app/Local.java
package app;

public class Local { }
//- /app/src/main/java/app/Sub.java
package app;

public class Sub extends other.api.Nx { }
//- /app/src/main/java/app/Intf.java
package app;

public class Intf implements other.api.Itf {
    public int m() { return 1; }
}
//- /core/src/main/java/module-info.java module:core
module m.core {
    exports core.api;
}
//- /core/src/main/java/core/api/Api.java module:core
package core.api;

public class Api {
    public void setFn(core.api.Fn f) { }
}
//- /core/src/main/java/core/api/Fn.java module:core
package core.api;

public interface Fn {
    int f(int x);
}
//- /other/src/main/java/module-info.java module:other
module m.other {
    exports other.api;
}
//- /other/src/main/java/other/api/T.java module:other
package other.api;

public class T { }
//- /other/src/main/java/other/api/Nx.java module:other
package other.api;

public class Nx { }
//- /other/src/main/java/other/api/Itf.java module:other
package other.api;

public interface Itf {
    int m();
}
//? module app core other
//? module core
//? module other
//? diag none

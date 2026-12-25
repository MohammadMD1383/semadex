//- /app/src/main/java/module-info.java
module m.app {
    requires m.core;
}
//- /app/src/main/java/app/Main.java
package app;

@/*@ann*/core.internal.Ann
public class Main {
    other.api./*@field*/T t = null;

    void f(java.util.List</*@param*/other.api.T> p) { }

    int g() { Object o = (/*@cast*/other.api.T) null; return 1; }

    int h(core.api.Api api) { api.setFn(/*@lambda*/x -> x + 1); return 1; }
}
//- /app/src/main/java/app/Sub.java
package app;

public class Sub extends /*@extends*/other.api.Nx { }
//- /app/src/main/java/app/Intf.java
package app;

public class Intf implements /*@implements*/other.api.Itf {
    public int m() { return 1; }
}
//- /core/src/main/java/module-info.java module:core
module m.core {
    exports core.api;
}
//- /core/src/main/java/core/api/Api.java module:core
package core.api;

public class Api {
    public void setFn(core.internal.Fn f) { }
}
//- /core/src/main/java/core/internal/Fn.java module:core
package core.internal;

public interface Fn {
    int f(int x);
}
//- /core/src/main/java/core/internal/Ann.java module:core
package core.internal;

import java.lang.annotation.ElementType;
import java.lang.annotation.Target;

@Target(ElementType.TYPE)
public @interface Ann { }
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
//? diag inaccessible-member ann
//? diag inaccessible-member field
//? diag inaccessible-member param
//? diag inaccessible-member cast
//? diag inaccessible-member lambda
//? diag inaccessible-member extends
//? diag inaccessible-member implements
//? diag exact

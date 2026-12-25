//? module app core
//? module core app
//- /app/src/main/java/module-info.java
module m.app {
    requires /*@app_cycle*/m.core;
    exports app;
}
//- /app/src/main/java/app/Main.java
package app;

public class Main {}
//- /core/src/main/java/module-info.java module:core
module m.core {
    requires /*@core_cycle*/m.app;
    exports core.api;
}
//- /core/src/main/java/core/api/Api.java module:core
package core.api;

public class Api {}
//? diag cyclic-module-dependence app_cycle
//? diag cyclic-module-dependence core_cycle
//? diag exact

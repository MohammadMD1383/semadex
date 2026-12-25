//- /app/module-info.java
module app {
    requires java.base;
    requires /*@cycle*/app;
}
//- /app/p/Q.java
package p;

public class Q {}
//? diag cyclic-module-dependence cycle
//? diag exact

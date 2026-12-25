//? module app
//- /app/module-info.java
module app {
    requires java.base;
}
//- /app/java/util/W.java
package /*@split*/java.util;

public class W {}
//- /app/p/Clean.java
package p;

public class Clean {}
//? diag split-package split
//? diag exact

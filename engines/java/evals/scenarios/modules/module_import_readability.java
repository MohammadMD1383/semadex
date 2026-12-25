//- /app/src/main/java/module-info.java
module m.app {
}
//- /app/src/main/java/app/Main.java
package app;

import module /*@unread*/m.other;

public class Main { }
//- /app/src/main/java/app/Base.java
package app;

import module java.base;

public class Base { }
//- /app2/src/main/java/module-info.java module:app2
module m.app2 {
    requires m.other;
}
//- /app2/src/main/java/app2/Read.java module:app2
package app2;

import module m.other;

public class Read { }
//- /other/src/main/java/module-info.java module:other
module m.other {
    exports other.api;
}
//- /other/src/main/java/other/api/T.java module:other
package other.api;

public class T { }
//? module app other
//? module other
//? module app2 other
//? diag unresolved-import unread
//? diag exact

//- /app/Holders.java
package app;

public class Holders {
    public static class First { public static class Item {} }
    public static class Second { public static class Item {} }
}
//- /app/Common.java
package app;

public interface Common { int SHARED = 1; }
//- /app/Left.java
package app;

public interface Left extends Common {}
//- /app/Right.java
package app;

public interface Right extends Common {}
//- /app/Single.java
package app;

import static java.lang.Integer.*;

class Single {
    int value = MIN_VALUE;
}
//- /app/Explicit.java
package app;

import static java.lang.Integer.*;
import static java.lang.Byte.*;
import static java.lang.Byte.MIN_VALUE;

class Explicit {
    int value = MIN_VALUE;
}
//- /app/OneOnly.java
package app;

import static java.lang.Integer.*;
import static java.lang.Byte.*;

class OneOnly {
    int value = parseInt("1");
}
//- /app/Inherited.java
package app;

import static app.Left.*;
import static app.Right.*;

class Inherited {
    int value = SHARED;
}
//- /app/TypeExplicit.java
package app;

import static app.Holders.First.*;
import static app.Holders.Second.*;
import static app.Holders.Second.Item;

class TypeExplicit {
    Item item;
}
//? diag none

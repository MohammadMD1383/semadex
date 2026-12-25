//- /app/Holders.java
package app;

public class Holders {
    public static class First { public static class Item {} }
    public static class Second { public static class Item {} }
}
//- /app/Ambiguous.java
package app;

import static java.lang.Integer.*;
import static java.lang.Byte.*;

class Ambiguous {
    int field = /*@field*/MIN_VALUE;
}
//- /app/MethodAmbiguous.java
package app;

import static java.lang.Math.*;
import static java.lang.StrictMath.*;

class MethodAmbiguous {
    double value = /*@method*/abs(-1);
}
//- /app/TypeAmbiguous.java
package app;

import static app.Holders.First.*;
import static app.Holders.Second.*;

class TypeAmbiguous {
    /*@type*/Item item;
}
//? diag ambiguous-import field
//? diag ambiguous-call method
//? diag unresolved-type type
//? diag exact

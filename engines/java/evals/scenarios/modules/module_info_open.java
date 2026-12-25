//- /src/module-info.java
open module r2.open {
    exports p;
    opens /*@opens_p*/p;
    opens /*@opens_q*/q to java.base;
}
//- /src/p/Q.java
package p;

public class Q {}
//- /src/q/Q.java
package q;

public class Q {}
//? diag illegal-modifiers opens_p
//? diag illegal-modifiers opens_q
//? diag exact

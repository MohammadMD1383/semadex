//- /p/Dep.java
package p;

public class Dep {
    private Dep(String s) {}
    @Deprecated
    public Dep(Object o) {}
}
//- /p/Raw.java
package p;

public class Raw {
    private Raw(java.util.ArrayList<?> list) {}
    public Raw(java.util.List<String> list) {}
}
//- /p/Nn.java
package p;

public class Nn {
    private Nn(String s) {}
    public Nn(@org.jetbrains.annotations.NotNull Object o) {}
}
//- /org/jetbrains/annotations/NotNull.java
package org.jetbrains.annotations;

public @interface NotNull {}
//- /q/Use.java
package q;

import p.*;

class Use {
    @SuppressWarnings("rawtypes")
    void f() {
        new /*@dep*/Dep("x");
        new Raw(/*@raw*/new java.util.ArrayList());
        new Nn(/*@nn*/null);
    }
}
//? diag deprecated dep
//? diag unchecked raw
//? diag nullability-violation nn
//? diag none

//- /p/C.java
package p;

public class C {
    private C(String s) {}
    public /*@c_pub*/C(Object o) {}
    private /*@c_priv*/C(int i) {}

    static C own() {
        return new /*@own*/C(1);
    }
}
//- /p/D.java
package p;

public class D {
    private D(int i) {}
    public /*@d_pub*/D(long l) {}
}
//- /p/V.java
package p;

public class V {
    private V() {}
    public /*@v_pub*/V(int... xs) {}
}
//- /p/P.java
package p;

public class P {
    private P(String s) {}
    protected /*@p_prot*/P(CharSequence cs) {}
    public /*@p_pub*/P(Object o) {}
}
//- /p/Outer.java
package p;

public class Outer {
    public class Inner {
        private Inner(String s) {}
        public /*@inner_pub*/Inner(Object o) {}
    }
}
//- /p/G.java
package p;

public class G {
    public <T> /*@g_obj*/G(Object o) {}
    public <T, U> G(String s) {}
    private G(Integer i) {}
}
//- /q/Use.java
package q;

import p.*;

class Use {
    Object a = new /*@a*/C("x");
    Object b = new /*@b*/D(1);
    Object c = new /*@c*/V();
    Object h = new /*@h*/C(/*@h_arg*/"x");
    Object n = new /*@n*/P("x");
    Object anon = new /*@anon*/P("x") {};
    Object inner = new Outer().new /*@inner*/Inner("x");
    Object explicit = new <String> /*@g*/G(null);
}

class InnerSub extends Outer.Inner {
    InnerSub(Outer o) {
        o./*@qs*/super("x");
    }
}

class Sub extends C {
    Sub() {
        /*@s*/super("x");
    }
}

class PSub extends P {
    PSub() {
        /*@ps*/super("x");
    }

    Object make() {
        return new /*@pn*/P("x");
    }
}
//? def a -> c_pub
//? def b -> d_pub
//? def c -> v_pub
//? def s -> c_pub
//? def own -> c_priv
//? def n -> p_pub
//? def pn -> p_pub
//? def anon -> p_prot
//? def ps -> p_prot
//? def g -> g_obj
//? def inner -> inner_pub
//? def qs -> inner_pub
//? hover h ~ "public C(Object o)"
//? hover s ~ "public C(Object o)"
//? sig h_arg ~ "C(Object o)" active 0
//? diag none

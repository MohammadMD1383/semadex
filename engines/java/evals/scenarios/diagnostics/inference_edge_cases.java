//- /p/C.java
package p;

public class C {
    private /*@c_priv*/C(String s) {}
    public /*@c_pub*/C(Object o) {}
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
//- /p/Prop.java
package p;

public interface Prop<P extends Prop<P>> {}
//- /p/Ent.java
package p;

public interface Ent<T, P extends Prop<P>> {}
//- /p/TI.java
package p;

public class TI<S> {
    public static <S> TI<S> of(Class<S> c) { return null; }
}
//- /p/BEnt.java
package p;

public class BEnt<T, P extends Prop<P>> implements Ent<T, P> {
    public BEnt(TI<T> t) {}
}
//- /p/Person.java
package p;

public class Person {
    public String name;
}
//- /p/Inst.java
package p;

public interface Inst {
    <T, E extends Ent<? extends T, P>, P extends Prop<P>> T create(E e);
}
//- /q/Use.java
package q;

import p.*;

class Use {
    Object a = new /*@a*/C("x");
    Object b = new /*@b*/D(1);
    Object c = new /*@c*/V();
    String f(Inst i) {
        var /*@e*/e = new BEnt<>(TI.of(Person.class));
        var /*@r*/r = i.create(e);
        String s = /*@bad*/e;
        return r.name;
    }
}

class Sub extends C {
    Sub() {
        /*@s*/super("x");
    }
}
//? hover a ~ "public C(Object o)"
//? hover b ~ "public D(long l)"
//? hover c ~ "public V(int... xs)"
//? hover s ~ "public C(Object o)"
//? hover e ~ "BEnt<Person, ?>"
//? hover r ~ "Person"
//? diag type-mismatch bad

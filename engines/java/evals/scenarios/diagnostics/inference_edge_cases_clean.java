//- /p/C.java
package p;

public class C {
    private C(String s) {}
    public C(Object o) {}
}
//- /p/D.java
package p;

public class D {
    private D(int i) {}
    public D(long l) {}
}
//- /p/V.java
package p;

public class V {
    private V() {}
    public V(int... xs) {}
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
//- /p/Maker.java
package p;

public class Maker {
    public static <P extends Prop<P>> P make() { return null; }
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
    Object a = new C("x");
    Object b = new D(1);
    Object c = new V();
    String f(Inst i) {
        var e = new BEnt<>(TI.of(Person.class));
        var r = i.create(e);
        var p = Maker.make();
        Prop<?> q = p;
        return r.name;
    }
}

class Sub extends C {
    Sub() {
        super("x");
    }
}
//? diag none

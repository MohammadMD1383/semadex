//- /p/Lib.java
package p;

import java.io.Serializable;
import java.util.function.Consumer;
import java.util.function.Function;
import java.util.function.Supplier;

public class Lib {
    public interface SerializedFunction<T, R> extends Function<T, R>, Serializable {}

    public interface Func1<P, R> extends Serializable {
        R call(P p);
    }

    public interface Thrower<E extends Exception> {
        void run() throws E;
    }

    public interface F<X> {
        X apply(X x);
    }

    public interface G extends F<String> {}

    public static class Chain<T> {
        public <V> Chain<T> set(SerializedFunction<T, V> field, V value) { return this; }
        public <V> Chain<T> eq(Function<T, V> field, V value) { return this; }
    }

    public static <T> Chain<T> table(Class<T> c) { return new Chain<>(); }

    @SafeVarargs
    public static <P, R> void ignore(Func1<P, R>... funcs) {}

    public static <V> V pick(Supplier<V> first, V second) { return second; }

    public static <T extends Consumer<String>> T checked(T t) { return t; }

    public static <T> T mix(Supplier<T> a, T b) { return b; }

    public static G g() { return null; }

    public static <E extends Exception> void run2(Thrower<E> t, E e) throws E {}
}
//- /p/Use.java
package p;

import java.io.IOException;
import java.sql.SQLException;
import java.util.function.Consumer;

public class Use {
    static class VehAssetUpdate {
        public String getBusinessStatus() { return null; }
        public Integer getCount() { return 0; }
    }

    static class Person {
        Integer getAge() { return 1; }
        String getName() { return ""; }
        Long getId() { return 1L; }
    }

    static void io() throws IOException {}

    static void hit(String x) {}

    void chains() {
        Lib.table(VehAssetUpdate.class)
            .set(VehAssetUpdate::getBusinessStatus, 2)
            .set(VehAssetUpdate::getCount, "x")
            .eq(VehAssetUpdate::getBusinessStatus, 2)
            .set(VehAssetUpdate::getCount, 2)
            .set(v -> v.getBusinessStatus(), 2);
        Lib.ignore(Person::getAge, Person::getName);
        Lib.ignore(Person::getAge, Person::getName, Person::getId);
        Lib.ignore(Person::getAge, Person::getId);
        Object o = Lib.pick(Person::new, "x").toString();
    }

    @SuppressWarnings("rawtypes")
    Consumer c = Lib.checked(x -> { String s = x; });

    @SuppressWarnings("rawtypes")
    Lib.F a = Lib.mix(() -> Lib.g(), x -> { hit(x); return x; });

    static void thrown() throws Exception {
        try {
            Lib.run2(Use::io, new SQLException());
        } catch (IOException e) {
        }
        try {
            Lib.run2(Use::io, new IOException());
        } catch (IOException e) {
        }
        try {
            Lib.run2(() -> io(), new SQLException());
        } catch (IOException e) {
        }
    }
}
//? diag none

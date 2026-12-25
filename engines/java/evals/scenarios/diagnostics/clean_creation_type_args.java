import java.util.ArrayList;
import java.util.Comparator;
import java.lang.annotation.ElementType;
import java.lang.annotation.Target;
import java.util.List;
import java.util.Map;
import java.util.function.Supplier;

class T {}

class CleanCreationTypeArgs<E> {
    static class Box<U> {
        Box() {}

        <Z> Box(Z seed) {}
    }

    class Inner<V> {}

    Object unbounded = new List<?>[3];
    Object unboundedPair = new Map.Entry<?, ?>[3];
    Object extendsObject = new List<? extends Object>[3];
    Object raw = new List[3];
    Object primitive = new int[3][];
    Object withInitializer = new List<?>[] {};
    Object outerWildcard = new CleanCreationTypeArgs<?>[1];
    Object topLevelT = new T[2];
    Object explicitArgs = new <String> Box<Integer>("seed");
    Object diamond = new Box<>();
    Object diamondArg = new Box<>("seed");
    List<String> library = new ArrayList<>();
    Comparator<String> anonymous = new Comparator<>() {
        @Override
        public int compare(String a, String b) {
            return 0;
        }
    };
    Supplier<Object> inLambda = () -> new Object[1];

    Inner<String> qualified(CleanCreationTypeArgs<E> outer) {
        return outer.new Inner<>();
    }

    static Object staticLocal() {
        class E {}
        return new E[1];
    }

    <U> Object otherName() {
        return new T[1];
    }

    interface HasT {
        class T {}
    }

    static <T> Object inheritedInLocalRecord() {
        record R() implements HasT {
            Object m() {
                return new T[1];
            }
        }
        return null;
    }

    static <T> Object inheritedInLocalInterface() {
        interface I extends HasT {
            default Object m() {
                return new T[1];
            }
        }
        return null;
    }

    Object annotatedWildcard() {
        return new List<@Use ?>[1];
    }

    Object commentedWildcard = new List</* any */ ?>[1];

    static <M> Object localShadowsMethodTypeParam() {
        class M {}
        return new M[1];
    }

    static class Plain {}

    static class Base {
        static class Plain<P> {}

        static class E {}
    }

    // 继承来的成员类型比外层类的成员类型、类型参数近
    static class Sub extends Base {
        Object inherited = new Plain<>();
        Object inheritedOverTypeParam = new E[1];
    }

    interface Holder {
        class Plain<P> {}
    }

    Object inAnonymous = new Holder() {
        Object inherited = new Plain<>();
    };

    void localShadows() {
        class Plain<P> {}
        Object local = new Plain<>();
    }

    // 成员类型在类体里遮蔽类的类型参数
    static class Shadowed<T> {
        static class T {}

        Object member = new T[1];
    }

    enum Kind {
        ONE {
            Object constantBody = new Plain<>();
        };

        static class Plain<P> {}
    }
}

@Target(ElementType.TYPE_USE)
@interface Use {}
//? diag none

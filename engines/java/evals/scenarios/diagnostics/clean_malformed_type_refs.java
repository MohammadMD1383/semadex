import java.io.Serializable;
import java.util.List;
import java.util.Map;
import java.util.function.IntFunction;

class TopOuter<S> {
    static class Nested<U> {}

    class Plain {}

    interface Member<U> {}

    class Inner<U> {}
}

class CleanMalformedTypeRefs<A extends Runnable, B extends A> {
    static class MemberHolder {
        static class M<X> {}
    }

    <M> void inheritedInLocalClass() {
        class L extends MemberHolder {
            M<String> field;

            <V extends M & Runnable> void bound() {}
        }
        Object anonymous = new MemberHolder() {
            M<String> field;
        };
    }

    Object topStatic = (TopOuter.Nested<?>) null;
    Object topPlain = (TopOuter<?>.Plain) null;
    Object topMember = (TopOuter.Member<?>) null;
    TopOuter.Inner topRaw;
    TopOuter<String>.Inner<Integer> topFull;

    static class Pair<P, Q extends Runnable & Serializable> {}

    IntFunction<int[]> arrays = int[]::new;

    static class StaticOuter<S> {
        static class Nested<U> {}
    }

    class PlainOuter {
        class Inner<U> {}
    }

    class GenericOuter<S> {
        class Plain {}

        interface Member<U> {}

        class Inner<U> {}
    }

    class Sub extends GenericOuter<String> {}

    Object staticNested = (StaticOuter.Nested<?>) null;
    Object plainOuter = (PlainOuter.Inner<?>) null;
    Object plainInner = (GenericOuter<?>.Plain) null;
    Object memberInterface = (GenericOuter.Member<?>) null;
    Object viaSubclass = (Sub.Inner<?>) null;
    GenericOuter.Inner fullyRaw;
    GenericOuter<String>.Inner<Integer> full;

    <K extends Map<?, ?>> void boundMember(K.Entry<?, ?> entry) {}

    static class MapHolder<K extends Map<?, ?>> {
        K.Entry<?, ?> entry;
    }

    // 类自己的成员类型、继承来的成员类型和局部类在类体里遮蔽类型参数
    static class OwnMember<E> {
        static class E<X> {}

        List<E<String>> list;

        <V extends E<String> & Runnable> void bounded() {}
    }

    static class Base {
        static class F<X> {}
    }

    static class Inherits<F> {
        static class Child extends Base {
            List<F<String>> list;
        }
    }

    static class Local<G> {
        void m() {
            class G<X> {}
            List<G<String>> list = null;
        }
    }
}
//? diag none

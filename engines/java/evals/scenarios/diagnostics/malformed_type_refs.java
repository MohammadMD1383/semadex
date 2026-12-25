import java.util.ArrayList;
import java.util.List;
import java.util.Map;

class Outer<S> {
    class Inner<U> {}
}

class MalformedTypeRefs<A, B, C extends A & /*@sameList*/Runnable> {
    interface Sig {
        void m(int s);
    }

    Sig ctor = /*@primitiveNew*/int::new;
    Object raw = (/*@rawOuter*/Outer.Inner<?>) null;
    Object missing = (/*@missingArgs*/Outer<?>.Inner) null;

    <M> void method(M/*@methodTypeArgs*/<String> value) {}
}

class HeaderTypeArgs<T> extends ArrayList<T/*@headerTypeArgs*/<String>> {}

class SelectFromTypeVar<X> extends ArrayList</*@select*/X.Member> {}

interface SelectInInterface<Y> extends List</*@selectInterface*/Y.Member> {}

class BoundedSelect<T extends Map<?, ?>> extends ArrayList</*@boundedSelect*/T.Entry<?, ?>> {}
//? diag type-mismatch sameList
//? diag type-mismatch primitiveNew
//? diag type-mismatch rawOuter
//? diag type-mismatch missingArgs
//? diag type-mismatch methodTypeArgs
//? diag type-mismatch headerTypeArgs
//? diag type-mismatch select
//? diag type-mismatch selectInterface
//? diag type-mismatch boundedSelect
//? diag only type-mismatch
//? diag exact

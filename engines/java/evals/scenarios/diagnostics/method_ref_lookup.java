import java.util.function.Supplier;

class Lookups<X> {
    interface Sam {
        void m(Integer u);
    }

    interface Self {
        void m(Lookups<String> l);
    }

    static class Foo<T> {}

    static void helper() {}

    void instance(Integer i) {}

    static void staticOnly() {}

    void boundStatic() {
        Runnable bound = /*@bound*/this::staticOnly;
    }
    Self unboundStatic = /*@unboundStatic*/Lookups::staticOnly;
    Runnable typeArgs = /*@typeArgs*/Lookups<String>::helper;
    Supplier<Lookups.Foo<String>> rawCtor = /*@rawCtor*/Lookups.Foo::<Number>new;
    Supplier<String> noReceiver = /*@noReceiver*/Object::toString;

    static void inStatic() {
        Sam unboundInstance = /*@unboundInstance*/Lookups::instance;
    }
}
//? diag type-mismatch bound
//? diag type-mismatch unboundStatic
//? diag type-mismatch typeArgs
//? diag type-mismatch rawCtor
//? diag type-mismatch noReceiver
//? diag type-mismatch unboundInstance
//? diag only type-mismatch
//? diag exact

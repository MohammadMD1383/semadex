class TypeVarBoundCalls {
    interface Keyed<K> {
        K key();

        void set(K key);
    }

    static <T extends Number> void number(T t) {
        t./*@missing*/nope();
        t./*@bad_arity*/intValue(1);
        t.intValue();
        t.doubleValue();
    }

    static <T extends Keyed<String>> void keyed(T t, String s) {
        t.set(s);
        String k = t.key();
        t./*@generic_missing*/nope();
        System.out.println(k);
    }
}
//? diag unresolved-method missing
//? diag argument-mismatch bad_arity
//? diag unresolved-method generic_missing
//? diag exact

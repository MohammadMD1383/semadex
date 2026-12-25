class EscapedOuter<S> {
    class Inner<U> {}
}

class EscapedTypeRefs {
    interface Sig {
        void m(int s);
    }

    // \u005c\\\u000a Sig ctor = int::new;
    // \u005c\\\u000a Object raw = (EscapedOuter.Inner<?>) null;
}
//? diag none

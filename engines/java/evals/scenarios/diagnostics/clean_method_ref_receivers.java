import java.util.function.Consumer;

class Base<T> {
    void inherited() {}

    static class N {
        void m() {}
        static void s() {}
    }
}

class Outer {
    static class N {}

    class Inner {
        class N {
            void m() {}
        }

        Consumer<N> inner = N::m;
    }
}

interface Left {
    class N {
        static void s() {}
    }
}

class Right {
    private static class N {}
}

class CleanReceivers<T extends Right & Left> extends Outer {
    Object diamond = new Base<>() {
        Consumer<N> ref = N::m;
        Runnable stat = N::s;
    };

    Object named = new Base<Object>() {
        Consumer<N> ref = N::m;
    };

    Runnable qualified = Left.N::s;
    Runnable viaTypeVariable = T.N::s;

    void locals() {
        class N {
            void m() {}
        }
        Consumer<N> local = N::m;
        Runnable anon = new Runnable() {
            public void run() {}

            Runnable self = this::run;
        };
    }

    static class Target {
        void m() {}
    }

    static class Holder {
        static class N {}

        static Target N = new Target();
    }

    static class Shadowed {
        static class N {}

        static Target N = new Target();

        Runnable simple = N::m;
    }

    Runnable qualifiedField = Holder.N::m;

    Object diamondThis = new Base<>() {
        Runnable fromObject = this::toString;
        Runnable fromBase = this::inherited;
    };
}
//? diag none

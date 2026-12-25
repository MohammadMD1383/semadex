class Main {
    void local() {
        final int f;
        f = 1;
        /*@local_twice*/f = 2;
    }

    void branch(boolean b) {
        final int f;
        if (b) {
            f = 1;
        } else {
            f = 2;
        }
        System.out.println(f);
    }

    static class CtorField {
        final int f;

        CtorField() {
            f = 1;
            /*@ctor_twice*/f = 2;
        }
    }

    static class InitThenCtor {
        final int f;

        InitThenCtor() {
            /*@init_then_ctor*/f = 1;
        }

        {
            f = 2;
        }
    }

    static class TwoInitializers {
        final int f;

        {
            f = 1;
        }

        {
            /*@second_initializer*/f = 2;
        }
    }

    static class FieldInitializerThenCtor {
        final int f;
        int x = (f = 1);

        FieldInitializerThenCtor() {
            /*@field_init_then_ctor*/f = 2;
        }
    }

    static class StaticTwice {
        static final int S;

        static {
            S = 1;
            /*@static_twice*/S = 2;
        }
    }
}
//? diag assign-to-final local_twice
//? diag assign-to-final ctor_twice
//? diag assign-to-final init_then_ctor
//? diag assign-to-final second_initializer
//? diag assign-to-final field_init_then_ctor
//? diag assign-to-final static_twice
//? diag exact

class Main {
    int falseThen() {
        int x;
        if (false) x = 1;
        return /*@false_then*/x;
    }

    int trueElse() {
        int x;
        if (true) {
        } else {
            x = 1;
        }
        return /*@true_else*/x;
    }

    int finalLocal() {
        final int x;
        if (false) x = 1;
        return /*@final_local*/x;
    }

    static class CtorField {
        final int f;

        CtorField() {
            if (false) f = 1;
        /*@ctor_field*/}
    }

    static class StaticField {
        static final int /*@static_field*/S;

        static {
            if (false) S = 1;
        }
    }
}
//? diag uninitialized-variable false_then
//? diag uninitialized-variable true_else
//? diag uninitialized-variable final_local
//? diag uninitialized-final-field ctor_field
//? diag uninitialized-final-field static_field
//? diag exact

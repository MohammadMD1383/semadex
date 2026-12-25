class Main {
    void statement(int n) {
        int x;
        switch (n) {
            case 1: x = 1; break;
            case 2: break;
            default: x = 2;
        }
        int y = /*@statement*/x;
    }

    void expression(int n) {
        int x;
        int r = switch (n) {
            case 1 -> { x = 1; yield 0; }
            default -> 0;
        };
        int y = /*@expression*/x;
    }

    void arrowStatement(int n) {
        int x;
        switch (n) {
            case 1 -> x = 1;
            default -> { }
        }
        int y = /*@arrow*/x;
    }

    void missingDefault(int n) {
        int x;
        switch (n) {
            case 1: x = 1; break;
        }
        int y = /*@missing_default*/x;
    }

    void blankFinal(int n) {
        final int f;
        switch (n) {
            case 1: f = 1; break;
            case 2: break;
            default: f = 2;
        }
        System.out.println(/*@blank_final*/f);
    }

    void blankFinalTwice(int n) {
        final int f;
        switch (n) {
            case 1: f = 1; break;
            case 2: break;
            default: f = 2;
        }
        /*@twice*/f = 3;
    }

    void labeledMissing(int n) {
        int x;
        label: switch (n) { case 1: x = 1; break label; default: break; }
        int y = /*@labeled*/x;
    }

    int colonYield(int n) {
        int x;
        int r = switch (n) { case 1: x = 1; case 2: yield 2; default: x = 3; yield 3; };
        return /*@colon_yield*/x + r;
    }

    void emptyDefault(int n) {
        int x;
        switch (n) { default: }
        int y = /*@empty_default*/x;
    }

    void arrowBreak(int n) {
        int x;
        switch (n) { case 1 -> { x = 1; break; } default -> { } }
        int y = /*@arrow_break*/x;
    }

    static class Ctor {
        final int f;

        Ctor(int n) {
            switch (n) {
                case 1: f = 1; break;
                case 2: break;
                default: f = 2;
            }
        }/*@ctor*/
    }
}
//? diag uninitialized-variable statement
//? diag uninitialized-variable expression
//? diag uninitialized-variable arrow
//? diag uninitialized-variable missing_default
//? diag uninitialized-variable blank_final
//? diag uninitialized-variable labeled
//? diag uninitialized-variable colon_yield
//? diag uninitialized-variable empty_default
//? diag uninitialized-variable arrow_break
//? diag assign-to-final twice
//? diag uninitialized-final-field ctor
//? diag exact

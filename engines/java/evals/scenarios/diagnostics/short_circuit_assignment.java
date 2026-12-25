class Main {
    static boolean flag = true;

    int orRight() {
        int x;
        if (flag || (x = 1) > 0) { }
        return /*@or_right*/x;
    }

    int andRight() {
        int x;
        if (flag && (x = 1) > 0) { }
        return /*@and_right*/x;
    }

    int conditionalThen() {
        int x;
        int y = flag ? (x = 1) : 2;
        return /*@conditional_then*/x + y;
    }

    int conditionalElse() {
        int x;
        int y = flag ? 2 : (x = 1);
        return /*@conditional_else*/x + y;
    }

    int leftOfOr() {
        int x;
        if ((x = 1) > 0 || flag) { }
        return x;
    }

    int leftOfAnd() {
        int x;
        if ((x = 1) > 0 && flag) { }
        return x;
    }

    int bothBranches() {
        int x;
        int y = flag ? (x = 1) : (x = 2);
        return x + y;
    }

    int conditionBranches() {
        int x;
        if (flag && (x = 1) > 0) {
            return x;
        }
        int y;
        if (flag || (y = 1) > 0) {
        } else {
            return y;
        }
        return 0;
    }

    static class BlankFinal {
        final int f;

        BlankFinal(boolean b) {
            if (b || (f = 1) > 0) { }
        /*@blank_final*/}
    }

    static class BlankFinalTwice {
        final int f;

        BlankFinalTwice(boolean b) {
            if (b || (f = 1) > 0) { }
            /*@blank_final_twice*/f = 2;
        }
    }
}
//? diag uninitialized-variable or_right
//? diag uninitialized-variable and_right
//? diag uninitialized-variable conditional_then
//? diag uninitialized-variable conditional_else
//? diag uninitialized-final-field blank_final
//? diag assign-to-final blank_final_twice
//? diag exact

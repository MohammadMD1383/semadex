class Main {
    static final boolean FLAG = true;
    static final boolean OFF = false;

    int literalTrue() {
        int x;
        if (true) x = 1;
        return x;
    }

    int literalTrueWithElse() {
        int x;
        if (true) {
            x = 1;
        } else {
        }
        return x;
    }

    int literalFalseWithElse() {
        int x;
        if (false) {
        } else {
            x = 1;
        }
        return x;
    }

    int literalFalseBothAssign() {
        int x;
        if (false) {
            x = 2;
        } else {
            x = 1;
        }
        return x;
    }

    int finalLocal() {
        final int x;
        if (true) x = 1;
        return x;
    }

    int constantField() {
        int x;
        if (FLAG) x = 1;
        return x;
    }

    int constantFieldElse() {
        int x;
        if (OFF) {
        } else {
            x = 1;
        }
        return x;
    }

    int negatedConstant() {
        int x;
        if (!OFF) x = 1;
        return x;
    }

    int conjunctionConstant() {
        int x;
        if (FLAG && true) x = 1;
        return x;
    }

    int constantEquality() {
        int x;
        if (1 == 1) x = 1;
        return x;
    }

    int unknownCondition(boolean b) {
        int x;
        if (b) x = 1; else x = 2;
        return x;
    }

    static class CtorField {
        final int f;

        CtorField() {
            if (true) f = 1;
        }
    }

    static class CtorFieldElse {
        final int f;

        CtorFieldElse() {
            if (false) {
            } else {
                f = 1;
            }
        }
    }

    static class StaticField {
        static final int S;

        static {
            if (true) S = 1;
        }
    }

    static class StaticFieldElse {
        static final int S;

        static {
            if (false) {
            } else {
                S = 1;
            }
        }
    }
}
//? diag none

class Main {
    static class E1 extends Exception {}
    static class E2 extends E1 {}
    static class U1 extends RuntimeException {}
    static class U2 extends U1 {}

    void thrower() throws E1 {}
    void uncheckedThrower() throws U1 {}

    void repro() {
        try {
            thrower();
        } catch (Exception e) {
            System.out.println(e);
        } catch (/*@repro*/E1 e2) {
            System.out.println(e2);
        }
    }

    void uncheckedAfterException() {
        try {
            System.out.println();
        } catch (Exception e) {
            System.out.println(e);
        } catch (/*@uncheckedSuper*/RuntimeException e2) {
            System.out.println(e2);
        }
    }

    void uncheckedAfterUnchecked() {
        try {
            System.out.println();
        } catch (RuntimeException e) {
            System.out.println(e);
        } catch (/*@uncheckedSub*/IllegalStateException e2) {
            System.out.println(e2);
        }
    }

    void multiCatch() {
        try {
            thrower();
            uncheckedThrower();
        } catch (E1 | U1 e) {
            System.out.println(e);
        } catch (/*@multiSub*/E2 e2) {
            System.out.println(e2);
        }
    }

    void multiCatchAlternative() {
        try {
            thrower();
            uncheckedThrower();
        } catch (E1 e) {
            System.out.println(e);
        } catch (/*@multiAlt*/E2 | U2 e2) {
            System.out.println(e2);
        }
    }
}
//? diag unreachable-catch repro
//? diag unreachable-catch uncheckedSuper
//? diag unreachable-catch uncheckedSub
//? diag unreachable-catch multiSub
//? diag unreachable-catch multiAlt
//? diag exact

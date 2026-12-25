class Main {
    static class E1 extends Exception {}
    static class E2 extends E1 {}
    static class U1 extends RuntimeException {}
    static class U2 extends U1 {}

    void thrower() throws E1 {}
    void thrower2() throws E2 {}
    void io() throws java.io.IOException {}

    void specificThenGeneral() {
        try {
            thrower();
        } catch (E2 e) {
            System.out.println(e);
        } catch (E1 e) {
            System.out.println(e);
        } catch (Exception e) {
            System.out.println(e);
        }
    }

    void uncheckedSpecificThenGeneral() {
        try {
            System.out.println();
        } catch (U2 e) {
            System.out.println(e);
        } catch (RuntimeException e) {
            System.out.println(e);
        } catch (Exception e) {
            System.out.println(e);
        }
    }

    void disjoint() {
        try {
            thrower2();
            io();
        } catch (E2 e) {
            System.out.println(e);
        } catch (U1 e) {
            System.out.println(e);
        } catch (java.io.IOException e) {
            System.out.println(e);
        }
    }

    void multiCatchNotSubsumed() {
        try {
            thrower();
            io();
        } catch (E1 | U1 e) {
            System.out.println(e);
        } catch (java.io.IOException e) {
            System.out.println(e);
        }
    }
}
//? diag none

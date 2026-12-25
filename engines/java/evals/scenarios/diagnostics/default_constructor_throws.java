class E1 extends Exception {}

class B {
    B() throws E1 {}
}

class D extends B {}

class C extends B {}

class Deep extends C {}

class Explicit extends B {
    Explicit() throws E1 {}
}

class Use {
    void unhandled() {
        new /*@d*/D();
        new /*@deep*/Deep();
    }

    void caught() {
        try {
            new D();
        } catch (E1 e) {
        }
    }

    void declared() throws E1 {
        new D();
    }

    void explicit() {
        new /*@explicit*/Explicit();
    }
}
//? diag unhandled-exception d
//? diag unhandled-exception deep
//? diag unhandled-exception explicit
//? diag exact

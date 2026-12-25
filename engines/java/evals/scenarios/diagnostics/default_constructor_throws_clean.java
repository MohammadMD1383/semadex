class E1 extends Exception {}

class B {
    B() throws E1 {}
}

class D extends B {
    D() throws E1 {}
}

class Plain {}

class Sub extends Plain {}

class Use {
    void caught() {
        try {
            new D();
        } catch (E1 e) {
        }
    }

    void declared() throws E1 {
        new D();
    }

    void plain() {
        new Sub();
    }
}
//? diag none

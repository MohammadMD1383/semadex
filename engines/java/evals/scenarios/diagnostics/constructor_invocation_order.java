class A {
    A(int x) {}

    A() {
        super();
        /*@after_super*/this(1);
    }
}

class B {
    B(int x) {}

    B() {
        this(1);
        /*@after_this*/super();
    }
}

class C {
    C() {
        super();
        /*@second_super*/super();
    }
}
//? diag redundant-constructor-call after_super
//? diag redundant-constructor-call after_this
//? diag redundant-constructor-call second_super
//? diag only redundant-constructor-call
//? diag exact

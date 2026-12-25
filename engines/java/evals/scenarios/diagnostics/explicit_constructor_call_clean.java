//? level 25
//? diag none
class DirectThis {
    DirectThis() { this(1); }
    DirectThis(int x) {}
}

class DirectSuper {
    DirectSuper() { super(); }
}

class AfterStatement {
    AfterStatement() {
        int n = 1;
        super();
    }
}

class LocalCtor {
    void f() {
        class Local {
            Local() { this(1); }
            Local(int x) {}
        }
        new Local();
    }
}

class AnonInCtor {
    AnonInCtor() {
        super();
        Object o = new Object() {
            void g() {}
        };
    }
}

class LocalInCtor {
    LocalInCtor() {
        super();
        class Local {
            Local() { this(1); }
            Local(int x) {}
        }
        new Local();
    }
}

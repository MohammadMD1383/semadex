class Main {
    static final boolean FLAG = false;

    void whileFalse() {
        while (false) {
            /*@while_false*/g();
        }
    }

    void forFalse() {
        for (; false; ) {
            /*@for_false*/g();
        }
    }

    void whileField() {
        while (FLAG) {
            /*@while_field*/g();
        }
    }

    void forField() {
        for (; FLAG; ) {
            /*@for_field*/g();
        }
    }

    void whileEqual() {
        while (1 == 2) {
            /*@while_equal*/g();
        }
    }

    void g() {}
}
//? diag unreachable-code while_false
//? diag unreachable-code for_false
//? diag unreachable-code while_field
//? diag unreachable-code for_field
//? diag unreachable-code while_equal
//? diag exact

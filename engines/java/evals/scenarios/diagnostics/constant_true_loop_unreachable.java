class Main {
    static final boolean FLAG = true;

    int afterField() {
        while (FLAG) {
        }
        /*@after_field*/return 1;
    }

    int afterEqual() {
        while (1 == 1) {
        }
        /*@after_equal*/return 1;
    }

    int afterFor() {
        for (; FLAG; ) {
        }
        /*@after_for*/return 1;
    }

    int afterDoWhile() {
        do {
        } while (FLAG);
        /*@after_do*/return 1;
    }
}
//? diag unreachable-code after_field
//? diag unreachable-code after_equal
//? diag unreachable-code after_for
//? diag unreachable-code after_do
//? diag exact

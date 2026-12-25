class Main {
    void defaultFirst(Integer i) {
        switch (i) {
            case 1, /*@after*/default -> {}
        }
    }

    void caseDefault(Object o) {
        switch (o) {
            case /*@first*/default: break;
        }
    }

    void guardOnConstant(int i, boolean b) {
        switch (i) {
            case 0 /*@constant*/when b -> {}
            default -> {}
        }
    }

    void guardAfterNull(Object o, boolean b) {
        switch (o) {
            case null /*@null*/when b -> {}
            default -> {}
        }
    }
}
//? diag invalid-case-label after
//? diag invalid-case-label first
//? diag invalid-case-label constant
//? diag invalid-case-label null
//? diag exact

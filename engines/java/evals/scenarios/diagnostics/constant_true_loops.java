class Main {
    static final boolean FLAG = true;

    int whileField() {
        while (FLAG) {
        }
    }

    int whileEqual() {
        while (1 == 1) {
        }
    }

    int forField() {
        for (; FLAG; ) {
        }
    }

    int doWhileField() {
        do {
        } while (FLAG);
    }

    int whileNotFalse() {
        while (!false) {
        }
    }

    int whileAnd() {
        while (FLAG && true) {
        }
    }

    int whileEqualField() {
        while (FLAG == true) {
        }
    }

    int whileNotEqualField() {
        while (FLAG != false) {
        }
    }

    int assignedAfterLoopWithBreak(boolean c) {
        int x;
        while (FLAG) {
            x = 1;
            if (c) {
                break;
            }
        }
        return x;
    }

    // 非恒定条件：循环之后的语句可达，方法也能正常结束
    void control(boolean c) {
        while (c) {
        }
        System.out.println();
    }

    int controlReturn(boolean c) {
        while (c) {
            if (c) {
                return 1;
            }
        }
        return 0;
    }
}
//? diag none

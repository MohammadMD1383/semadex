class Main {
    static boolean flag = true;
    static int n;

    void whileTrue() {
        int x;
        while (true) {
            if (flag) {
                break;
            }
            x = 1;
        }
        int y = /*@while_true*/x;
        System.out.println(y);
    }

    void doWhileTrue() {
        int x;
        do {
            if (flag) {
                break;
            }
            x = 1;
        } while (true);
        int y = /*@do_while_true*/x;
        System.out.println(y);
    }

    void forEver() {
        int x;
        for (;;) {
            if (flag) {
                break;
            }
            x = 1;
        }
        int y = /*@for_ever*/x;
        System.out.println(y);
    }

    void whileFlag() {
        int x;
        while (flag) {
            x = 1;
            break;
        }
        int y = /*@while_flag*/x;
        System.out.println(y);
    }

    void doContinueSkips() {
        int x;
        do {
            if (flag) {
                continue;
            }
            x = 1;
        } while (flag);
        int y = /*@do_continue*/x;
        System.out.println(y);
    }

    static class CtorField {
        final int f;

        CtorField(boolean c) {
            while (true) {
                if (c) {
                    break;
                }
                f = 1;
                break;
            }
        /*@ctor_field*/}
    }

    void repeated(boolean c) {
        final int f;
        while (true) {
            if (c) {
                f = 1;
                break;
            }
            break;
        }
        /*@repeated*/f = 2;
    }
}
//? diag uninitialized-variable while_true
//? diag uninitialized-variable do_while_true
//? diag uninitialized-variable for_ever
//? diag uninitialized-variable while_flag
//? diag uninitialized-variable do_continue
//? diag uninitialized-final-field ctor_field
//? diag assign-to-final repeated
//? diag exact

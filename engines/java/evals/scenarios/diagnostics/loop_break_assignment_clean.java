class Main {
    static boolean flag = true;
    static int n;

    void cleanWhile() {
        int x;
        while (true) {
            x = 1;
            break;
        }
        System.out.println(x);
    }

    void cleanLabeled() {
        int x;
        lbl:
        while (true) {
            x = 1;
            if (flag) {
                break lbl;
            }
        }
        System.out.println(x);
    }

    void cleanDoContinue() {
        int x;
        do {
            x = 1;
            if (flag) {
                continue;
            }
        } while (flag);
        System.out.println(x);
    }

    void cleanSwitchBreak() {
        int x;
        while (true) {
            switch (n) {
                case 1:
                    break;
                default:
                    break;
            }
            x = 1;
            break;
        }
        System.out.println(x);
    }

    static class CleanCtor {
        final int f;

        CleanCtor() {
            while (true) {
                f = 1;
                break;
            }
        }
    }
}
//? diag none

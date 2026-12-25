class Main {
    enum Color { RED, GREEN }

    int statement(int n) {
        int x;
        switch (n) { case 1: x = 1; break; default: x = 2; }
        return x;
    }

    int expression(int n) {
        int x;
        int r = switch (n) { case 1 -> { x = 1; yield 0; } default -> { x = 2; yield 1; } };
        return x + r;
    }

    int exhaustiveEnum(Color c) {
        int x;
        int r = switch (c) { case RED -> { x = 1; yield 0; } case GREEN -> { x = 2; yield 1; } };
        return x + r;
    }

    int fallthrough(int n) {
        int x;
        switch (n) { case 1: case 2: x = 1; break; default: x = 2; }
        return x;
    }

    int fallthroughIntoDefault(int n) {
        int x;
        switch (n) { case 1: x = 1; default: x = 2; }
        return x;
    }

    int exhaustivePattern(Object o) {
        int x;
        switch (o) { case String s: x = 1; break; case Object ob: x = 2; }
        return x;
    }

    int labeled(int n) {
        int x;
        label: switch (n) { case 1: x = 1; break label; default: x = 2; break; }
        return x;
    }

    int nested(int n, int m) {
        int x;
        switch (n) {
            case 1:
                switch (m) { case 1: x = 1; break; default: x = 2; }
                break;
            default:
                x = 3;
        }
        return x;
    }

    int returnsDefault(int n) {
        int x;
        switch (n) { case 1: x = 1; return x; default: x = 2; }
        return x;
    }

    int throwArm(int n) {
        int x;
        int r = switch (n) { case 1 -> { x = 1; yield 0; } default -> throw new RuntimeException(); };
        return x + r;
    }

    int arrowBreak(int n) {
        int x;
        switch (n) { case 1 -> { x = 1; break; } default -> x = 2; }
        return x;
    }

    void blankFinalNoPathAssigns(int n) {
        final int f;
        switch (n) { case 1: break; default: break; }
        f = 1;
        System.out.println(f);
    }

    static class Ctor {
        final int f;

        Ctor(int n) {
            switch (n) { case 1: f = 1; break; default: f = 2; }
        }
    }
}
//? diag none

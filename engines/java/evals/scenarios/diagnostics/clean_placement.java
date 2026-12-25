class Main {
    int[] sized = new int[3];
    int[][] partly = new int[3][];
    int[] initialized = new int[] {1, 2};
    int[][] nested = new int[][] {{1}, {2, 3}};
    int[] shorthand = {1, 2};
    int cStyle[] = {1};
    int[] cStyleMore[] = {{1}};
    @interface Member {
        int[] values() default {1};
    }

    class Inner {
        @interface InInner {
        }
    }

    static {
    }

    {
    }

    void statements(boolean b, int[] values) {
        if (b) {
            int x = 0;
            class InBlock {
            }
        }
        for (int i = 0, j = 1; i < j; i++) {
        }
        for (int v : values) {
        }
        label:
        for (int v : values) {
            continue label;
        }
        switch (values.length) {
            case 0:
                int y = 0;
                break;
            default:
        }
        var list = new int[] {1};
        do {
        } while (b);
    }
}

interface Shape {
    int[] SIDES = {3, 4};
}

record Point(int x) {
    static {
    }
}
//? diag none

import java.util.function.IntUnaryOperator;

class Main {
    int a = this.b;
    int b;
    int c = Main.this.d;
    int d;
    {
        e = 5;
        (e) = 6;
    }
    int e;
    int f = g = 1;
    int g;
    int self = this.self;
    int selfAssigned = selfAssigned = 1;
    int instanceFromStatic = later;
    static int later = 1;
    static int qualified = Main.afterQualified;
    static int afterQualified;
    {
        int shadow = 1;
        System.out.println(shadow);
    }
    IntUnaryOperator op = shadow -> shadow + 1;
    int shadow;
    Object anonymous = new Object() {
        int k = after;

        int m() {
            return after;
        }
    };
    int after;

    class Inner {
        int x = outerLater;
    }

    static class Nested {
        static int y = outerStatic;
    }

    int outerLater;
    static int outerStatic;

    int method() {
        return methodLater;
    }

    int methodLater;

    enum Color {
        RED,
        GREEN {
            int pick() {
                return counter + RED.ordinal();
            }
        };

        static int counter;
        static final int LIMIT = 3;
        static final String NAME = "color";
        int limit = LIMIT;
        String name = NAME;

        Color() {
            int local = LIMIT;
            Object o = new Object() {
                int seen = counter;
            };
        }

        static {
            counter = values().length;
        }

        int pick() {
            return counter;
        }

        static Color of(Color c) {
            switch (c) {
                case RED:
                    return GREEN;
                default:
                    return RED;
            }
        }
    }

    enum Shape {
        SQUARE,
        CIRCLE;

        Shape() {
            Object me = this;
            switch (this) {
                default:
                    break;
            }
        }
    }

    static class TypeNames {
        Class<?> literal = String.class;
        java.util.function.Supplier<StringBuilder> factory = StringBuilder::new;
        Object self = TypeNames.this;
        int String;
        int StringBuilder;
        int TypeNames;
    }

    enum Kind {
        A;

        Object self = Kind.this;
        Class<?> nested = Kind.Inner.class;

        static class Inner {}

        static int Inner;
    }

    enum Lane {
        NARROW(8),
        WIDE(64);

        Lane(int size) {
            this.size = size;
            this.log2 = Integer.numberOfTrailingZeros(size);
            assert size == (1 << log2);
        }

        final int size;
        final int log2;
    }

    static class PatternAfterLoop {
        Runnable r = () -> {
            Object o = "";
            for (; !(o instanceof String later); ) {
                o = "";
            }
            System.out.println(later);
        };
        Object later;
    }

    static class LocalShadowsField {
        {
            int width = (width = 1) + width;
            System.out.println(width);
        }

        int width;
    }
}
//? diag none

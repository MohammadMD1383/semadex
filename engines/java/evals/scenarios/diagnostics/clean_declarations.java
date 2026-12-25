import java.util.function.BiFunction;

abstract class Main {
    public static final int CONSTANT = 1;

    abstract void abstractMethod();

    native void nativeMethod();

    abstract static class Nested {
        Nested(String... names) {
        }

        Nested(int count, String... names) {
        }
    }

    Main() {
    }

    <T> Main(T value) {
    }

    void varargs(int count, String... names) {
    }

    BiFunction<Integer, Integer, Integer> sum = (Integer a, Integer b) -> a + b;

    Runnable r = new Runnable() {
        public void run() {
        }
    };

    void locals(final int p) {
        final int x = 1;
        class Local {
            Local() {
            }
        }
        System.out.println(x + p);
    }
}

interface Shape {
    double area();

    default String describe() {
        return "shape";
    }

    static Shape unit() {
        return () -> 1.0;
    }
}

@interface Tag {
    String value() default "";
}

enum Kind {
    A {
        void m() {
        }
    };

    abstract void m();
}

record Point(int x, int y) {
    Point {
    }

    Point(int x) {
        this(x, 0);
    }
}

sealed interface Node permits Leaf {
}

non-sealed class Leaf implements Node {
}
//? diag none

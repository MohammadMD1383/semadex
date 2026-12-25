import java.util.ArrayList;
import java.util.List;
import java.util.function.Function;
import java.util.function.IntSupplier;
import java.util.function.Supplier;

class Main {
    static class Base {
        protected int count;
    }

    interface Limits {
        int MAX = 3;

        void check();
    }

    static class Resource implements AutoCloseable {
        @Override
        public void close() {
        }
    }

    int field;

    void effectivelyFinal() {
        int i = 0;
        Runnable r = () -> System.out.println(i);
        new Object() {
            int j = i;
        };
    }

    void blankAssignedOnce(boolean b) {
        int x;
        if (b) {
            x = 1;
        } else {
            x = 2;
        }
        Runnable r = () -> System.out.println(x);
    }

    void mutatedButNotCaptured() {
        int i = 0;
        i++;
        System.out.println(i);
    }

    void shadowedByOwnField() {
        int n = 0;
        n++;
        new Object() {
            int n = 5;

            void f() {
                n++;
                System.out.println(n);
            }
        };
        class Local {
            int n;

            void g() {
                n = 2;
                Runnable r = () -> System.out.println(n);
            }
        }
    }

    void shadowedByInheritedField() {
        int count = 0;
        count++;
        new Base() {
            void f() {
                count++;
                Runnable r = () -> System.out.println(count);
            }
        };
        int MAX = 0;
        MAX++;
        new Limits() {
            public void check() {
                System.out.println(MAX);
            }
        };
    }

    static class Box<T> {
        protected int size;
    }

    void shadowedInDiamondAnonymousClass() {
        int size = 0;
        size++;
        new Box<String>() {
            void f() {
                size++;
            }
        };
        new Box<>() {
            {
                Runnable r = () -> System.out.println(size);
            }
        };
    }

    void lambdaParameterReassigned() {
        Function<Integer, Integer> f = x -> {
            x++;
            return x;
        };
        Function<Integer, Integer> g = y -> {
            int z = y;
            z += 1;
            return z;
        };
    }

    void methodReference() {
        List<String> list = new ArrayList<>();
        list = new ArrayList<>();
        Supplier<Integer> size = list::size;
    }

    void constructorArgument() {
        int a = 0;
        a++;
        new Thread(String.valueOf(a)) {
        };
    }

    void insideOneLambda() {
        Runnable r = () -> {
            int c = 0;
            c++;
            IntSupplier s = () -> 1;
            System.out.println(c);
        };
    }

    void fieldsAndElements() {
        int[] arr = {0};
        Runnable r = () -> arr[0]++;
        Runnable s = () -> field++;
        Runnable t = () -> this.field = 2;
    }

    void loopVariable(int[] values) {
        for (int v : values) {
            v++;
            System.out.println(v);
        }
        for (int w : values) {
            Supplier<Integer> s = () -> w;
        }
    }

    void catchParameter() {
        try {
            System.out.println();
        } catch (RuntimeException e) {
            Runnable r = () -> System.out.println(e);
        }
    }

    void resource() {
        Resource ac = new Resource();
        try (ac) {
            System.out.println();
        }
        final Resource fixed = new Resource();
        try (fixed) {
            System.out.println();
        }
    }

    void guard(Object o, int limit) {
        switch (o) {
            case String s when s.length() == limit:
                break;
            default:
                break;
        }
    }

    record Names(List<String> names) {
        Names {
            names = List.copyOf(names);
        }
    }

    void switchGroupDeclaration(char c, char[] cs) {
        int i = 0;
        while (i < cs.length) {
            switch (cs[i++]) {
                case '<':
                    String t = "a";
                    Runnable r = () -> System.out.println(t);
                    break;
                case '.':
                    t = "b";
                    System.out.println(t);
                    break;
                default:
                    break;
            }
        }
    }

    void sameNameElsewhere() {
        int k = 0;
        Runnable r = () -> System.out.println(k);
    }

    void sameNameMutated() {
        int k = 0;
        k++;
    }

    void deadAssignment(boolean flag) {
        int x = 1;
        if (false) x++;
        assert true : x++;
        boolean b = false && (x++ > 0);
        Runnable r = () -> System.out.println(x);
    }

    void deadForUpdate() {
        int x = 1;
        for (;; x++) {
            break;
        }
        Runnable r = () -> System.out.println(x);
    }

    void patternAfterFor(Object o) {
        int x = 0;
        x++;
        new Object() {
            int g(Object p) {
                for (; !(p instanceof Integer x); ) {}
                return x;
            }
        };
    }

    static class Shadowing {
        int x;
    }

    void laterLocalClass() {
        int x = 0;
        x++;
        new Shadowing() {
            int g() {
                return x;
            }
        };
        class Shadowing {}
    }

    static class Outer {
        class Member {
            final AutoCloseable x = () -> {};
        }
    }

    <T extends Outer> void typeParameterQualifiedNew(T t) {
        AutoCloseable x = () -> {};
        x = () -> {};
        t.new Member() {
            void g() throws Exception {
                try (x) {}
            }
        };
    }

    void constantCondition(boolean b) {
        int x = 1;
        if (b && false) x++;
        Runnable r = () -> System.out.println(x);
    }

    void typeNameSharedWithLocal() {
        int Main = 1;
        Main++;
        Supplier<Object> s = () -> Main.this;
    }

    void redeclaredInInnerClass(int y) {
        new Object() {
            void g() {
                int y = (y = 2);
            }
        };
        Runnable r = () -> System.out.println(y);
    }

    void literalAndOperand(boolean b, boolean c) {
        int x = 1;
        if (b && 1 > 2) {
            x++;
        }
        Runnable r = () -> System.out.println(x);
    }

    void literalOrOperand(boolean b, boolean c) {
        int x = 1;
        if (b || 1 < 2) {
        } else {
            x++;
        }
        Runnable r = () -> System.out.println(x);
    }

    void literalLeftOperand(boolean b, boolean c) {
        int x = 1;
        if (1 < 2 || b) {
        } else {
            x++;
        }
        Runnable r = () -> System.out.println(x);
    }

    void literalConditionalOperand(boolean b, boolean c) {
        int x = 1;
        int y = (b && 1 > 2) ? x++ : 0;
        Runnable r = () -> System.out.println(x);
    }

    void negatedLiteralOperand(boolean b, boolean c) {
        int x = 1;
        if (b && !(1 < 2)) {
            x++;
        }
        Runnable r = () -> System.out.println(x);
    }

    void nestedLiteralOperand(boolean b, boolean c) {
        int x = 1;
        if (b && (c && 1 > 2)) {
            x++;
        }
        Runnable r = () -> System.out.println(x);
    }

    void literalLoopOperand(boolean b, boolean c) {
        int x = 1;
        while (b && 1 > 2) {
            x++;
        }
        Runnable r = () -> System.out.println(x);
    }

    static void useValue(Object o) {
    }

    static boolean test(Object o) {
        return true;
    }

    // 字段初值里的局部变量不属于方法，javac 不检查它被捕获
    int lambdaInFieldSwitch = switch (hashCode()) {
        default -> {
            int v = 0;
            v++;
            Runnable r = () -> useValue(v);
            r.run();
            yield 1;
        }
    };

    static int anonymousInStaticFieldSwitch = switch (1) {
        default -> {
            int v = 0;
            v++;
            Object o = new Object() {
                public String toString() {
                    return "" + v;
                }
            };
            yield o.hashCode();
        }
    };

    int localClassInFieldSwitch = switch (hashCode()) {
        default -> {
            int v = 0;
            v++;
            class L {
                int g() {
                    return v;
                }
            }
            yield new L().g();
        }
    };

    int guardInFieldSwitch = switch (hashCode()) {
        default -> {
            int v = 0;
            v++;
            Object o = "s";
            yield switch (o) {
                case String s when test(v) -> 1;
                default -> 2;
            };
        }
    };

    Object anonymousFieldSwitch = new Object() {
        int g = switch (hashCode()) {
            default -> {
                int v = 0;
                v++;
                Runnable r = () -> useValue(v);
                r.run();
                yield 1;
            }
        };
    };

    void constantConditionalBranches(boolean b) {
        int x = 0;
        if (b ? 1 > 2 : 1 > 2) x++;
        Runnable r = () -> System.out.println(x);
        int y = 0;
        while (b ? 1 > 2 : 2 > 3) y++;
        Runnable s = () -> System.out.println(y);
        int z = 0;
        if (!(b ? 1 < 2 : 1 < 2)) z++;
        Runnable t = () -> System.out.println(z);
    }

    enum Constant {
        A(switch (1) {
            default -> {
                int v = 0;
                v++;
                Runnable r = () -> System.out.println(v);
                r.run();
                yield 1;
            }
        });

        Constant(int k) {
        }
    }
}
//? diag none
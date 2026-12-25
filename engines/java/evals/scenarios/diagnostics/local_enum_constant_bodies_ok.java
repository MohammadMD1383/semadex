import java.util.function.IntBinaryOperator;
import java.util.function.Supplier;

interface Named {
    String label();
    default String title() { return label(); }
}

// 局部枚举的抽象方法可以由每个常量的类体实现
class LocalEnums {
    static final Runnable IN_LAMBDA = () -> {
        enum Step implements Runnable {
            FIRST { public void run() {} },
            LAST { public void run() {} }
        }
        Step.FIRST.run();
    };

    static {
        enum Unit {
            METER { double factor() { return 1; } },
            KILOMETER { double factor() { return 1000; } };

            abstract double factor();
        }
        System.out.println(Unit.METER.factor());
    }

    LocalEnums() {
        enum Text implements Supplier<String> {
            HELLO { public String get() { return "hello"; } }
        }
        System.out.println(Text.HELLO.get());
    }

    int apply(int a, int b) {
        enum Op implements IntBinaryOperator, Named {
            PLUS("+") {
                @Override public int applyAsInt(int x, int y) { return x + y; }
            },
            MINUS("-") {
                @Override public int applyAsInt(int x, int y) { return x - y; }
            };

            private final String label;

            Op(String label) { this.label = label; }

            @Override public String label() { return label; }
        }
        return Op.PLUS.applyAsInt(a, b) + Op.MINUS.applyAsInt(a, b);
    }

    // 枚举自己实现了接口：不带类体的常量也合法
    void implementedByEnum() {
        enum State implements Runnable {
            ON { @Override public void run() {} },
            OFF;

            @Override public void run() {}
        }
        class Holder {
            enum Inner implements Runnable {
                ONLY { public void run() {} }
            }
        }
        System.out.println(State.OFF + "" + Holder.Inner.ONLY);
    }
}
//? diag none

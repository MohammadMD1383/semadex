import java.util.function.IntSupplier;
import java.util.function.Supplier;

class Main {
    interface Action {
        void run();
    }

    static class Resource implements AutoCloseable {
        @Override
        public void close() {
        }
    }

    void anonymousClass() {
        int i = 0;
        new Object() {
            int j = /*@anonymous*/i;
        };
        i = 2;
    }

    void lambdaBlock() {
        int i = 0;
        Action a = () -> {
            int j = /*@lambda_block*/i;
        };
        i++;
    }

    void parameter(int p) {
        Runnable r = () -> System.out.println(/*@parameter*/p);
        p = 3;
    }

    void assignedInsideLambda() {
        int i = 0;
        Runnable r = () -> /*@lambda_increment*/i++;
        Action a = () -> {
            /*@lambda_assign*/i = 5;
        };
    }

    void localClass() {
        int k = 0;
        k += 1;
        class Local {
            int get() {
                return /*@local_class*/k;
            }
        }
    }

    void guard(Object o, int i) {
        switch (o) {
            case String s when s.length() == /*@guard*/i++:
                break;
            default:
                break;
        }
    }

    void nestedLambda() {
        Runnable outer = () -> {
            int c = 0;
            c--;
            IntSupplier inner = () -> /*@nested_lambda*/c;
        };
    }

    void foreachAndCatch(int[] values) {
        for (int v : values) {
            v *= 2;
            Supplier<Integer> s = () -> /*@foreach*/v;
        }
        try {
            System.out.println();
        } catch (RuntimeException e) {
            e = null;
            Runnable r = () -> System.out.println(/*@catch_param*/e);
        }
    }

    void resource() {
        Resource ac = new Resource();
        try (/*@resource*/ac) {
            ac = null;
        }
    }

    void resourceParameter(Resource p) {
        p = new Resource();
        try (/*@resource_parameter*/p) {
        }
    }

    void forLoop(int n) {
        for (int i = 0; i < n; i++) {
            Runnable r = () -> System.out.println(/*@for_init*/i);
        }
    }

    // 超过 512 字节，release 构建单独按它自己的体树检查。
    int longMethod(int[] values) {
        int total = 0;
        for (int value : values) {
            total += value;
        }
        StringBuilder text = new StringBuilder();
        text.append("values: ").append(values.length).append(", total: ").append(total);
        text.append(", first: ").append(values.length > 0 ? values[0] : -1);
        text.append(", last: ").append(values.length > 0 ? values[values.length - 1] : -1);
        System.out.println(text);
        IntSupplier result = () -> /*@long_method*/total;
        return result.getAsInt();
    }

    private final Object lock = new Object();

    void referenceFieldCondition(boolean ready) {
        int count = 0;
        if (lock != null && ready) {
            count++;
        }
        IntSupplier current = () -> /*@reference_field_condition*/count;
    }

    // 字段初值里 lambda 体内的局部变量属于 lambda，照样检查
    Runnable fieldLambda = () -> {
        int v = 0;
        v++;
        Runnable r = () -> System.out.println(/*@field_lambda*/v);
    };

    void nonBooleanConditional(boolean b) {
        int x = 0;
        int y = b ? 1 : 2;
        x = y;
        Runnable r = () -> System.out.println(/*@int_conditional*/x);
    }
}
//? diag not-effectively-final anonymous
//? diag not-effectively-final lambda_block
//? diag not-effectively-final parameter
//? diag not-effectively-final lambda_increment
//? diag not-effectively-final lambda_assign
//? diag not-effectively-final local_class
//? diag not-effectively-final guard
//? diag not-effectively-final nested_lambda
//? diag not-effectively-final foreach
//? diag not-effectively-final catch_param
//? diag not-effectively-final resource
//? diag not-effectively-final resource_parameter
//? diag not-effectively-final for_init
//? diag not-effectively-final long_method
//? diag not-effectively-final reference_field_condition
//? diag not-effectively-final field_lambda
//? diag not-effectively-final int_conditional
//? diag exact
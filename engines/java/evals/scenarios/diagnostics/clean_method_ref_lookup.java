import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.List;
import java.util.concurrent.ExecutorService;
import java.util.function.BiFunction;
import java.util.function.Function;
import java.util.function.IntConsumer;
import java.util.function.IntBinaryOperator;
import java.util.function.IntSupplier;
import java.util.function.IntUnaryOperator;
import java.util.function.Supplier;
import java.util.function.ToIntBiFunction;
import java.util.function.ToIntFunction;
import java.util.stream.Collectors;

interface Counter {
    static int zero() { return 0; }
    int count();
}

enum Level { LOW }

record Pair(int left) {}

interface WithStatic {
    static String toString(int a, int b) { return ""; }
}

record Point(int x) {
    static int x(int a, int b) { return a; }
}

enum Size {
    SMALL;

    static Size[] values(int limit) { return null; }
}

enum Mode {
    ON {
        int code() { return 1; }

        void use() {
            IntSupplier own = this::code;
        }
    };

    static int code(int x) { return x; }
}

class Parent {
    void m(int x) {}
}

class Child extends Parent {
    static void m() {}

    void use() {
        IntConsumer inherited = this::m;
    }
}

interface Task extends Runnable {}

class CleanLookups {
    static class Box<T> {
        <U> Box(U seed) {}
    }

    static class Plain {
        <U> Plain(U seed) {}
    }

    static int square(int x) { return x * x; }
    static int sum(int... xs) { return 0; }
    static int pick(CleanLookups c) { return 0; }
    static <T> T same(T t) { return t; }
    int pick() { return 1; }
    int size() { return 0; }
    static void nothing() {}
    int scaled(int factor) { return factor; }

    void refs(boolean flag, String text, List<String> words, ExecutorService pool) {
        IntUnaryOperator staticRef = CleanLookups::square;
        IntUnaryOperator varargsOne = CleanLookups::sum;
        IntSupplier varargsNone = CleanLookups::sum;
        IntBinaryOperator library = Math::max;
        ToIntFunction<CleanLookups> unbound = CleanLookups::size;
        ToIntBiFunction<CleanLookups, Integer> unboundWithArg = CleanLookups::scaled;
        Function<String, String> trim = String::trim;
        BiFunction<String, String, Boolean> equal = String::equals;
        IntSupplier bound = this::size;
        Supplier<String> boundTrim = text::trim;
        Runnable print = System.out::println;
        Function<String, String> generic = CleanLookups::same;
        IntSupplier interfaceStatic = Counter::zero;
        ToIntFunction<Counter> interfaceInstance = Counter::count;
        Function<String, Level> valueOf = Level::valueOf;
        Supplier<Level[]> values = Level::values;
        ToIntFunction<Pair> accessor = Pair::left;
        Function<Runnable, String> objectMethod = Runnable::toString;
        ToIntFunction<List<String>> parameterized = List<String>::size;
        Supplier<ArrayList<String>> parameterizedCtor = ArrayList<String>::new;
        Supplier<List<String>> methodTypeArgs = Collections::<String>emptyList;
        Function<String, Box<Integer>> ctorTypeArgs = Box<Integer>::<String>new;
        Function<String, Plain> plainCtorTypeArgs = Plain::<String>new;
        IntSupplier conditional = flag ? CleanLookups::sum : this::size;
        Object cast = (IntSupplier) CleanLookups::sum;
        Comparator<String> natural = String::compareTo;
        Comparator<String> byLength = Comparator.comparing(String::length);
        List<Integer> lengths = words.stream().map(String::length).collect(Collectors.toList());
        pool.submit(this::size);
        Function<WithStatic, String> implicitObjectMethod = WithStatic::toString;
        ToIntFunction<Point> implicitAccessor = Point::x;
        Supplier<Size[]> implicitValues = Size::values;
        Supplier<IntSupplier> inLambda = () -> CleanLookups::sum;
        Task inherited = CleanLookups::nothing;
        Object anonymous = new Object() {
            IntSupplier inBody = CleanLookups::sum;
        };
        class Local {
            static int one() { return 1; }
        }
        IntSupplier local = Local::one;
    }
}
//? diag none

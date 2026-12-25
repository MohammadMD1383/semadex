import java.util.Map;
import java.util.function.DoubleConsumer;
import java.util.function.DoublePredicate;
import java.util.function.Function;
import java.util.function.IntConsumer;
import java.util.function.IntFunction;
import java.util.function.LongFunction;
import java.util.stream.IntStream;

interface Sink<T> {
    void accept(T t);
    default void accept(int value) { }
    default void accept(long value) { }
    default void accept(double value) { }
}

class Main {
    // 不装箱就适用的静态方法优先，接收者要装箱的实例方法不参与比较
    IntFunction<String> ints = Integer::toString;
    LongFunction<String> longs = Long::toString;
    DoublePredicate nan = Double::isNaN;
    Object values = IntStream.of(1, 2).mapToObj(String::valueOf);

    // 基本类型拓宽：`accept(int)` 比 `accept(long)` 更具体
    IntConsumer intSink(Sink<Integer> sink) {
        return sink::accept;
    }

    // `accept(double)` 不用拆箱，优先于 `accept(T)`
    DoubleConsumer doubleSink(Sink<Double> sink) {
        return sink::accept;
    }

    static String upper(Object o) { return ""; }

    static String lower(Object o) { return ""; }

    // 内层调用的类型参数由外层调用的推断定下来
    static final Map<String, Function<Object, String>> TABLE = Map.ofEntries(
            Map.entry("upper", Main::upper),
            Map.entry("lower", Main::lower));
}
//? diag none

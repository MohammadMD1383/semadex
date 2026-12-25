class Event {}

class TimedEvent extends Event {}

class RequestEvent extends TimedEvent {}

interface Listener<E extends Event> {
    void onEvent(E event);
}

interface LifeListener<E extends TimedEvent> extends Listener<E> {
    default void onFinish(E event) {}
}

abstract class AbstractListener<E extends Event> implements Listener<E> {
    public abstract void onEvent(E event);
}

// `onEvent(TimedEvent)` 在声明它的类里靠擦除覆写 `onEvent(E)`，子类代换类型实参后照样算实现
abstract class Collector<E extends TimedEvent> extends AbstractListener<E> implements LifeListener<E> {
    @Override public void onEvent(TimedEvent event) {}
}

class RequestCollector extends Collector<RequestEvent> {}

abstract class Handler<E> {
    abstract void handle(E e);
}

abstract class NumberHandler<E extends Number> extends Handler<E> {
    @Override void handle(Number e) {}
}

class IntHandler extends NumberHandler<Integer> {}

interface Sink<T> {
    void handle(T t);
}

// 父类的 `handle(Number)` 和 `Sink<Integer>` 无关，`handle(Integer)` 仍没实现
class /*@unrelated*/IntSinkHandler extends NumberHandler<Integer> implements Sink<Integer> {}

interface Consumer<E> {
    void accept(E e);
}

interface NumberConsumer<E extends Number> extends Consumer<E> {
    @Override default void accept(Number e) {}
}

// 接口的默认方法不这样算：javac 仍要求实现 `accept(Integer)`
class /*@by_default*/IntConsumer implements NumberConsumer<Integer> {}
class Root {}

class Mid extends Root {}

class Leaf extends Mid {}

abstract class Pair<P, R> {
    abstract R apply(P p);
}

abstract class RootPair<E extends Root, R extends Number> extends Pair<E, R> {
    R apply(Root p) { return null; }
}

abstract class MidPair<E extends Mid, R extends Number> extends RootPair<E, R> {
    Number apply(Mid p) { return null; }
}

// javac 只看沿父类链最近的 `MidPair.apply(Mid)`，它的返回类型 `Number` 和 `Integer` 不兼容
class /*@nearest*/LeafPair extends MidPair<Leaf, Integer> {}
//? diag missing-implementation nearest
//? diag missing-implementation unrelated
//? diag missing-implementation by_default
//? diag exact

import java.util.List;

abstract class Decoder {
    protected abstract void decode(List<Object> out);
    protected abstract List<String> names();
    protected abstract <X> X pick(List<X> xs);
}

abstract class GenericDecoder<S> extends Decoder {}

abstract class MidDecoder<S> extends GenericDecoder<S> {}

interface Sink {
    void accept(List<Object> out);
}

interface GenericSink<S> extends Sink {}

// 经由原始类型继承非泛型类的成员：签名不擦除（JLS §4.8 只擦除泛型类自己的成员）
class RawDecoder extends GenericDecoder {
    @Override protected void decode(List<Object> out) {}
    @Override protected List<String> names() { return null; }
    @Override protected <X> X pick(List<X> xs) { return xs.get(0); }
    String first() { return names().get(0); }
}

class RawMidDecoder extends MidDecoder {
    @Override protected void decode(List<Object> out) {}
    @Override protected List<String> names() { return null; }
    @Override protected <X> X pick(List<X> xs) { return xs.get(0); }
}

class RawSink implements GenericSink {
    @Override public void accept(List<Object> out) {}
}

class Anonymous {
    Object decoder = new GenericDecoder() {
        @Override protected void decode(List<Object> out) {}
        @Override protected List<String> names() { return null; }
        @Override protected <X> X pick(List<X> xs) { return null; }
    };
}

// 擦除后的形参仍然可以覆写
class RawParamDecoder extends GenericDecoder {
    @Override protected void decode(List out) {}
    @Override protected List<String> names() { return null; }
    @Override protected <X> X pick(List<X> xs) { return null; }
}

abstract class Bounded {
    final <T extends Number> void m(T t) {}
}

abstract class GenericBounded<S> extends Bounded {}

// 泛型方法照旧比较：上界不同是重载，不是覆写 final 方法
class RawBounded extends GenericBounded {
    <T extends CharSequence> void m(T t) {}
}

abstract class Holder<T> {
    protected abstract void hold(List<T> x);
}

abstract class StringHolder extends Holder<String> {}

abstract class GenericStringHolder<S> extends StringHolder {}

// 非泛型类上面的泛型父类型照样擦除：`hold(List<String>)` 不覆写擦除后的 `hold(List)`
abstract class RawHolder extends GenericStringHolder {
    @/*@bad_hold*/Override protected void /*@clash_hold*/hold(List<String> x) {}
}

abstract class BadDecoder extends GenericDecoder {
    @/*@bad_decode*/Override protected void /*@clash_decode*/decode(List<String> out) {}
    @Override protected List<String> names() { return null; }
    @Override protected <X> X pick(List<X> xs) { return null; }
}
//? diag invalid-override bad_hold
//? diag invalid-override bad_decode
//? diag name-clash clash_hold
//? diag name-clash clash_decode
//? diag exact

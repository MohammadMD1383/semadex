class Outer {
    class Inner { }
    static class Nested { }
}

class Clean {
    class Own { }

    void qualified(Outer outer) {
        outer.new Inner();
        new Outer().new Inner();
        this.new Own();
    }

    Own unqualified() {
        return new Own();
    }

    static void nestedStatic() {
        new Outer.Nested();
    }
}

class Sub extends Outer {
    void inherited(Sub sub) {
        sub.new Inner();
    }
}

class G<T extends Outer> {
    void throughTypeParam(T value) {
        value.new Inner();
    }
}

class Bounds<T extends Runnable & java.io.Closeable> { }

class Bounds2<T extends String & Runnable> { }

class Bounds3<T extends Number & Comparable<Number>> { }

class Casts {
    void casts() {
        Object a = (Runnable & java.io.Closeable) null;
        Object b = (String & Runnable) null;
        Object c = (Number & Runnable) null;
    }
}
//? diag none

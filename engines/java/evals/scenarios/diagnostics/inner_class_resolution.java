class A { }

class B {
    class I { }

    void wrongQualifier(A a) {
        a.new /*@missing_inner*/I();
    }
}

class Outer {
    class Inner { }
}

class Uses {
    void chained(Outer outer) {
        outer.new Inner();
        new Outer().new Inner();
    }
}

class BadBound<T extends String & /*@bound_class_second*/Number> { }

class BadBound2<T extends Number & /*@bound_second_class*/String> { }

class BadBound3<T extends Runnable & /*@bound_third_class*/String & /*@bound_third*/Number> { }

class BadCast {
    void f() {
        Object q = (java.io.Closeable & /*@cast_class_second*/String) null;
        Object r = (String & /*@cast_second_class*/Number) null;
    }
}
//? diag unresolved-type missing_inner
//? diag type-mismatch bound_class_second
//? diag type-mismatch bound_second_class
//? diag type-mismatch bound_third_class
//? diag type-mismatch bound_third
//? diag type-mismatch cast_class_second
//? diag type-mismatch cast_second_class
//? diag exact

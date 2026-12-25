class Infer {
    static <T extends Number> T num() { return null; }
    static <T> T self(T x) { return x; }
    static <T extends Number> java.util.List<T> nums() { return null; }

    java.util.List<String> diamond = new java.util.ArrayList<>(/*@diamond*/java.util.List.of(1));

    void run() {
        String s = /*@bound*/num();
        Expl.<String>/*@explicit*/self(1);
        java.util.List<String> xs = /*@nested*/nums();
    }
}

class Expl { static <T> T self(T x) { return x; } }

class Base { void f(java.util.List<String> l) { } }
class Sub extends Base { <T> void /*@clash*/f(java.util.List<T> l) { } }

@/*@functional*/FunctionalInterface interface Two { void a(); void b(); }
//? diag type-mismatch diamond
//? diag type-mismatch bound
//? diag argument-mismatch explicit
//? diag type-mismatch nested
//? diag name-clash clash
//? diag functional-interface functional
//? diag exact

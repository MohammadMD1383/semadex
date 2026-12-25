import java.io.Closeable;
import java.io.StringReader;

class Main {
    static class OnlyClose {
        public void close() {}
    }
    static class Impl implements AutoCloseable {
        public void close() {}
    }
    static class Direct implements Closeable {
        public void close() {}
    }
    static class Sub extends Impl {}

    void declaredString() {
        try (/*@string*/String s = "x") { }
    }

    void onlyCloseMethod() {
        try (/*@onlyClose*/OnlyClose r = new OnlyClose()) { }
    }

    void inferredVar() {
        try (/*@varString*/var s = "x") { }
    }

    void resourceExpression() {
        String s = "x";
        try (/*@expr*/s) { }
    }

    // javac 接受的写法：实现 AutoCloseable 的类型、Closeable 及其实现、子类、var、
    // 直接引用变量的资源表达式、null 以及类型变量都不该报。
    void accepted() throws Exception {
        try (AutoCloseable a = new Impl()) { }
        try (Closeable c = new Direct()) { }
        try (StringReader r = new StringReader("x")) { }
        try (Sub s = new Sub()) { }
        try (var a = new Impl()) { }
        AutoCloseable a = new Impl();
        try (a) { }
        try (AutoCloseable n = null) { }
    }

    <T extends AutoCloseable> void typeVariable(T t) throws Exception {
        try (t) { }
    }
}

//? diag type-mismatch string
//? diag type-mismatch onlyClose
//? diag type-mismatch varString
//? diag type-mismatch expr
//? diag exact

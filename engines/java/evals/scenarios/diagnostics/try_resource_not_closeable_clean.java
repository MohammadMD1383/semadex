import java.io.Closeable;
import java.io.StringReader;

class Main {
    static class Impl implements AutoCloseable {
        public void close() {}
    }
    static class Direct implements Closeable {
        public void close() {}
    }
    static class Sub extends Impl {}

    void declared() throws Exception {
        try (AutoCloseable a = new Impl()) { }
    }

    void closeable() throws Exception {
        try (Closeable c = new Direct()) { }
        try (StringReader r = new StringReader("x")) { }
    }

    void subclass() throws Exception {
        try (Sub s = new Sub()) { }
    }

    void inferred() throws Exception {
        try (var a = new Impl()) { }
    }

    void expression() throws Exception {
        AutoCloseable a = new Impl();
        try (a) { }
    }

    void nullResource() throws Exception {
        try (AutoCloseable a = null) { }
    }

    <T extends AutoCloseable> void typeVariable(T t) throws Exception {
        try (t) { }
    }
}

//? diag none

import java.io.FileNotFoundException;
import java.io.IOException;
import java.util.concurrent.Callable;
import java.util.function.Consumer;
import java.util.function.Supplier;

class Base {
    void work() throws Exception {}
}

class Narrowed extends Base {
    @Override
    void work() {}
}

class Generic<E extends Exception> {
    void fail() throws E {}
}

class Unchecked extends Generic<RuntimeException> {
    void use() {
        Runnable inherited = this::fail;
    }
}

enum Phase {
    START {
        @Override
        void run() {}

        Runnable own = this::run;
    };

    void run() throws Exception {}
}

class CleanThrowing {
    interface Io {
        void run() throws IOException;
    }

    interface Thrower<E extends Exception> {
        void run() throws E;
    }

    static String call() throws Exception { return ""; }
    static String unchecked() throws RuntimeException { return ""; }
    static void error() throws Error {}
    static void missing() throws FileNotFoundException {}
    static void io() throws IOException {}
    static <E extends Exception> void generic() throws E {}
    static void overloaded(int x) throws Exception {}
    static void overloaded() {}

    static void take(Runnable r) {}
    static void take(Callable<String> c) {}

    @SuppressWarnings("rawtypes")
    void more() {
        take(CleanThrowing::call);
        Thrower raw = CleanThrowing::io;
    }

    void refs(Narrowed narrowed) {
        Callable<String> declared = CleanThrowing::call;
        Supplier<String> runtime = CleanThrowing::unchecked;
        Runnable error = CleanThrowing::error;
        Io subtype = CleanThrowing::missing;
        Thrower<IOException> typeArgument = CleanThrowing::io;
        Runnable inferred = CleanThrowing::<RuntimeException>generic;
        Runnable overload = CleanThrowing::overloaded;
        Consumer<Narrowed> override = Narrowed::work;
        Runnable boundOverride = narrowed::work;
        Supplier<String> anonymous = new Callable<String>() {
            public String call() { return ""; }
        }::call;
    }
}
//? diag none

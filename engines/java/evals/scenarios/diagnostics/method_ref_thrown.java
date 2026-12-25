import java.io.IOException;
import java.util.function.Consumer;

class Throwing {
    interface Task {
        void run();
    }

    static void take(Runnable r) {}

    static void risky() throws Exception {}

    void io() throws IOException {}

    void waits() throws InterruptedException {}

    Task field = /*@field*/Throwing::risky;

    void refs() {
        Runnable bound = /*@bound*/this::io;
        Consumer<Throwing> unbound = /*@unbound*/Throwing::waits;
        try {
            Runnable inTry = /*@inTry*/Throwing::risky;
        } catch (Exception e) {
        }
        take(/*@arg*/Throwing::risky);
    }
}
//? diag unhandled-exception field
//? diag unhandled-exception bound
//? diag unhandled-exception unbound
//? diag unhandled-exception inTry
//? diag unhandled-exception arg
//? diag only unhandled-exception
//? diag exact

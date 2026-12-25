import java.io.Serializable;
import java.util.Optional;
import java.util.function.Consumer;
import java.util.function.Supplier;

class CleanUninferableFunctionalArgs {
    interface Task extends Serializable { void run(String s); }
    interface Nested { Object get(); }
    interface SubNested extends Nested { Supplier<String> get(); }
    static <T> T id(T t) { return t; }
    static <T> T orElse(Supplier<T> fallback, T value) { return value; }
    static Task task() { return null; }
    static SubNested nested() { return null; }
    static void set(Optional<Supplier<String>> o) { }

    void m(boolean b, int i) {
        Serializable a = orElse(CleanUninferableFunctionalArgs::task, x -> { });
        Object c = orElse(() -> task(), x -> { });
        Consumer<String> d = switch (i) {
            case 1 -> id(x -> x.length());
            default -> { yield id(x -> x.isEmpty()); }
        };
        set(b ? Optional.of(() -> "x") : Optional.empty());
        Nested e = orElse(() -> nested(), () -> id(() -> "x"));
        Nested f = orElse(() -> nested(), () -> { return id(() -> "x"); });
    }
}
//? diag none

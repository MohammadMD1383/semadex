import java.util.List;
import java.util.Optional;
import java.util.function.Function;
import java.util.function.IntFunction;
import java.util.function.IntSupplier;
import java.util.function.Supplier;

class Boxed {
    static String toString(int x) { return ""; }
    @Override public String toString() { return ""; }
}

class Super {
    static void gs() { }
    void g() { }
}
class Sub extends Super {
    Runnable ok1 = super::g;
    Runnable ok2 = Super::gs;
    void print() { System.out.println(ok1 + "" + ok2); }
}

class Main {
    private void pm() { }

    void run(Boxed b) {
        Runnable /*@ok3*/ok3 = this::pm;
        Supplier<String> /*@ok4*/ok4 = b::toString;
        Function<Integer, String> /*@ok5*/ok5 = Boxed::toString;
        Function<Boxed, String> /*@ok6*/ok6 = Boxed::toString;
        IntFunction<String> /*@ok7*/ok7 = Double::toString;
        Function<StringBuilder, String> /*@ok8*/ok8 = StringBuilder::toString;
        Runnable /*@ok9*/ok9 = (Runnable) () -> {};
        IntSupplier /*@ok10*/ok10 = (IntSupplier) () -> 1;
        List<Runnable> /*@ok11*/ok11 = List.of(() -> {});
        Optional<Runnable> /*@ok12*/ok12 = Optional.of(() -> {});
        List<Runnable> /*@ok13*/ok13 = List.<Runnable>of(() -> {});
        List<IntSupplier> /*@ok14*/ok14 = List.of(() -> 1);
        Supplier<String> /*@ok15*/ok15 = () -> "";
        System.out.println(ok3 + "" + ok4 + ok5 + ok6 + ok7 + ok8 + ok9 + ok10 + ok11 + ok12
                + ok13 + ok14 + ok15);
    }
}
//? diag none
//? hover ok11 ~ "List<Runnable> ok11"
//? hover ok12 ~ "Optional<Runnable> ok12"
//? hover ok13 ~ "List<Runnable> ok13"
//? hover ok14 ~ "List<IntSupplier> ok14"

import java.util.function.Consumer;
import java.util.function.Supplier;

class Refs {
    interface Sam {
        void m(Integer u);
    }

    static void take(Runnable r) {}

    void fail() {
        Sam byType = Refs::/*@type*/f;
        Sam withArgs = Refs::<String>/*@targs*/g;
        take(this::/*@arg*/missing);
        Supplier<Integer> onInterface = CharSequence::/*@iface*/size;
        Consumer<String> onClass = String::/*@cls*/push;
    }

    void outer() {}

    class Inner {
        void t() {
            Runnable r = this::/*@inner*/outer;
        }
    }
}
//? diag unresolved-method type
//? diag unresolved-method targs
//? diag unresolved-method arg
//? diag unresolved-method iface
//? diag unresolved-method cls
//? diag unresolved-method inner
//? diag only unresolved-method
//? diag exact

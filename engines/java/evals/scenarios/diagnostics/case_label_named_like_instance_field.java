//- /Main.java
import java.util.concurrent.CompletableFuture;

class Main {
    enum Kind { A, open }
    record Out(Kind kind) {}

    int open = 1;

    Main(Object o) {}

    static CompletableFuture<Out> make() { return null; }
    static CompletableFuture<Boolean> ready() { return null; }

    /** `o` 的类型推不出来：`open` 是枚举常量，不是同名的实例字段。 */
    static void unknown() {
        ready().thenCompose(ok -> {
            if (!ok) {
                return CompletableFuture.failedFuture(new IllegalStateException());
            }
            return make();
        }).thenAccept(o -> {
            switch (o.kind()) {
                case A, open -> {}
            }
            switch (o.kind()) {
                case open:
                    int i = /*@body*/open;
                    break;
                case Kind k when /*@guard*/open > 0:
                    break;
                default:
            }
        });
    }

    /** 构造器序言里也一样。 */
    Main() {
        this(ready().thenCompose(ok -> {
            if (!ok) {
                return CompletableFuture.failedFuture(new IllegalStateException());
            }
            return make();
        }).thenAccept(o -> {
            switch (o.kind()) {
                case open -> {}
                default -> { int i = /*@prologue*/open; }
            }
        }));
    }

    /** 类型已知时照常报。 */
    static void known(Kind kind, int i) {
        switch (kind) {
            case open -> {}
            default -> {}
        }
        switch (i) {
            case /*@int*/open -> {}
            default -> {}
        }
    }
}
//? diag static-context body
//? diag static-context guard
//? diag constructor-prologue prologue
//? diag static-context int
//? diag non-constant-case-label int
//? diag exact

//- /api/Base.java
package api;

public class Base {
    static int hidden;
    protected static int guarded;
}
//- /app/Main.java
package app;

import static api.Base.*;
import java.util.concurrent.CompletableFuture;

class Main {
    enum Kind { hit, hidden, guarded }
    record Out(Kind kind) {}

    private int /*@unused*/hit;

    static CompletableFuture<Out> make() { return null; }
    static CompletableFuture<Boolean> ready() { return null; }

    /** `o` 的类型推不出来：标签是枚举常量，不读同名的变量，也不访问静态导入的字段。 */
    static void unknown() {
        ready().thenCompose(ok -> {
            if (!ok) return CompletableFuture.failedFuture(new IllegalStateException());
            return make();
        }).thenAccept(o -> {
            int hit;
            switch (o.kind()) {
                case hit -> {}
                case hidden, guarded -> {}
                default -> { int i = /*@read*/hit; }
            }
            hit = 1;
        });
    }
}
//? diag unused-private-member unused
//? diag uninitialized-variable read
//? diag exact

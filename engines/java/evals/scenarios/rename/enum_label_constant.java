//- /app/Kind.java
package app;

public enum Kind { /*@closed*/CLOSED, OPEN }
//- /app/Main.java
package app;

import static app.Kind.*;

import java.util.concurrent.CompletableFuture;

class Main {
    enum Level {
        /*@low*/LOW, HIGH;

        /** `o` 的类型推不出来；枚举自己的常量在作用域里。 */
        static int inside() {
            var o = ready().thenCompose(ok -> {
                if (!ok) return CompletableFuture.failedFuture(new IllegalStateException());
                return make();
            }).join();
            return switch (o.level()) { case LOW -> 1; default -> 0; };
        }
    }
    record Out(Kind kind, Level level) {}

    static CompletableFuture<Out> make() { return null; }
    static CompletableFuture<Boolean> ready() { return null; }

    static int imported() {
        var o = ready().thenCompose(ok -> {
            if (!ok) return CompletableFuture.failedFuture(new IllegalStateException());
            return make();
        }).join();
        return switch (o.kind()) { case CLOSED -> 1; default -> 0; };
    }
}
//? diag none
//? rename closed SHUT ; has "case SHUT -> 1"
//? rename low SMALL ; has "case SMALL -> 1"

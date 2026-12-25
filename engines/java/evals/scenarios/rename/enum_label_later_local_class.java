//- /lombok/val.java
package lombok;
public final class val { private val() {} }
//- /Main.java
import java.util.concurrent.CompletableFuture;
import lombok.val;

class Main {
    record Out(String text) {}

    static CompletableFuture<Out> make() { return null; }

    /** 局部类 `String`、`val` 从声明处起才遮蔽外面的同名类：`A`、`B`、`C` 都是常量变量。 */
    static int run(CompletableFuture<Boolean> ready) {
        var o = ready.thenCompose(ok -> {
            if (!ok) return CompletableFuture.failedFuture(new IllegalStateException());
            return make();
        }).join();
        final String /*@a*/A = "a";
        val /*@b*/B = "b";
        class Texts {
            static final String /*@c*/C = "c";
        }
        class String {}
        class val {}
        class Inner extends Texts {
            int get() {
                return switch (o.text()) { case /*@cLabel*/C -> 1; default -> 0; };
            }
        }
        return switch (o.text()) {
            case /*@label*/A, /*@bLabel*/B -> new Inner().get();
            default -> 0;
        };
    }
}
//? diag none
//? def label -> a
//? def bLabel -> b
//? def cLabel -> c
//? rename a X ; has "case X, B ->"
//? rename b Y ; has "case A, Y ->"

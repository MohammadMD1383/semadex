//- /lombok/val.java
package lombok;
public final class val { private val() {} }
//- /lombok.config
lombok.fieldDefaults.defaultFinal = true
//- /Main.java
import java.util.concurrent.CompletableFuture;
import lombok.val;

class Main {
    record Out(int code) {}
    enum Rank { INNER, LEVEL, ONE, TWO }

    static CompletableFuture<Out> make() { return null; }

    private int /*@level*/LEVEL = 1;

    /** 配置让字段隐含 final，后面声明的局部类 `val` 不影响前面的 Lombok `val`。 */
    void implicit(CompletableFuture<Boolean> ready) {
        var o = ready.thenCompose(ok -> {
            if (!ok) return CompletableFuture.failedFuture(new IllegalStateException());
            return make();
        }).join();
        class Inner {
            int get() {
                val /*@inner*/INNER = 2;
                return switch (o.code()) { case /*@innerLabel*/INNER, /*@levelLabel*/LEVEL -> 1; default -> 0; };
            }
        }
        class val {}
        System.out.println(new Inner().get() + "" + new val());
    }

    /** `o` 的类型推不出来；`val` 是 final，可以是常量变量。 */
    static int run(CompletableFuture<Boolean> ready) {
        var o = ready.thenCompose(ok -> {
            if (!ok) return CompletableFuture.failedFuture(new IllegalStateException());
            return make();
        }).join();
        val /*@one*/ONE = 1;
        final int /*@two*/TWO = ONE + 1;
        return switch (o.code()) {
            case /*@oneLabel*/ONE, /*@twoLabel*/TWO -> 1;
            default -> 0;
        };
    }
}
//? diag none
//? def oneLabel -> one
//? def twoLabel -> two
//? rename one FIRST ; has "case FIRST, TWO" ; has "TWO = FIRST + 1"
//? def innerLabel -> inner
//? def levelLabel -> level
//? rename level DEPTH ; has "case INNER, DEPTH"
//? rename inner DEEP ; has "case DEEP, LEVEL"
//? rename inner ONE ; fails

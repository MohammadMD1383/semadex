//- /lombok/val.java
package lombok;
public final class val { private val() {} }
//- /Main.java
import java.util.concurrent.CompletableFuture;
import lombok.val;

class Main {
    enum Kind { hit, low }
    record Out(String text, int code, Kind kind) {}
    @java.lang.annotation.Target(java.lang.annotation.ElementType.TYPE_USE)
    @interface Mark {}

    static CompletableFuture<Out> make() { return null; }

    static final java.lang.String /*@qualified*/QUALIFIED = "q";
    static final java.lang.@Mark String /*@annotated*/ANNOTATED = "r";
    static final Str\u0069ng /*@escaped*/ESCAPED = "s";
    static Kind first;
    static Kind /*@hit*/hit = first;
    static String[] rows;
    static String /*@low*/low[] = rows;

    /** 前面的块里的局部类 `String`、`val` 已经不在作用域里：`A`、`B` 都是常量变量。 */
    static int run(CompletableFuture<Boolean> ready) {
        {
            class String {}
            class val {}
            System.out.println(new String().hashCode() + new val().hashCode());
        }
        var o = ready.thenCompose(ok -> {
            if (!ok) return CompletableFuture.failedFuture(new IllegalStateException());
            return make();
        }).join();
        final String /*@a*/A = "a";
        val /*@b*/B = "b";
        final Str\u200bing /*@ignorable*/IGNORABLE = "t";
        final i\u200bnt /*@keyword*/KEYWORD = 1;
        return switch (o.text()) {
            case /*@aLabel*/A, /*@bLabel*/B -> 1;
            case /*@qualifiedLabel*/QUALIFIED, /*@annotatedLabel*/ANNOTATED, /*@escapedLabel*/ESCAPED -> 2;
            case /*@ignorableLabel*/IGNORABLE -> 3;
            default -> 0;
        } + switch (o.code()) {
            case /*@keywordLabel*/KEYWORD -> 1;
            default -> 0;
        } + switch (o.kind()) {
            case /*@hitLabel*/hit -> 1;
            case /*@lowLabel*/low -> 2;
        };
    }
}
//? def aLabel -> a
//? def bLabel -> b
//? def qualifiedLabel -> qualified
//? def annotatedLabel -> annotated
//? def escapedLabel -> escaped
//? def ignorableLabel -> ignorable
//? def keywordLabel -> keyword
//? def hitLabel -> none
//? def lowLabel -> none
//? rename a X ; has "case X, B ->"
//? rename b Y ; has "case A, Y ->"
//? rename escaped E ; has "ANNOTATED, E ->"
//? rename hit first2 ; has "case hit ->"
//? rename low rows2 ; has "case low ->"

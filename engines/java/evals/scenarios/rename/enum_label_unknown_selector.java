//- /Main.java
import java.util.concurrent.CompletableFuture;

class Main {
    enum Kind { /*@constant*/hit, other }
    enum Level { LOW, HIGH }
    enum State { OPEN, CLOSED }
    enum Size { small, large }
    record Out(Kind kind, State state, int code, Integer boxed, Size size, java.time.DayOfWeek day) {}
    @java.lang.annotation.Target(java.lang.annotation.ElementType.TYPE_USE)
    @interface Unit { int[] value(); }
    static class Codes { static final int HIGH = 2; }

    private int /*@field*/hit;
    private int /*@small*/small = 0;
    static final int /*@open*/OPEN = 1;
    static final int /*@low*/LOW = 1;
    static final int /*@start*/START = 1;
    static final int /*@cast*/CAST = (@Unit({1, 2}) int) 1L;
    static final int /*@monday*/MONDAY = 1;

    static CompletableFuture<Out> make() { return null; }
    static CompletableFuture<Boolean> ready() { return null; }

    /** `o` 的类型推不出来：标签是枚举常量，和同名的字段、变量无关。 */
    void unknown(int /*@param*/other) {
        ready().thenCompose(ok -> {
            if (!ok) return CompletableFuture.failedFuture(new IllegalStateException());
            return make();
        }).thenAccept(o -> {
            int a = switch (o.kind()) {
                case /*@label*/hit -> /*@body*/hit;
                case Kind k when /*@guard*/hit > 0 -> 1;
                default -> /*@paramUse*/other;
            };
            switch (o.kind()) {
                case hit, /*@paramLabel*/other:
                    int /*@local*/local = 1;
                default:
            }
            switch (o.state()) { case OPEN -> {} default -> {} }
            switch (o.code()) { case LOW -> {} case 5 -> {} default -> {} }
            switch (o.code()) { case LOW, Codes.HIGH -> {} default -> {} }
            switch (o.boxed()) { case LOW -> {} case Integer i when i > 5 -> {} default -> {} }
            switch (o.boxed()) { case LOW -> {} case Comparable<Integer> c when c.compareTo(5) > 0 -> {} default -> {} }
            switch (o.size()) { case /*@smallLabel*/small -> small++; default -> {} }
            switch (o.code()) { case /*@startLabel*/START -> {} default -> {} }
            switch (o.code()) { case /*@castLabel*/CAST -> {} default -> {} }
            switch (o.day()) { case MONDAY -> {} default -> {} }
        });
    }

    Object diamond = new Comparable<>() {
        interface Limits {
            int /*@limit*/LIMIT = 1;
            static void check() {
                ready().thenCompose(ok -> {
                    if (!ok) return CompletableFuture.failedFuture(new IllegalStateException());
                    return make();
                }).thenAccept(o -> {
                    switch (o.code()) { case /*@limitLabel*/LIMIT -> {} default -> {} }
                });
            }
        }
        public int compareTo(Object other) { Limits.check(); return 0; }
    };

    record Compact(int /*@component*/hit) {
        Compact {
            var o = ready().thenCompose(ok -> {
                if (!ok) return CompletableFuture.failedFuture(new IllegalStateException());
                return make();
            }).join();
            switch (o.kind()) { case /*@compactLabel*/hit -> System.out.println(/*@compactUse*/hit); default -> {} }
        }
    }

    void known(Kind kind, int code) {
        switch (kind) { case /*@knownLabel*/hit -> {} default -> {} }
        switch (code) { case /*@openLabel*/OPEN -> {} default -> {} }
    }
}
//? diag none
//? def label -> none
//? def paramLabel -> none
//? def startLabel -> start
//? def castLabel -> cast
//? def smallLabel -> small
//? def limitLabel -> limit
//? def compactLabel -> none
//? def compactUse -> component
//? def knownLabel -> constant
//? refs field = body guard
//? refs param = paramUse
//? refs start = startLabel
//? refs constant = knownLabel
//? rename field other2 ; has "private int other2;" ; has "case hit -> other2;" ; has "when other2 > 0" ; has "case hit, other:" ; lacks "case other2"
//? rename param hit2 ; has "void unknown(int hit2)" ; has "default -> hit2;" ; has "case hit, other:"
//? noassist create_field label
//? rename open CLOSED ; fails
//? rename open READY ; has "case READY -> {}"
//? rename low HIGH ; has "case HIGH -> {} case 5" ; has "case HIGH, Codes.HIGH" ; has "case HIGH -> {} case Integer i" ; has "case HIGH -> {} case Comparable"
//? rename small large ; fails
//? rename small tiny ; has "case tiny -> tiny++"
//? rename limit TOP ; has "case TOP -> {}"
//? rename monday TUESDAY ; fails
//? rename monday FIRST ; has "case FIRST -> {}"
//? rename start BEGIN ; has "case BEGIN -> {}"

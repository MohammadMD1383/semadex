class Main {
    static class P {}
    static class A extends P {}
    static class Z extends P {}

    static String pick(A a) { return ""; }
    static int pick(P p) { return 0; }

    void numeric(boolean b, Integer i, Long l) {
        var /*@n*/n = b ? i : l;
        long ok = n;
        Integer bad = /*@numeric*/n;
        System.out.println(ok);
    }

    int reference(boolean b, A a, Z z) {
        var /*@x*/x = b ? a : z;
        int bad = /*@reference*/x;
        return pick(x);
    }

    int switchResult(int k, A a, Z z) {
        var /*@sw*/y = switch (k) { case 0 -> a; default -> z; };
        int bad = /*@switch*/y;
        return pick(y);
    }
}
//? hover n ~ "long n"
//? hover x ~ "Main.P x"
//? hover sw ~ "Main.P y"
//? diag type-mismatch numeric
//? diag type-mismatch reference
//? diag type-mismatch switch
//? diag exact

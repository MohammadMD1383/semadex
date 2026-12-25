class Main {
    static class P { static Long value = 1L; }
    static class A extends P { static Integer value = 1; }
    static class Z extends P {}

    void nulls(boolean b, String s) {
        String a = b ? null : s;
        Integer n = b ? null : 1;
        System.out.println(a + n);
    }

    Long member(boolean b, A a, Z z) {
        var /*@x*/x = b ? a : z;
        return x.value;
    }

    long numeric(boolean b, Integer i, Long l) {
        var /*@n*/n = b ? i : l;
        return n;
    }

    long switchNumeric(int k, Integer i, Long l) {
        return switch (k) { case 0 -> i; default -> l; };
    }

    Integer switchNull(int k, Integer i) {
        return switch (k) { case 0 -> null; default -> i; };
    }

    Object unrelated(boolean b, Long l, Boolean bo) {
        return b ? l : bo;
    }

    void bytePair(boolean b, byte by, Byte boxed) {
        byte x = b ? by : boxed;
        System.out.println(x);
    }

    static void take(long x) {}
    static void take(Integer x) {}

    void assignments(boolean b, Integer i, Long l, byte by, Byte boxed, char c, Boolean bo) {
        long a1 = b ? i : l;
        Number a2 = b ? i : l;
        Object a3 = b ? i : l;
        Long a4 = b ? i : l;
        Integer a5 = b ? i : i;
        double a6 = b ? i : l;
        int a7 = b ? i : 1;
        byte a8 = b ? by : boxed;
        char a9 = b ? c : 0;
        boolean a10 = b ? bo : true;
        Boolean a11 = b ? bo : bo;
        take(b ? i : l);
        System.out.println(a1 + "" + a2 + a3 + a4 + a5 + a6 + a7 + a8 + a9 + a10 + a11);
    }

    long sw1(int k, Integer i, Long l) { return switch (k) { case 0 -> i; default -> l; }; }
    Number sw2(int k, Integer i, Long l) { return switch (k) { case 0 -> i; default -> l; }; }
    Object sw3(int k, Integer i, Long l) { return switch (k) { case 0 -> i; default -> l; }; }
    Long sw4(int k, Integer i, Long l) { return switch (k) { case 0 -> i; default -> l; }; }
    Integer sw5(int k, Integer i) { return switch (k) { case 0 -> null; default -> i; }; }
    Number sw6(int k, Integer i, Long l) { return switch (k) { case 0 -> i; case 1 -> l; default -> null; }; }

    static <T> T choose(T a, T b) { return a; }

    void generic(boolean b, Integer i, Long l) {
        var v = choose(b ? i : l, i);
        System.out.println(v == i);
    }
}
//? hover x ~ "Main.P x"
//? hover n ~ "long n"
//? diag none

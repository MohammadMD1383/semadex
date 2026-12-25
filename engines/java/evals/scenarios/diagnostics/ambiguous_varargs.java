class AmbiguousVarargs {
    static void f(int x, int... ys) { }
    static void f(int... ys) { }

    static void g(int... xs) { }
    static void g(Integer... xs) { }

    static void k(int a, Integer... xs) { }
    static void k(Integer a, int... xs) { }

    static void i(String... xs) { }
    static void i(Integer... xs) { }

    static void m(int a, int... xs) { }
    static void m(int... xs) { }

    void t() {
        /*@f*/f(1);
        /*@g1*/g(1);
        /*@g0*/g();
        /*@k*/k(1, 2);
        /*@i*/i();
        /*@m*/m(1, 2);
    }
}
//? diag ambiguous-call f
//? diag ambiguous-call g1
//? diag ambiguous-call g0
//? diag ambiguous-call k
//? diag ambiguous-call i
//? diag ambiguous-call m
//? diag exact

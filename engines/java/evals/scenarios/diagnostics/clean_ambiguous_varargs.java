class CleanAmbiguousVarargs {
    static void h(int... xs) { }
    static void h(long... xs) { }

    static void j(String... xs) { }
    static void j(Object... xs) { }

    static void l(String a, Object... xs) { }
    static void l(Object... xs) { }

    static void fixed(int x) { }
    static void fixed(long x) { }

    static void one(int... xs) { }

    void t() {
        // int 实参：int... 比 long... 更具体
        h(1);
        // String 实参：String... 比 Object... 更具体
        j("s");
        // String 实参：l(String, Object...) 比 l(Object...) 更具体
        l("s");
        // 固定参数个数：按原来的规则选 int
        fixed(1);
        // 只有一个候选
        one(1);
    }
}
//? diag none

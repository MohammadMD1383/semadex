class Main {
    void control(boolean c) {
        // JLS 特意允许：`if (false)` 的分支不是错误
        if (false) {
            g();
        }
        // do-while 的体至少执行一次
        do {
            g();
        } while (false);
        // 非恒定条件保持原样
        int i = 0;
        while (i < 3) {
            g();
            i++;
        }
        for (; i < 6; ) {
            g();
            i++;
        }
    }

    void g() {}
}
//? diag none

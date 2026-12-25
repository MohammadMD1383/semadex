// 显式写了 final 的模式变量（`o instanceof final String s` / `case final String s`）不能再赋值：
// 简单赋值、+=、++、-- 都要报 assign-to-final；不带 final 的模式变量可以正常赋值。

class Main {
    void plain(Object o) {
        if (o instanceof final String s) {
            /*@plain*/s = "a";
        }
    }

    void compound(Object o) {
        if (o instanceof final String s) {
            /*@compound*/s += "b";
        }
    }

    void increment(Object o) {
        if (o instanceof final Integer n) {
            /*@increment*/n++;
        }
    }

    void decrement(Object o) {
        if (o instanceof final Integer n) {
            /*@decrement*/n--;
        }
    }

    void switchCase(Object o) {
        switch (o) {
            case final String s -> /*@switch_case*/s = "a";
            default -> {}
        }
    }

    void acceptedInstanceof(Object o) {
        if (o instanceof String s) {
            s = "a";
        }
    }

    void acceptedSwitch(Object o) {
        switch (o) {
            case String s -> s = "a";
            default -> {}
        }
    }
}
//? diag assign-to-final plain
//? diag assign-to-final compound
//? diag assign-to-final increment
//? diag assign-to-final decrement
//? diag assign-to-final switch_case
//? diag exact

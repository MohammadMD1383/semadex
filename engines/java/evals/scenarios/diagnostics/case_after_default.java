class Main {
    int f(Object o) {
        return switch (o) { default -> 0; case String /*@s1*/s -> 1; };
    }
    int g(Object o) {
        switch (o) { default: break; case String /*@s2*/s: break; }
        return 0;
    }
    int h(Object o) {
        return switch (o) { case null, default -> 0; case String /*@s3*/s -> 1; };
    }
    int i(Object o, boolean b) {
        return switch (o) { default -> 0; case String /*@s4*/s when b -> 1; };
    }
    int j(Object o) {
        switch (o) { default: break; case /*@n1*/null: break; }
        return 0;
    }
    int k(Integer n) {
        // 常量标签在 default 之后是合法的，不报
        return switch (n) { default -> 0; case 1 -> 1; };
    }
}

//? diag dominated-case s1
//? diag dominated-case s2
//? diag dominated-case s3
//? diag dominated-case s4
//? diag dominated-case n1
//? diag exact

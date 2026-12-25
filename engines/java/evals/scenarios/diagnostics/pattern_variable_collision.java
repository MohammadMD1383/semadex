// 模式变量是局部变量（JLS §6.3、§14.30）：不能和已有局部变量重名，它的作用域里也不能
// 再声明同名局部变量。javac：variable s is already defined。
class Main {
    void shadowsLocal(Object o) {
        String s = "a";
        if (o instanceof String /*@shadow*/s) { }
    }

    void localInsidePattern(Object o) {
        if (o instanceof String s) {
            String /*@inside*/s = "a";
        }
    }

    static int switchCase(Object o) {
        String s = "a";
        return switch (o) {
            case String /*@casePattern*/s -> 1;
            default -> 2;
        };
    }
}
//? diag duplicate-variable shadow
//? diag duplicate-variable inside
//? diag duplicate-variable casePattern
//? diag exact

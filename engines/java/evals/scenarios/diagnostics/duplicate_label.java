class Main {
    // javac: label a already in use
    void nested(boolean b) {
        a: while (b) {
            /*@inner*/a: while (b) {
                break a;
            }
            break a;
        }
    }

    // 中间隔着别的标签，同名标签仍然在作用域里
    void deep(boolean b) {
        a: {
            b: {
                /*@deep*/a: while (b) {
                    break a;
                }
            }
        }
    }

    // 同一个 lambda 体里嵌套的同名标签
    Runnable inLambda(boolean b) {
        return () -> {
            a: while (b) {
                /*@lambda*/a: while (b) {
                    break a;
                }
                break a;
            }
        };
    }

    // lambda 体在所标注的语句里面，同名标签照样重复
    void lambdaAcross(boolean b) {
        a: while (b) {
            Runnable r = () -> {
                /*@lambda_across*/a: while (b) { break a; }
            };
            break a;
        }
    }

    // switch 表达式的规则块也在所标注的语句里面
    void switchExprAcross(int x, boolean b) {
        a: while (b) {
            int y = switch (x) {
                case 1 -> {
                    /*@switch*/a: while (b) { break a; }
                    yield 1;
                }
                default -> 0;
            };
            break a;
        }
    }
}
//? diag duplicate-label inner
//? diag duplicate-label deep
//? diag duplicate-label lambda
//? diag duplicate-label lambda_across
//? diag duplicate-label switch
//? diag only duplicate-label
//? diag exact

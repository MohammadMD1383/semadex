class Main {
    // 兄弟标签可以重名
    void siblings(boolean b) {
        a: while (b) { break a; }
        a: while (b) { break a; }
    }

    // 不同方法可以重名
    void other(boolean b) { a: while (b) { break a; } }

    // 初始化块和构造器是各自的体
    static { a: while (true) { break a; } }
    Main() { a: while (true) { break a; } }

    // lambda 体不和外层标签嵌套时可以重名
    void lambdaSibling(boolean b) {
        a: while (b) { break a; }
        Runnable r = () -> { a: while (b) { break a; } };
        r.run();
    }

    // switch 表达式的规则块不和外层标签嵌套时也可以重名
    void switchExprSibling(int x, boolean b) {
        a: while (b) { break a; }
        int y = switch (x) {
            case 1 -> {
                a: while (b) { break a; }
                yield 1;
            }
            default -> 0;
        };
        System.out.println(y);
    }

    // 局部类、匿名类的方法体是另外的作用域
    void classBoundary(boolean b) {
        a: while (b) {
            class Local {
                void g(boolean c) { a: while (c) { break a; } }
            }
            Runnable r = new Runnable() {
                public void run() { a: while (b) { break a; } }
            };
            new Local().g(b);
            r.run();
            break a;
        }
    }
}
//? diag none

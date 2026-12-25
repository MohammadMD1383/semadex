// 隐式 super() 调用的构造器声明的受检异常必须写进子类构造器的 throws：
// 它在构造器体之前执行，体里的 try / catch 接不住。
class Main {
    static class E1 extends Exception {}

    static class B {
        B() throws E1 {}
    }

    static class Implicit extends B {
        /*@implicit*/Implicit() { }
    }

    static class TryInBody extends B {
        /*@try_in_body*/TryInBody() {
            try {
            } catch (/*@never*/E1 e) {
            }
        }
    }

    static class Explicit extends B {
        Explicit() {
            /*@explicit*/super();
        }
    }

    static class Mid extends B {
        Mid() throws E1 {}
    }

    static class Chain extends Mid {
        /*@chain*/Chain() { }
    }

    // 父类来自 class 文件：ServerSocket() 声明 IOException
    static class Serves extends java.net.ServerSocket {
        /*@binary*/Serves() { }
    }
}
//? diag unhandled-exception implicit
//? diag unhandled-exception try_in_body
//? diag exception-never-thrown never
//? diag unhandled-exception explicit
//? diag unhandled-exception chain
//? diag unhandled-exception binary
//? diag exact

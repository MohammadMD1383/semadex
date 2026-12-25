// #298 字段初值、实例初始化块和匿名类字段初值抛出的受检异常要由构造器处理；
// 静态字段初值在静态初始化里执行，不能声明 throws。
class InitializerExceptions {
    static class E1 extends Exception { }
    static int f() throws E1 { return 1; }

    int x = /*@field*/f();
    { int y = /*@block*/f(); }
    static int s = /*@static*/f();
    void m() { Object o = new Object() { int z = /*@anon*/f(); }; }
}
//? diag unhandled-exception field
//? diag unhandled-exception block
//? diag unhandled-exception static
//? diag unhandled-exception anon
//? diag exact

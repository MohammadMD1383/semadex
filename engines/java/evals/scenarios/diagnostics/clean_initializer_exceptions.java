// 构造器声明了异常、初始化块自己捕获了、匿名类的异常由所在方法声明或捕获：都不报。
class CleanInitializerExceptions {
    static class E1 extends Exception { }
    static int f() throws E1 { return 1; }

    int x = f();
    { int y = f(); }
    Object o = new Object() { int z = f(); };
    CleanInitializerExceptions() throws E1 { }
    CleanInitializerExceptions(int n) throws E1 { this(); }

    int caught;
    { try { caught = f(); } catch (E1 e) { } }

    static int s;
    static { try { s = f(); } catch (E1 e) { } }

    void anon() throws E1 { Object p = new Object() { int w = f(); }; }
    void anonCaught() {
        try { Object p = new Object() { int w = f(); }; } catch (E1 e) { }
    }
}
//? diag none

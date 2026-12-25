// `return` 只能出现在方法、构造器或 lambda 体里；直接写在初始化块或字段初值里
// javac 报 `return outside method`（见 #293）。
class T {
    { /*@instance*/return; }
    static { /*@static*/return; }
    static { /*@value*/return 1; }
    Object anon = new Object() { { /*@anon*/return; } };

    // 下面这些 return 都是合法的，不能被误报：方法、构造器、字段初值里的 lambda、
    // 局部类的方法。
    int method(int x) { return x; }
    void bare() { return; }
    T() { return; }
    Runnable lambda = () -> { return; };
    int local() {
        class Local { int value() { return 1; } }
        return new Local().value();
    }
    int use() { return method(1) + anon.hashCode() + lambda.hashCode() + local(); }
}
//? diag misplaced-return instance
//? diag misplaced-return static
//? diag misplaced-return value
//? diag misplaced-return anon
//? diag only misplaced-return
//? diag exact

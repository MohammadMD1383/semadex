// 看起来重复、但 javac 接受的声明：重载、不同作用域的同名成员、覆写继承的方法、
// 方法类型参数遮蔽类的类型参数、记录访问器、枚举常量和嵌套类同名。
import java.util.List;

class Legal<T> {
    void over(int x) {}
    void over(String x) {}
    void over(List<String> x) {}

    <T> void shadow(T value) {}
    <U extends T> void bounded(U value) {}

    class Nested {
        void over(int x) {}
        class Deeper {}
    }
    class Deeper {}

    int sameName;
    int sameName() { return sameName; }

    void scopes() {
        class Local { void f() {} }
        class Other { void f() {} }
        Runnable r = new Runnable() {
            public void run() {}
        };
        r.run();
    }
}

class Base { void inherited() {} }
class Derived extends Base {
    @Override void inherited() {}
}
interface Contract { void inherited(); }
class Impl implements Contract {
    public void inherited() {}
}

record Point(int x) {
    public int x() { return x; }
}

enum Constants { A; class A {} }

class Shadow<T> { class T {} }

//? diag none

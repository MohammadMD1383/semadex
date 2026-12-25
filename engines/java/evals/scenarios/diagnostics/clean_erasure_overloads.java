import java.util.ArrayList;
import java.util.Collection;
import java.util.List;

class Overloads {
    // 形参个数不同
    void f(List<String> l) {}
    void f(List<Integer> l, int times) {}

    // 擦除之后不同
    void g(List<String> l) {}
    void g(Collection<String> c) {}

    // 泛型方法的擦除不同
    <T> void h(List<T> l) {}
    <T> void h(Collection<T> c) {}
}

class Base {
    List<String> get() { return null; }
}

// 真正的覆写，返回类型协变
class Sub extends Base {
    @Override
    ArrayList<String> get() { return null; }
}

class GenericBase<T> {
    void p(List<T> l) {}
}

// 代入类型实参之后是精确覆写
class GenericSub extends GenericBase<String> {
    @Override
    void p(List<String> l) {}
}

//? diag none

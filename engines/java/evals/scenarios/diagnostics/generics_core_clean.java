import java.util.List;

class SelfOk<T extends Comparable<T>> { }

class SelfOk2<T extends U, U extends List<T>> { }

class NewOk<T> { Object o = new Object(); }

class LitOk<T> { Object o = Integer.class; }

class CapOk {
    void read(List<? extends Number> up) { Number n = up.get(0); }
    void write(List<? super Integer> down) { down.add(1); }
}

class Box<T extends Number> {
    T get() { return null; }
    void set(T value) {}
    void read(Box<? super Integer> box) { Number n = box.get(); }
    void write(Box<? super Integer> box) { box.set(1); }
}

class ArityOk { List<String> l; }
//? diag none

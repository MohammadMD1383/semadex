import java.util.List;

// 接口的私有方法不被继承，和子类型里的方法无关
interface Audited {
    private void log(String message) {}
    private void logAll(List<String> messages) {}
    default void audit() { log(""); logAll(null); }
}
class Service implements Audited {
    public int log(String message) { return 1; }
    void logAll(List<Integer> messages) {}
}
interface SubAudited extends Audited {
    default int log(String message) { return 1; }
}

// 静态方法只和父类的方法比较，不和父接口的比较
interface Loader {
    default void load(List<String> names) {}
}
class StaticOverload implements Loader {
    static void load(List<Integer> ids) {}
}
enum Level {
    LOW, HIGH;
    static int compareTo(Object other) { return 0; }
}
class InstanceClash implements Loader {
    public void /*@instance*/load(List<Integer> ids) {}
}
class Parent {
    void load(List<String> names) {}
}
class StaticClash extends Parent {
    static void /*@static*/load(List<Integer> ids) {}
}

// 代换之后签名相同：子接口的声明压过父接口的
interface Text {
    default void accept(String s) {}
}
interface Acceptor<T> extends Text {
    default void accept(T t) {}
}
class TextAcceptor implements Acceptor<String> {}
interface SubAcceptor extends Text, Acceptor<String> {}
interface Printer {
    default void accept(String s) {}
}
class /*@unrelated*/Unrelated implements Acceptor<String>, Printer {}

// 父类的私有方法不是接口方法的实现，包私有的是（但不合格）
interface Closer {
    void close(String reason);
}
class PrivateClose {
    private void close(String reason) {}
}
abstract class Door extends PrivateClose implements Closer {}
class PackageClose {
    void close(String reason) {}
}
abstract class /*@weaker*/Window extends PackageClose implements Closer {}
//? diag name-clash instance
//? diag name-clash static
//? diag incompatible-defaults unrelated
//? diag invalid-override weaker
//? diag exact

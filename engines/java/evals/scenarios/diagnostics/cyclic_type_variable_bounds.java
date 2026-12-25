// 互相引用的上界是错误，但沿上界找成员、比较类型都要能停下来。
import java.util.List;

class Main {
    static class Base {}

    static void take(String text) {}

    static <E> void all(List<E> items) {}

    static </*@cyclic*/T extends Base & U, U extends T> void run(T value) {
        Object field = value.missing;
        take(value);
        all(value);
    }
}
//? diag cyclic-inheritance cyclic
//? diag exact

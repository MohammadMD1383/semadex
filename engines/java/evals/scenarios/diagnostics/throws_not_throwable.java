import java.io.IOException;

// javac 要求 `throws` 子句里的类型是 `Throwable` 的子类型（JLS §8.4.6、§8.8.5）。
// `String` 和无上界的类型变量 `X` 都不合法，错误锚在类型上；构造器一样。
class ThrowsNotThrowable {
    void badClass() throws /*@badClass*/String { }
    static <X> void badTypeVar() throws /*@badTypeVar*/X { }
    static <X extends String> void badBound() throws /*@badBound*/X { }
    ThrowsNotThrowable() throws /*@badCtor*/String { }

    void okException() throws Exception { }
    void okIo() throws IOException { throw new IOException(); }
    <X extends Throwable> void okBounded() throws X { }
    void noThrows() { }
}
//? diag type-mismatch badClass
//? diag type-mismatch badTypeVar
//? diag type-mismatch badBound
//? diag type-mismatch badCtor
//? diag exact

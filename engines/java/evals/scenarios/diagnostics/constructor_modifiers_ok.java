abstract class AbstractBase {
    protected AbstractBase() {}
}
class Ok extends AbstractBase {
    public Ok() {}
    protected Ok(int x) {}
    private Ok(String s) {}
    <T> Ok(T t) {}
    @Deprecated Ok(char c) {}
    static final native Ok Ok();
}
enum E {
    A;
    private E() {}
}
record R(int x) {
    private R(int x, int y) { this(x); }
}
class Util {
    private Util() {}
}
//? diag none

import java.util.function.Consumer;
import java.util.function.Function;
import java.util.function.IntSupplier;
import java.util.function.UnaryOperator;

// #525：静态 toString(char) 和实例 toString() 都匹配，谁也不比谁更具体
class MA {
    void a() {
        Function<Character, String> f = /*@ambiguous_boxed*/Character::toString;
        UnaryOperator<Double> g = /*@ambiguous_unary*/Double::toString;
    }
}

// #526：`super::m` 是绑定查找，静态方法没有接收者
class MBa {
    static void gs() { }
    void g() { }
}
class MB extends MBa {
    Runnable ok = super::g;
    Runnable r = /*@bound_static*/super::gs;
}

// #527：类型参数只能由 lambda / 方法引用的形参类型推断，又没有函数式接口上界
class MD1 {
    void m() {
        var a = java.util.List./*@list_of*/of(() -> {});
        var b = java.util.Optional./*@optional_of*/of(() -> {});
        var c = java.util.stream.Stream./*@stream_of*/of(String::length);
        var d = java.util.List./*@list_of_value*/of(() -> 1);
    }
}

// #528：强制转换给出 void 的函数式接口，表达式 lambda 的体却是值
class ME1 {
    void m() {
        Runnable ok = (Runnable) () -> {};
        IntSupplier ok2 = (IntSupplier) () -> 1;
        var q = (Runnable) () -> /*@cast_value*/1;
    }
}

// #529：方法引用也要检查成员访问权限
class MI1a {
    private void pm() { }
    void in() { Runnable r = this::pm; }
}
class MI1b {
    void bad(MI1a f) { Runnable r = /*@bound_private*/f::pm; }
}
class MI1c {
    void also(MI1a f) { Consumer<MI1a> c = /*@static_private*/MI1a::pm; }
}

//? diag ambiguous-call ambiguous_boxed
//? diag ambiguous-call ambiguous_unary
//? diag unresolved-method bound_static
//? diag argument-mismatch list_of
//? diag argument-mismatch optional_of
//? diag argument-mismatch stream_of
//? diag argument-mismatch list_of_value
//? diag type-mismatch cast_value
//? diag inaccessible-member bound_private
//? diag inaccessible-member static_private
//? diag exact

// javac 拒绝把非 Throwable 的类型用作 catch 形参（JLS 14.20）：
// "incompatible types: String cannot be converted to Throwable"，错误定位在类型上。
// 多重 catch 里 javac 只把不兼容的那个备选报出来。
class CatchNotThrowable {
    void badString() {
        try { } catch (/*@bad_string*/String s) { }
    }
    void badObject() {
        try { } catch (/*@bad_object*/Object o) { }
    }
    void badUnionAlternative() {
        try { } catch (RuntimeException | /*@bad_union*/String e) { }
    }
}
//? diag type-mismatch bad_string
//? diag type-mismatch bad_object
//? diag type-mismatch bad_union
//? diag exact

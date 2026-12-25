// 增强 `for` 的头部 `var` 带数组括号 javac 拒绝（JLS 14.14.2）：
// "'var' is not allowed as an element type of an array"。
public class EnhancedForVarDims {
    void f(String[][] a) {
        for (var /*@bad*/s[] : a) {
            System.out.println(s.length);
        }
    }
}

//? diag type-mismatch bad
//? diag exact

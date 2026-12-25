// 增强 `for` 的变量是 VariableDeclaratorId（JLS 14.14.2）：名字后可以带数组括号，
// 类型按 JLS 10.2 算上括号（`for (String s[] : a)` 里 `s` 是 `String[]`）。
//? diag none
public class EnhancedForDims {
    void f(String[][] a, int[][][] c, java.util.List<String> list) {
        for (String s[] : a) {
            s[0].isEmpty();
        }
        for (final String s[] : a) { }
        for (int s[][] : c) { }
        for (int[] s[] : c) { }
        for (String item : list) {
            item.isEmpty();
        }
    }
}

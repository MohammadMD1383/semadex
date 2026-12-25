// 合法的 null 用法：字符串拼接、引用相等比较、instanceof、条件表达式里的 null 分支。
// 二元运算符的操作数检查不能把这些误判成 `bad operand types`。javac 也能编译通过。
class Main {
    void good(Object obj, boolean flag) {
        String concat = null + "a";
        boolean eq_null = null == null;
        boolean ne_string = null != "x";
        boolean reversed = "x" == null;
        boolean instance = null instanceof Object;
        var conditional = flag ? null : "a";
        boolean eq_obj = obj == null;
        boolean ne_obj = null != obj;
        System.out.println("" + concat + eq_null + ne_string + reversed + instance
                + conditional + eq_obj + ne_obj);
    }
}
//? diag none

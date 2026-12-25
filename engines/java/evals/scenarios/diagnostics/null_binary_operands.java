// `null` 没有字符串 / 数值 / 布尔操作数时，javac 报
// `bad operand types for binary operator`；`<null>` 也要过二元运算符的操作数检查。
class Main {
    void bad() {
        Object plus = /*@plus*/null + null;
        boolean cmp = /*@cmp*/1 <= null;
        Object mul = /*@mul*/null * 2;
        Object bit = /*@bit*/null & 1;
        Object shift = /*@shift*/null << 1;
        boolean logical = /*@logical*/null && true;
        // primitive-vs-null 的既有报错，不受这次改动影响
        boolean eq_primitive = /*@eq_primitive*/null == 1;
    }
}
//? diag bad-operand plus
//? diag bad-operand cmp
//? diag bad-operand mul
//? diag bad-operand bit
//? diag bad-operand shift
//? diag bad-operand logical
//? diag bad-operand eq_primitive
//? diag exact

//- /app/Statements.java
package app;

// JLS 14.8：表达式语句只能是赋值、自增/自减、方法调用或类实例创建。
// 条件表达式、switch（语句或括号括起来的表达式）、二元运算、字面量、名字、
// 数组创建、强制转换、instanceof、字段访问、数组访问、一元运算都不是语句，
// javac 报 "not a statement"（#278、#320）。括号括起来的语句表达式（`(x = 1);`）同样报：
// 文法里没有 `(StatementExpression) ;` 这条产生式。switch 表达式的 `-> 值;` 分支是值不是语句。
class Statements {
    int field;

    void conditional(boolean flag) {
        /*@cond*/flag ? 1 : 2;
    }

    static void switchStatement(Object o) {
        switch (o) { default -> /*@switch_lit*/1; }
    }

    static void parenSwitch(int v) {
        /*@paren_switch*/(switch (v) { default -> 1; });
    }

    static void parenConditional(boolean flag) {
        /*@paren_cond*/(flag ? 1 : 2);
    }

    static void parenStatement(int field) {
        /*@paren_assign*/(field = 1);
        /*@paren_call*/(g3());
    }

    static void g3() {}

    void others(int[] a, Object o, int i, boolean b) {
        /*@binary*/i + 1;
        /*@literal*/42;
        /*@name*/b;
        /*@array*/new int[3];
        /*@cast*/(Object) o;
        /*@instanceof*/o instanceof String;
        /*@field*/this.field;
        /*@array_access*/a[0];
        /*@unary*/-i;
    }

    // 合法的语句表达式和 switch 表达式的值分支都不报 not-a-statement。
    void legal(boolean b) {
        b = true;
        field += 1;
        field++;
        --field;
        g();
        new Object();
        new Object() { void h() {} };
        b = (field = 1) > 0;
        int y = switch (field) { default -> 1; };
        y++;
    }

    void g() {}
}
//? diag not-a-statement cond
//? diag not-a-statement switch_lit
//? diag not-a-statement paren_switch
//? diag not-a-statement paren_cond
//? diag not-a-statement paren_assign
//? diag not-a-statement paren_call
//? diag not-a-statement binary
//? diag not-a-statement literal
//? diag not-a-statement name
//? diag not-a-statement array
//? diag not-a-statement cast
//? diag not-a-statement instanceof
//? diag not-a-statement field
//? diag not-a-statement array_access
//? diag not-a-statement unary
//? diag only not-a-statement
//? diag exact

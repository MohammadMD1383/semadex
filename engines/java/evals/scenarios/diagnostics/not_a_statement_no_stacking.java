//- /app/Stacked.java
package app;

// 本身不是语句的表达式语句，javac 在解析阶段就报 not.stmt，不会再检查里面的 lambda、
// `this` 和 `super`：这些行只报 not-a-statement。
class Stacked {
    Stacked() {
        /*@this*/this;
        /*@compare*/this == null;
        /*@assign*/(this = null) == null;
        super();
    }

    void lambdas() {
        /*@neg*/-(() -> 1);
        /*@plus*/(() -> 1) + 1;
        /*@not*/!(() -> true);
    }
}
//? diag not-a-statement this
//? diag not-a-statement compare
//? diag not-a-statement assign
//? diag not-a-statement neg
//? diag not-a-statement plus
//? diag not-a-statement not
//? diag exact

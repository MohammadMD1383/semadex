//- /app/LegalStatements.java
package app;

// JLS 14.8 允许的语句表达式，以及 switch 表达式的值分支，都不应报 not-a-statement。
class LegalStatements {
    int field;

    void g() {}

    LegalStatements() { this(1); }
    LegalStatements(int x) { super(); }

    void statements(boolean b) {
        b = true;
        field += 1;
        field++;
        --field;
        g();
        new Object();
        new Object() { void h() {} };
        b = (field = 1) > 0;
    }

    static int value(int v) {
        return switch (v) { default -> 1; };
    }

    static void switchStatement(int v) {
        switch (v) { default -> g2(); }
    }

    static void g2() {}

    static void varInit(int v) {
        int y = switch (v) { default -> 1; };
        y++;
    }
}
//? diag none

class Outer {
    class Inner {
        Inner self() { return Inner.this; }
        Object enclosing() { return Outer.this; }
        String bad() { return /*@bad_type*/Outer.this; }
    }

    static class Nested {
        Object f() { return /*@static_ctx*/Outer.this; }
    }

    void locals() {
        class L {
            Object enclosing() { return Outer.this; }
            Object self() { return L.this; }
        }
        // 兄弟局部类互相之间不是外层类（javac：not an enclosing class: L）
        class L2 { Object f() { return /*@sibling_local*/L.this; } }
        Runnable r = new Runnable() { public void run() { consume(Outer.this); } };
        r.run();
    }

    static void consume(Outer o) {}

    Object unrelated() { return /*@not_enclosing*/Other.this; }
}

class Other { }

//? diag type-mismatch bad_type
//? diag static-context static_ctx
//? diag not-enclosing-class not_enclosing
//? diag not-enclosing-class sibling_local

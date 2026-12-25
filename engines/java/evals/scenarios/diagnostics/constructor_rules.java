class Main {
    int x;

    Main(boolean b) {
        { /*@block*/super(); }
    }

    Main(int i) {
        if (i > 0) /*@if*/this(true);
    }

    Main(String s) {
        try { /*@try*/super(); } finally {}
    }

    Main(long l) {
        if (l > 0) /*@ret*/return;
        super();
    }

    Main(char c) {
        class Local {
            Local() { label: /*@local*/super(); }
        }
    }

    Main(Object o) {
        System.out.println(/*@early*/this);
        this(/*@arg*/super.hashCode() > 0);
    }

    void assign(Main other) {
        /*@assign*/this = other;
        (/*@paren*/this) = other;
    }

    class Inner {
        void f(Main m) {
            /*@qualified*/Main.this = m;
        }
    }

    enum E {
        A;
        E() { /*@enum*/super(); }
    }
}
//? diag misplaced-constructor-call block
//? diag misplaced-constructor-call if
//? diag misplaced-constructor-call try
//? diag misplaced-jump ret
//? diag misplaced-constructor-call local
//? diag assign-to-final assign
//? diag assign-to-final paren
//? diag assign-to-final qualified
//? diag misplaced-constructor-call enum
//? diag static-context early
//? diag static-context arg
//? diag exact

class Main {
    int x;

    Main() {
        super();
    }

    Main(int i) {
        if (i < 0) {
            throw new IllegalArgumentException();
        }
        this();
        if (i == 0) return;
        x = i;
    }

    Main(String s) {
        Runnable r = () -> { return; };
        class Local {
            Local() { super(); }
            void f() { return; }
        }
        Object o = new Object() { void g() { return; } };
        this(s.length());
    }

    Main(double d) {
        this.x = 1;
        Runnable r = () -> {};
        this(new Object() {
            public String toString() { return this.getClass().getName() + super.toString(); }
        }.hashCode());
    }

    void f(Main other) {
        this.x = 1;
        this.x++;
        Object o = this;
        boolean same = this == other;
    }

    enum E {
        A, B(1);
        E() { this(0); }
        E(int i) {}
    }

    record R(int a) {
        R(int a, int b) {
            if (b > 0) {
                a += b;
            }
            this(a);
        }
    }

    static void use(Object o) {}

    Main(char c) {
        record Local(int a) {
            Local {
                use(this);
            }
        }
        super();
    }
}
//? diag none

//? level 25
//? diag none
class Base {
    Base(int x) { }
}

class Clean extends Base {
    final int blank;
    int plain;
    int initialized = 1;
    static int stat = 1;

    void g() { }
    static void sg() { }

    Clean(int x) {
        blank = x;
        plain = x;
        this.plain = x;
        stat = x;
        this.stat = x;
        int local = stat;
        local = local + 1;
        Base other = new Base(0);
        int h = other.hashCode();
        sg();
        final int captured = local;
        Runnable r = () -> System.out.println(captured);
        assert x > 0;
        if (x < 0) {
            throw new IllegalArgumentException();
        }
        synchronized (Clean.class) { }
        super(x);
    }
}

class Outer {
    int of = 1;

    class Inner extends Base {
        Inner(int x) {
            int y = of;
            of = x;
            int z = Outer.this.of;
            super(x);
        }
    }
}

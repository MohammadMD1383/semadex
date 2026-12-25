class Main {
    static class Direct {
        final int x;
        Direct(int n) { x = n; }
    }

    static class Delegated {
        final int x;
        Delegated() { this(1); }
        Delegated(int n) { x = n; }
    }

    static class Base {
        Base() {}
    }

    static class WithSuper extends Base {
        final int x;
        WithSuper() { super(); x = 1; }
    }
}
//? diag none

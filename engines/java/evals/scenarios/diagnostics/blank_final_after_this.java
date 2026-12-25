class Main {
    static class Repro {
        final int x;
        Repro() { this(1); /*@after_this*/x = 2; }
        Repro(int n) { x = n; }
    }

    static class SecondAssignment {
        final int x;
        SecondAssignment(int n, int m) { this(n); /*@second_after_this*/x = m; }
        SecondAssignment(int n) { x = n; }
    }
}
//? diag assign-to-final after_this
//? diag assign-to-final second_after_this
//? diag exact

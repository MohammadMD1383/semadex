class Main {
    static void mayThrow() throws Exception { }

    static class Repro {
        final int x;
        Repro() {
            try { x = 1; } catch (Exception e) { /*@catch_assign*/x = 2; }
        }
    }

    static class CleanCatchOnly {
        final int x;
        CleanCatchOnly() {
            try { mayThrow(); } catch (Exception e) { }
            x = 1;
        }
    }

    static class CleanFinally {
        final int x;
        CleanFinally() {
            try { } finally { x = 1; }
        }
    }
}

//? diag assign-to-final catch_assign
//? diag exact

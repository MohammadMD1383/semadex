class Main {
    static class E1 extends Exception {}

    static void thrower() throws E1 {}

    static {
        /*@call*/thrower();
    }

    static {
        if (System.nanoTime() > 0) {
            throw new /*@new*/E1();
        }
    }

    static {
        try {
            /*@finally*/thrower();
        } finally {
            System.out.println("finally");
        }
    }

    static {
        try {
            thrower();
        } catch (Exception e) {
            if (System.nanoTime() > 0) {
                throw /*@rethrow*/e;
            }
        }
    }

    static class Nested {
        static {
            /*@nested*/thrower();
        }
    }

    static {
        Object o = new Object() {
            static { /*@anon*/thrower(); }
        };
        System.out.println(o);
    }

    static {
        class Local {
            static { /*@local*/thrower(); }
        }
        new Local();
    }
}
//? diag unhandled-exception call
//? diag unhandled-exception new
//? diag unhandled-exception finally
//? diag unhandled-exception rethrow
//? diag unhandled-exception nested
//? diag unhandled-exception anon
//? diag unhandled-exception local
//? diag exact

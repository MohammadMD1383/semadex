class Main {
    static class E1 extends Exception {}

    static void thrower() throws E1 {}

    static {
        try {
            thrower();
        } catch (E1 e) {
            System.out.println(e);
        }
    }

    static {
        if (System.nanoTime() > 0) {
            throw new IllegalStateException();
        }
    }

    static {
        try {
            thrower();
        } catch (Exception e) {
            throw new RuntimeException(e);
        }
    }

    static <T extends Exception> void generic(T t) throws T {
        throw t;
    }

    static {
        generic(new IllegalStateException());
    }

    class Instance {
        Instance() throws E1 {}
        {
            if (System.nanoTime() > 0) {
                throw new E1();
            }
        }
    }
}
//? diag none

class Main {
    enum Mode { ON, OFF }

    private final Object lock = new Object();
    private final String name = "x";
    private final int[] numbers = {1, 2};
    private final Mode mode = Mode.ON;

    void references() {
        synchronized (lock) {
            System.out.println();
        }
        synchronized (name) {
            System.out.println();
        }
        synchronized (numbers) {
            System.out.println();
        }
        synchronized (mode) {
            System.out.println();
        }
        synchronized (this) {
            System.out.println();
        }
        synchronized (Main.class) {
            System.out.println();
        }
        synchronized (new Object()) {
            System.out.println();
        }
    }

    <T> void typeVariable(T value) {
        synchronized (value) {
            System.out.println();
        }
    }
}

//? diag none

class Main {
    boolean flag() {
        return true;
    }

    void lossy(boolean flag, int n, byte b1) {
        byte a = /*@byte*/flag ? 1 : 2;
        byte mixed = /*@mixed*/flag ? b1 : n;
        short s = /*@short*/flag ? 1 : 2;
        char c = /*@char*/flag ? 1 : 2;
        Byte boxed = /*@boxed*/flag ? 1 : 2;
        byte assign;
        assign = /*@assign*/flag ? 1 : 2;
        boolean localFlag = flag;
        byte local = /*@local*/localFlag ? 1 : 2;
        byte call = /*@call*/flag() ? 1 : 2;
        byte branch = /*@branch*/true ? n : 1;
        System.out.println("" + a + s + c + boxed + assign + local + call + branch + mixed);
    }
}
//? diag type-mismatch byte
//? diag type-mismatch mixed
//? diag type-mismatch short
//? diag type-mismatch char
//? diag type-mismatch boxed
//? diag type-mismatch assign
//? diag type-mismatch local
//? diag type-mismatch call
//? diag type-mismatch branch
//? diag exact

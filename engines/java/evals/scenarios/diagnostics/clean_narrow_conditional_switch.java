class Minimal {
    void take(byte x) {}

    void test(boolean flag, byte b) {
        take(flag ? b : (1 + 2));
    }
}

class MinimalSwitch {
    byte f(int x, byte b) {
        var v = switch (x) { case 0 -> b; default -> 3; };
        return v;
    }
}

class Variants {
    static final int INT_CONST = 1 + 2;
    static final int INT_CHAIN = INT_CONST + 1;
    static final short SHORT_CONST = 3;
    static final char CHAR_CONST = 3;

    interface Consts {
        int INTERFACE_CONST = 4;
    }

    void takeByte(byte x) {}
    void takeShort(short x) {}
    void takeChar(char x) {}

    void conditional(boolean flag, byte b, short s, char c) {
        final int local = 5;
        takeByte(flag ? b : (1 + 2));
        takeByte(flag ? b : INT_CONST);
        takeByte(flag ? b : INT_CHAIN);
        takeByte(flag ? b : Consts.INTERFACE_CONST);
        takeByte(flag ? b : Integer.SIZE);
        takeByte(flag ? b : local);
        takeByte(flag ? b : (byte) 6);
        takeShort(flag ? s : (1 + 2));
        takeShort(flag ? s : INT_CONST);
        takeShort(flag ? s : SHORT_CONST);
        takeChar(flag ? c : (1 + 2));
        takeChar(flag ? c : CHAR_CONST);
        byte b1 = flag ? b : 3;
        short s1 = flag ? s : 3;
        char c1 = flag ? c : 3;
    }

    void switchExpressions(int x, byte b, short s, char c) {
        var v1 = switch (x) { case 0 -> b; default -> 3; };
        var v2 = switch (x) { case 0 -> b; default -> INT_CONST; };
        var v3 = switch (x) { case 0 -> b; case 1 -> 4; default -> 5; };
        var v4 = switch (x) { case 0 -> s; default -> 3; };
        var v5 = switch (x) { case 0 -> c; default -> 3; };
        var v6 = switch (x) { case 0 -> b; default -> SHORT_CONST; };
        var v7 = switch (x) { case 0 -> b; default -> CHAR_CONST; };
        var v8 = switch (x) { case 0 -> 3; default -> b; };
        var v9 = switch (x) { case 0 -> b; default -> (1 + 2); };
        byte b1 = switch (x) { case 0 -> b; default -> 3; };
        short s1 = switch (x) { case 0 -> s; default -> 3; };
        char c1 = switch (x) { case 0 -> c; default -> 3; };
    }
}
//? diag none

class Main {
    static final int BIG = 1000;
    static final int SMALL = 3;
    static final long LONG_CONST = 3;
    static final Integer BOXED = 3;

    void take(byte x) {}

    void conditional(boolean flag, byte b, int n) {
        /*@big_arg*/take(flag ? b : 1000);
        /*@big_field*/take(flag ? b : BIG);
        /*@long_field*/take(flag ? b : LONG_CONST);
        /*@boxed*/take(flag ? b : BOXED);
        /*@var*/take(flag ? b : n);
        byte a = flag ? /*@big_assign*/1000 : 2;
        byte a2 = flag ? /*@field_assign*/BIG : 2;
        short s = flag ? /*@big_short*/40000 : 2;
        char c = flag ? /*@big_char*/70000 : 2;
        char c2 = flag ? /*@byte_char*/b : 3;
        byte ok = flag ? b : SMALL;
    }

    byte switchExpression(int x, byte b) {
        var v = switch (x) { case 0 -> b; default -> 1000; };
        return /*@switch_ret*/v;
    }
}
//? diag argument-mismatch big_arg
//? diag argument-mismatch big_field
//? diag argument-mismatch long_field
//? diag argument-mismatch boxed
//? diag argument-mismatch var
//? diag type-mismatch big_assign
//? diag type-mismatch field_assign
//? diag type-mismatch big_short
//? diag type-mismatch big_char
//? diag type-mismatch byte_char
//? diag type-mismatch switch_ret
//? diag exact

class Main {
    void bad(String s) {
        String a = /*@string*/~0;
        int b = /*@narrow*/~0L;
        int c = /*@double*/~1.5;
        boolean d = /*@boolean*/~true;
        String e = /*@ref*/~"x";
        float f = /*@float*/~1.5f;
        String g = /*@paren*/(~0);
        System.out.println("" + s + a + b + c + d + e + f + g);
    }

    void ok(long l, char ch, short sh, byte by, Integer boxed, Long boxedLong) {
        int a = ~0;
        long b = ~0L;
        int c = ~(byte) 1;
        int d = ~Integer.valueOf(1);
        long e = ~1L;
        long f = ~boxedLong;
        int g = ~boxed;
        int h = ~ch;
        int i = ~sh;
        int j = ~by;
        long k = ~l;
        Object o = ~0;
        Integer box = ~0;
        Number num = ~0;
        byte small = ~0;
        System.out.println("" + a + b + c + d + e + f + g + h + i + j + k + o + box + num + small);
    }
}
//? diag type-mismatch string
//? diag type-mismatch narrow
//? diag bad-operand double
//? diag bad-operand boolean
//? diag bad-operand ref
//? diag bad-operand float
//? diag type-mismatch paren
//? diag exact

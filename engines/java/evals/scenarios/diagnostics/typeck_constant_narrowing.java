class Main {
    void constants() {
        byte e1 = /*@b1*/1 + 1000;
        byte e2 = /*@b2*/(1 + 1000);
        byte e3 = /*@b3*/128 * 2;
        short e4 = /*@s1*/40000 + 1;
        char e5 = /*@c1*/300 + 70000;
        char e6 = /*@c2*/-1;
        byte e7 = /*@b4*/~128;
        byte e8 = /*@b5*/(int) 128;
        byte e9 = /*@b6*/-(-128) + 1;
        byte e10 = /*@b7*/1 << 7;
        short e11 = /*@s2*/1 << 15;
        char e12 = /*@c3*/1 << 16;
        byte e13 = /*@b8*/200 - 100 + 100;
        char e14 = /*@c4*/(char) 65535 + 1;
        final int big = 200;
        byte e15 = /*@b9*/big;
        final int small = 100;
        byte e16 = /*@b10*/small + 100;
    }
}
//? diag type-mismatch b1
//? diag type-mismatch b2
//? diag type-mismatch b3
//? diag type-mismatch s1
//? diag type-mismatch c1
//? diag type-mismatch c2
//? diag type-mismatch b4
//? diag type-mismatch b5
//? diag type-mismatch b6
//? diag type-mismatch b7
//? diag type-mismatch s2
//? diag type-mismatch c3
//? diag type-mismatch b8
//? diag type-mismatch c4
//? diag type-mismatch b9
//? diag type-mismatch b10
//? diag exact

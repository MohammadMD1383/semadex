class Main {
    void f() {
        Integer i = 1;
        i += /*@i_long*/1L;
        i += /*@i_double*/1.5;
        i &= /*@i_and_long*/1L;
        Long l = 1L;
        l += /*@l_double*/1.5;
        Short sh = 1;
        sh += /*@short_int*/1;
        Byte by = 1;
        by += /*@byte_int*/1;
        Character ch = 'a';
        ch += /*@char_int*/1;
    }
}
//? diag type-mismatch i_long
//? diag type-mismatch i_double
//? diag type-mismatch i_and_long
//? diag type-mismatch l_double
//? diag type-mismatch short_int
//? diag type-mismatch byte_int
//? diag type-mismatch char_int
//? diag exact

class Main {
    boolean bad(Integer i, int[] p, String[] s, long[] l,
                Object[] oa, int[][] grid, long[][] other, String text) {
        boolean a = /*@wrapper*/i == p;
        boolean b = /*@reversed*/p == i;
        boolean c = /*@prim_ref*/p == s;
        boolean d = /*@prim_prim*/p == l;
        boolean e = /*@class_array*/text == p;
        boolean f = /*@ref_prim*/oa == p;
        boolean g = /*@nested*/grid == other;
        return a | b | c | d | e | f | g;
    }
}
//? diag bad-operand wrapper
//? diag bad-operand reversed
//? diag bad-operand prim_ref
//? diag bad-operand prim_prim
//? diag bad-operand class_array
//? diag bad-operand ref_prim
//? diag bad-operand nested
//? diag exact

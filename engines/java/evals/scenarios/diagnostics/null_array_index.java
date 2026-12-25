// `null` cannot be converted to int: javac rejects it as an array index and as
// an array dimension ("incompatible types: <null> cannot be converted to int").
// Other wrong index types (double, boolean) are still reported, while integral
// indexes (int/byte/short/char/Integer) and unresolved/erased expressions stay clean.
class Main {
    void rejected(int[] a) {
        a[/*@null_index*/null] = 1;
        Object o = new int[/*@null_length*/null];
        a[/*@double_index*/1.5] = 2;
        a[/*@boolean_index*/true] = 3;
        System.out.println(o);
    }

    void accepted(int[] a, byte b, short s, char c, Integer boxed) {
        a[0] = 1;
        a[b] = 2;
        a[s] = 3;
        a[c] = 4;
        a[boxed] = 5;
        int[] sized = new int[1];
        int[] sized2 = new int[b];
        System.out.println("" + a.length + sized.length + sized2.length);
    }

    static class Erased<T> {
        T value;
        int read(int[] a) {
            return a[value];   // index type is an unresolved type variable
        }
    }
}
//? diag type-mismatch null_index
//? diag type-mismatch null_length
//? diag type-mismatch double_index
//? diag type-mismatch boolean_index
//? diag exact

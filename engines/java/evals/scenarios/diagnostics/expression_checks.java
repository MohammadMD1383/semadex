import java.util.Arrays;

class Main {
    static <T> T[] id(T[] x) { return x; }

    void nullFor() {
        for (int i : /*@n1*/null) { }
    }

    void cStyleDeclarator() {
        int a[], b;
        b = /*@n2*/new int[1];
    }

    void arrayClone() {
        String[] s3 = /*@n3*/new int[] {1}.clone();
        String s = /*@n4*/new int[] {2}.clone();
    }

    void genericResult() {
        long[] c3 = /*@n5*/id(new int[] {1});
        int[] c4 = /*@n6*/id(new int[] {2});
        long[] c5 = /*@n7*/Arrays.copyOf(new int[] {1}, 2);
    }

    void assignmentConditions(int x, String s, boolean b) {
        if (/*@n8*/x = 1) { }
        while (/*@n9*/x = 2) ;
        do { } while (/*@n10*/x = 3);
        for (; /*@n11*/x = 4; ) { }
        while (/*@n12*/s = "a") { }
        if (b = true) { }
    }

    void nullCasts() {
        int f = (int) /*@n13*/null;
        double g = (double) /*@n14*/null;
    }
}
//? diag type-mismatch n1
//? diag type-mismatch n2
//? diag type-mismatch n3
//? diag type-mismatch n4
//? diag type-mismatch n5
//? diag type-mismatch n6
//? diag type-mismatch n7
//? diag type-mismatch n8
//? diag type-mismatch n9
//? diag type-mismatch n10
//? diag type-mismatch n11
//? diag type-mismatch n12
//? diag type-mismatch n13
//? diag type-mismatch n14
//? diag exact
//? diag only type-mismatch

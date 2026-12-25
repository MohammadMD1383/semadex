// 赋值和局部类作用域的 javac 对照（#436、#438、#439、#440）。
record R(int... xs) { }

class Use {
    int arrayToInt = /*@array_to_int*/new int[]{1};
    int accessorToInt = /*@accessor_to_int*/new R(1).xs();

    void arrayValue(int[] xs, int[][] grid) {
        int a = /*@local_array_to_int*/xs;
        int b = /*@element_array_to_int*/grid[0];
        long c = /*@int_array_to_long*/new int[]{1};
        String d = /*@int_array_to_string*/new int[]{1};
    }

    void localClassBeforeDecl() {
        new /*@local_class_before*/L();
        class L { }
    }

    void localClassExtendsLater() {
        class A extends /*@extends_before*/B { }
        class B { }
    }

    void localClassSameAsEnclosing() {
        class /*@local_class_conflict*/Use { }
    }
}
//? diag type-mismatch array_to_int
//? diag type-mismatch accessor_to_int
//? diag type-mismatch local_array_to_int
//? diag type-mismatch element_array_to_int
//? diag type-mismatch int_array_to_long
//? diag type-mismatch int_array_to_string
//? diag unresolved-type local_class_before
//? diag unresolved-type extends_before
//? diag duplicate-class local_class_conflict
//? diag exact

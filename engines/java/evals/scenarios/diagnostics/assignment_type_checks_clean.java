// 和 assignment_type_checks.java 对应的合法写法：javac 接受，不能误报。
record R(int... xs) { }

class Other { }

class Use {
    int L;
    int[] array = new int[]{1};
    Object object = new int[]{1};
    Cloneable cloneable = new int[]{1};
    java.io.Serializable serializable = new int[]{1};
    int fromAccessor = new R(1).xs()[0];

    void arrayValues(int[] xs, int[][] grid) {
        int[] a = new int[]{1};
        int b = xs[0];
        int c = grid[0][0];
        Object d = grid;
        long[] e = new long[]{1};
    }

    void localClassAfterDecl() {
        class L { }
        new L();
        L l = new L();
        l.toString();
    }

    void localClassHierarchy() {
        class B { }
        class A extends B { }
        class C { void m() { A a = null; B b = null; a.toString(); b.toString(); } }
    }

    void localClassNamedLikeFieldOrOtherTopLevelClass() {
        class L { }
        class Other { }
        new L();
        new Other();
    }

    void localClassInsideLaterClassBody() {
        class B { }
        class A { B b; }
        new A().toString();
    }
}
//? diag none

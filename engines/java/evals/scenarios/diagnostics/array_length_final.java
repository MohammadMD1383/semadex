class Main {
    void assign() {
        int[] a = new int[1];
        a./*@assign*/length = 3;
    }

    void compound() {
        int[] a = new int[1];
        a./*@compound*/length += 1;
    }

    void increment() {
        int[] a = new int[1];
        a./*@increment*/length++;
    }

    void decrement() {
        int[] a = new int[1];
        --a./*@decrement*/length;
    }

    // 只读 length、写数组元素都是合法的，不能误报
    void clean() {
        int[] a = new int[2];
        int n = a.length;
        System.out.println(n);
        a[0] = 1;
        a[0] += n;
        a[0]++;
    }
}
//? diag assign-to-final assign
//? diag assign-to-final compound
//? diag assign-to-final increment
//? diag assign-to-final decrement
//? diag exact

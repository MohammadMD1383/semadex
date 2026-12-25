class Main {
    void valid(boolean flag, Integer boxed) {
        long a = (long) (flag ? 1 : 2);
        Object b = (Object) (flag ? 1 : 2);
        Number c = (Number) (flag ? 1 : 2);
        int d = (int) (flag ? 1 : 2);
        Integer e = (Integer) (flag ? 1 : 2);
        boolean f = (boolean) (flag ? true : false);
        Object g = (Object) (flag ? "x" : "y");
        String h = (String) (flag ? null : "x");
        long i = (long) (flag ? boxed : 1);
        System.out.println(a + "" + b + c + d + e + f + g + h + i);
    }
}
//? diag none

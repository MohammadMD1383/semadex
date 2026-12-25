class Main {
    void invalid(boolean flag) {
        String a = (String) /*@c1*/(flag ? 1 : 2);
        Integer b = (Integer) /*@c2*/(flag ? "x" : "y");
        System.out.println(a + "" + b);
    }
}
//? diag type-mismatch c1
//? diag type-mismatch c2
//? diag exact

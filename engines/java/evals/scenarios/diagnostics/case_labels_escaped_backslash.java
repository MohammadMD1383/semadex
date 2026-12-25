class Main {
    void f(Object o) {
        String s = "\u005c\\u005c"; switch (o) { case default -> {} } //";
    }
}
//? diag none

class Main {
    void escapedNewlineInComment() {
        int x = 0;
        x++;
        // \u005c\\\u000a Runnable r = () -> System.out.println(x);
        // \uD800\\\u000a Runnable s = () -> System.out.println(x);
    }
}
//? diag none

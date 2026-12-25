class Main {
    void f(Object o, java.util.List<String> list) {
        (/*@receiver*/() -> {}).run();
        Runnable m = (/*@methodref*/() -> {})::run;
        Object a = (/*@index*/() -> 1)[0];
        boolean b = (/*@instanceof*/() -> 1) instanceof Object;
        int x = -(/*@unary*/() -> 1);
        int y = 1 + (/*@binary*/() -> 1);
        String s = "" + (/*@concat*/() -> 1);
        synchronized (/*@lock*/() -> {}) {}
        switch (/*@selector*/() -> 1) { default: }
        for (Object e : /*@iterable*/() -> 1) {}
        throw /*@throw*/() -> {};
    }
}
//? diag misplaced-lambda receiver
//? diag misplaced-lambda methodref
//? diag misplaced-lambda index
//? diag misplaced-lambda instanceof
//? diag misplaced-lambda unary
//? diag misplaced-lambda binary
//? diag misplaced-lambda concat
//? diag misplaced-lambda lock
//? diag misplaced-lambda selector
//? diag misplaced-lambda iterable
//? diag misplaced-lambda throw
//? diag exact

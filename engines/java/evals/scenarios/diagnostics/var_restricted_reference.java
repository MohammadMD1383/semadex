class Refs {
    /*@ret*/var<String> list() { return null; }

    void fail() throws /*@throws*/var {}

    void body() {
        /*@local*/var<String> typed = null;
        Object made = new /*@new*/var();
        Object array = new /*@newarr*/var[1];
        System.out.println(typed + " " + made + " " + array);
    }
}
//? diag illegal-var ret
//? diag illegal-var throws
//? diag illegal-var local
//? diag illegal-var new
//? diag illegal-var newarr
//? diag only illegal-var
//? diag exact

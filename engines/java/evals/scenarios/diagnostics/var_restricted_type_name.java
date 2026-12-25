class /*@cls*/var {}

interface Outer {
    enum /*@enm*/var { A }
}

class Holder</*@tparam*/var> {
    class /*@inner*/var {}

    </*@mtparam*/var> void generic() {}

    void body() {
        record /*@local*/var(int a) {}
    }
}
//? diag illegal-var cls
//? diag illegal-var enm
//? diag illegal-var tparam
//? diag illegal-var inner
//? diag illegal-var mtparam
//? diag illegal-var local
//? diag only illegal-var
//? diag exact

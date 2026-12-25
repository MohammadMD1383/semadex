class Main {
    static final int CONST = 1;
    int field = 2;

    void f(int n, int param) {
        int local = 1;
        final int fin = 2;
        switch (n) {
            case /*@local*/local:
                break;
            case /*@param*/param:
                break;
            case /*@field*/field:
                break;
            case CONST:
                break;
            case fin:
                break;
            case 1 + 2:
                break;
            default:
                break;
        }
        switch (n) {
            case /*@binary*/local + 1:
                break;
            default:
                break;
        }
    }
}
//? diag non-constant-case-label local
//? diag non-constant-case-label param
//? diag non-constant-case-label field
//? diag non-constant-case-label binary
//? diag only non-constant-case-label
//? diag exact

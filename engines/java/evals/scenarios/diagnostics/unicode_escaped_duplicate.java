// Two spellings of one name in the same scope are a duplicate declaration.
class Main {
    void run() {
        int x = 1;
        int /*@dup*/\u0078 = 2;
        x++;
    }
}
//? diag duplicate-variable dup
//? diag exact

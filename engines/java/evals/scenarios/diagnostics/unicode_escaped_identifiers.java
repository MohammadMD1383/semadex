// JLS 3.3: an identifier written with a Unicode escape names the same symbol as its translated spelling.
class Main {
    static int \u0061bc = 1;

    static void \u0066oo() {}

    int run() {
        int plain = 2;
        int sum = abc + \u0070lain;
        \u0066oo();
        foo();
        return sum;
    }
}
//? diag none

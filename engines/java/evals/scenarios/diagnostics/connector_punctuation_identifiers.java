// Unicode connector punctuation (Pc) is a Java identifier character, so these names lex as identifiers.
class Main {
    private String prop‿;

    String prop() {
        return prop‿;
    }

    void prop_⁀(String p) {
        prop‿ = p;
    }

    int run() {
        int a⁔b = 1, ＿ = 2, ‿start = 3, c︳︴﹍﹎﹏ = 4;
        prop_⁀("x");
        return a⁔b + ＿ + ‿start + c︳︴﹍﹎﹏ + prop().length();
    }
}
//? diag none

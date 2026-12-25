class Main {
    void f(int n) {
        switch (n) {
            default:
                break;
            /*@second*/default:
                break;
        }
        int x = switch (n) {
            case 1 -> 1;
            default -> 2;
            /*@expr*/default -> 3;
        };
        System.out.println(x);
    }
}
//? diag duplicate-case-label second
//? diag duplicate-case-label expr
//? diag only duplicate-case-label
//? diag exact

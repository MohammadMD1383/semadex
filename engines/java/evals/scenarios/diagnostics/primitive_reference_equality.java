interface Marker {}

class Base {}

final class Leaf {}

class Main {
    void compare(int i, Object o, Comparable<String> comparable, Number number,
                 Marker marker, Base base, Leaf leaf, String text, Boolean boxedBoolean) {
        boolean a = /*@object*/i == o;
        boolean b = /*@interface*/i == comparable;
        boolean c = /*@number*/i == number;
        boolean d = /*@marker*/i == marker;
        boolean e = /*@base*/i == base;
        boolean f = /*@leaf*/i == leaf;
        boolean g = /*@string*/i == text;
        boolean h = /*@boolean_wrapper*/i == boxedBoolean;
        boolean j = /*@reversed*/o == i;
        boolean k = /*@null*/i == null;
        System.out.println("" + a + b + c + d + e + f + g + h + j + k);
    }
}
//? diag bad-operand object
//? diag bad-operand interface
//? diag bad-operand number
//? diag bad-operand marker
//? diag bad-operand base
//? diag bad-operand leaf
//? diag bad-operand string
//? diag bad-operand boolean_wrapper
//? diag bad-operand reversed
//? diag bad-operand null
//? diag exact

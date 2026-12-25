//? level 21
class RecordPatterns {
    record Point(int x, int y) { }
    record Line(Point a, Point b) { }
    record Box<T>(T v) { }

    void f(Object o, Box<String> b) {
        boolean a = o instanceof /*@arity*/Point(int x);
        boolean c = o instanceof Point(/*@component*/String x, int y);
        boolean d = o instanceof Line(Point(int x, int /*@duplicate*/x), Point p);
        boolean e = "x" instanceof /*@selector*/Point(int x, int y);
        boolean g = b instanceof Box(/*@generic*/Integer i);
        boolean h = b instanceof /*@typeargs*/Box<Integer>(var v);
        System.out.println("" + a + c + d + e + g + h);
    }
}
//? diag invalid-pattern arity
//? diag type-mismatch component
//? diag duplicate-variable duplicate
//? diag type-mismatch selector
//? diag type-mismatch generic
//? diag type-mismatch typeargs
//? diag exact

//? level 21
class RecordPatternsClean {
    record Point(int x, int y) { }
    record Line(Point a, Point b) { }
    record Box<T>(T v) { }

    void f(Object o, Box<String> b, Line line, Box<? extends Number> n) {
        if (o instanceof Point(int x, int y)) { }
        if (o instanceof Point(var x, var y)) { }
        if (line instanceof Line(Point(int x, int y), Point p)) { }
        if (line instanceof Line(Point(var x, int y), var p)) { }
        if (b instanceof Box(var v)) { }
        if (b instanceof Box<String>(String s)) { }
        if (b instanceof Box<? extends CharSequence>(CharSequence s)) { }
        if (n instanceof Box(Number x)) { }
    }
}
//? diag none

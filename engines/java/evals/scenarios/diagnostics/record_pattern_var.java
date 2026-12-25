class Main {
    record Point(int x, int y) {}

    record Line(Point from, Point to) {}

    void varType(Object o) {
        if (o instanceof Line(/*@var*/var(var x, var y), var to)) {
            System.out.println(to);
        }
        switch (o) {
            case Line(Point from, /*@case*/var(int x, int y)) -> {}
            default -> {}
        }
    }
}
//? diag invalid-pattern var
//? diag invalid-pattern case
//? diag exact

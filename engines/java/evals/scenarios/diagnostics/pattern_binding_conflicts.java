class Main {
    record Pair(Object first, Object second) {}

    void and(Object a, Object b) {
        if (a instanceof String k && b instanceof Integer /*@and*/k) {}
    }

    void or(Object a, Object b) {
        if (a instanceof String k /*@or*/|| b instanceof Integer k) {}
    }

    void negated(Object a, Object b) {
        if (!(a instanceof String k) || !(b instanceof Integer /*@notOr*/k)) {}
        if (!(a instanceof String j) /*@notAnd*/&& !(b instanceof Integer j)) {}
    }

    void conditional(Object a, Object b) {
        boolean x = a instanceof String k ? b instanceof Integer /*@then*/k : false;
        boolean y = a instanceof String j /*@else*/? true : b instanceof Integer j;
    }

    void record(Object o) {
        if (o instanceof Pair(String k, String /*@record*/k)) {}
    }

    void guard(Object a, Object b) {
        switch (a) {
            case String k when b instanceof Integer /*@guard*/k -> {}
            case Integer k when !(b instanceof Long /*@guardNot*/k) -> {}
            case Pair(String k, String /*@caseRecord*/k) -> {}
            default -> {}
        }
    }

    void lines(Object a, Object b, Object c) {
        if ((a instanceof String k && b instanceof String j)
                && c instanceof Integer /*@outer*/k) {}
    }
}
//? diag duplicate-variable and
//? diag duplicate-variable or
//? diag duplicate-variable notOr
//? diag duplicate-variable notAnd
//? diag duplicate-variable then
//? diag duplicate-variable else
//? diag duplicate-variable record
//? diag duplicate-variable guard
//? diag duplicate-variable guardNot
//? diag duplicate-variable caseRecord
//? diag duplicate-variable outer
//? diag exact

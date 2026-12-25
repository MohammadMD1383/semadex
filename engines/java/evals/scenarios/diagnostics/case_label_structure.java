class Main {
    void nullThenConstant(Integer i) {
        switch (i) {
            case null, /*@nullconst*/1 -> {}
            default -> {}
        }
    }

    void constantThenNull(Integer i) {
        switch (i) {
            case 1, /*@constnull*/null -> {}
            default -> {}
        }
    }

    void nullDefaultMore(Integer i) {
        switch (i) {
            case 1 -> {}
            case null, default, /*@third*/2 -> {}
        }
    }

    void twoBindings(Object o) {
        switch (o) {
            case String s, /*@two*/Integer i -> {}
            default -> {}
        }
    }

    void guardFalse(Object o) {
        switch (o) {
            case String s when /*@false*/false -> {}
            case Integer i when /*@notTrue*/(!true) -> {}
            default -> {}
        }
    }

    void fallOutOfPattern(Object o) {
        switch (o) {
            case /*@from*/String s:
            default:
                break;
        }
    }

    void fallIntoPattern(Object o) {
        switch (o) {
            case null:
            case /*@into*/Object obj:
                break;
        }
    }

    void statementsFallIntoPattern(Object o) {
        switch (o) {
            case Integer i when i > 0:
                System.out.println(i);
            case /*@intoAfter*/String s:
                break;
            default:
                break;
        }
    }
}
//? diag invalid-case-label nullconst
//? diag invalid-case-label constnull
//? diag invalid-case-label third
//? diag invalid-case-label two
//? diag invalid-case-label false
//? diag invalid-case-label notTrue
//? diag invalid-case-label from
//? diag invalid-case-label into
//? diag invalid-case-label intoAfter
//? diag exact

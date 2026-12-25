class Direct {
    Direct() {
        /*@direct*/this();
    }
}

class Indirect {
    Indirect() {
        this(1);
    }

    Indirect(int x) {
        /*@indirect*/this();
    }
}
//? diag infinite-recursion direct
//? diag infinite-recursion indirect
//? diag only infinite-recursion
//? diag exact

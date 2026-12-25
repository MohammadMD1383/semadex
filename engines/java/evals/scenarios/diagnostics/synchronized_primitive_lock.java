class Main {
    int count;

    void primitives() {
        synchronized (/*@int*/1) {
            count++;
        }
        synchronized (/*@bool*/true) {
            count++;
        }
        synchronized (/*@long*/2L) {
            count++;
        }
    }
}

//? diag type-mismatch int
//? diag type-mismatch bool
//? diag type-mismatch long
//? diag exact

class Main {
    int returnOut(int i) {
        return switch (i) {
            case 0: /*@ret*/return -1;
            default: yield 0;
        };
    }

    int breakOut(int i) {
        OUT:
        while (true) {
            return switch (i) {
                case 0 -> {
                    /*@brk*/break OUT;
                }
                default -> 0;
            };
        }
        return -1;
    }

    int unlabeledBreak(int i) {
        return switch (i) {
            case 0 -> {
                /*@brk2*/break;
            }
            default -> 0;
        };
    }

    int continueOut(int i) {
        while (true) {
            int r = switch (i) {
                default -> {
                    switch (i) {
                        case 1:
                            /*@cont*/continue;
                    }
                    yield 1;
                }
            };
            return r;
        }
    }

    void yieldOutside() {
        while (true) {
            /*@yield*/yield 1 + 1;
        }
    }

    void yield(int i) {}

    void yieldQualify() {
        /*@qualify*/yield(1);
    }

    int yieldInLambda(int i) {
        return switch (i) {
            default -> {
                Runnable r = () -> {
                    /*@lambda*/yield 2;
                };
                yield 1;
            }
        };
    }

    enum E {}

    String empty(E e) {
        return /*@empty*/switch (e) {
        };
    }

    String noResult(int i) {
        return /*@noresult*/switch (i) {
            default -> throw new AssertionError();
        };
    }

    int noResultNested(int i, int j) {
        return /*@nested*/switch (i) {
            default -> {
                int x = switch (j) {
                    default -> {
                        yield 1;
                    }
                };
                throw new IllegalStateException(String.valueOf(x));
            }
        };
    }

    void mixing(int i) {
        switch (i) {
            case 0:
                break;
            /*@mix*/case 1 -> System.out.println();
        }
    }
}
//? diag misplaced-jump ret
//? diag misplaced-jump brk
//? diag misplaced-jump brk2
//? diag misplaced-jump cont
//? diag misplaced-jump yield
//? diag misplaced-jump qualify
//? diag misplaced-jump lambda
//? diag invalid-switch empty
//? diag invalid-switch noresult
//? diag invalid-switch nested
//? diag invalid-switch mix
//? diag exact

import java.util.function.IntConsumer;
import java.util.function.IntSupplier;

class Main {
    static final boolean FOREVER = true;

    int yieldThroughSwitchStatement(int a, int b) {
        return switch (a) {
            default -> {
                switch (b) {
                    case 1:
                        yield 3;
                }
                yield 4;
            }
        };
    }

    int jumpsInside(int a) {
        return switch (a) {
            case 1 -> {
                for (int i = 0; i < 3; i++) {
                    if (i == a) break;
                    continue;
                }
                yield 1;
            }
            case 2 -> {
                L: {
                    if (a > 0) break L;
                }
                yield 2;
            }
            case 3 -> {
                M:
                for (;;) {
                    switch (a) {
                        case 1:
                            break M;
                        default:
                            continue M;
                    }
                }
                yield 3;
            }
            default -> {
                switch (a) {
                    case 4:
                        break;
                }
                yield 0;
            }
        };
    }

    int returnsInNestedBodies(int a) {
        return switch (a) {
            default -> {
                Runnable r = () -> {
                    return;
                };
                IntSupplier s = () -> {
                    return 2;
                };
                class Local {
                    int m() {
                        return 1;
                    }
                }
                Object o = new Object() {
                    int g() {
                        return switch (a) {
                            default -> {
                                yield 1;
                            }
                        };
                    }
                };
                yield s.getAsInt() + new Local().m();
            }
        };
    }

    int cannotComplete(int a, boolean c) {
        return switch (a) {
            case 1 -> {
                if (c) yield 1;
                else yield 2;
            }
            case 2 -> {
                try {
                    yield 1;
                } finally {
                    System.out.println();
                }
            }
            case 3 -> {
                synchronized (this) {
                    yield 3;
                }
            }
            case 4 -> {
                do {
                    yield 1;
                } while (c);
            }
            case 5 -> {
                for (;;) {
                }
            }
            case 6 -> {
                while (FOREVER) {
                }
            }
            case 7 -> {
                switch (a) {
                    default:
                        yield 1;
                }
            }
            case 8 -> throw new IllegalStateException();
            default -> {
                L: {
                    yield 2;
                }
            }
        };
    }

    int groups(int a) {
        return switch (a) {
            case 1:
                a++;
            default:
                throw new IllegalStateException();
            case 2:
            case 3:
                yield 3;
            case 4: {
                yield 4;
            }
        };
    }

    int yieldForms(int a) {
        return switch (a) {
            case 1 -> {
                yield -1;
            }
            case 2 -> {
                int yield = 0;
                yield yield;
            }
            default -> {
                yield (3);
            }
        };
    }

    static void yield(int x) {}

    IntConsumer ref = Main::yield;

    void yieldAsName() {
        int yield = 1;
        yield = 2;
        yield++;
        yield += 3;
        int[] array = new int[2];
        array[0] = yield;
        Main.yield(yield);
        Thread.yield();
        String text = "a";
        text.length();
        outer:
        for (;;) {
            break outer;
        }
    }

    void breakToOuterSwitchStatement(int a) {
        switch (a) {
            case 0:
                int y = switch (a) {
                    case 1 -> {
                        break;
                    }
                    default -> 2;
                };
                System.out.println(y);
        }
    }

    void breakFromLoopHeader(int a, java.util.List<String> names) {
        switch (a) {
            case 0:
                while (switch (a) {
                    case 1 -> {
                        break;
                    }
                    default -> false;
                }) {
                }
            case 1:
                for (String name : switch (a) {
                    case 2 -> {
                        break;
                    }
                    default -> names;
                }) {
                    System.out.println(name);
                }
        }
    }

    sealed interface Shape permits Circle, Square {}

    record Circle() implements Shape {}

    record Square() implements Shape {}

    int flowThatIsNotModelled(int a, Shape shape) {
        return switch (a) {
            case 1 -> {
                while (true) {
                    while (true) {
                        break;
                    }
                }
            }
            case 2 -> {
                do {
                    try {
                        break;
                    } finally {
                        throw new IllegalStateException();
                    }
                } while (false);
            }
            case 3 -> {
                switch (shape) {
                    case Circle c -> {
                        yield 1;
                    }
                    case Square s -> {
                        yield 2;
                    }
                }
            }
            default -> {
                L:
                try {
                    break L;
                } finally {
                    yield 4;
                }
            }
        };
    }

    void arrowStatements(int a) {
        switch (a) {
            case 1 -> {
            }
            default -> {
            }
        }
        for (int i = 0; i < 3; i++) {
            switch (a) {
                case 1 -> {
                    continue;
                }
                default -> {
                    break;
                }
            }
        }
    }
}
//? diag none

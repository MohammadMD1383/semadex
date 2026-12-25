class Main {
    enum Color { RED, GREEN }

    sealed interface Shape permits Circle, Square {}

    record Circle(double r) implements Shape {}

    record Square(double side) implements Shape {}

    static final boolean ENABLED = true;

    void nullAndDefault(Object o, Integer i) {
        switch (o) {
            case null, default -> {}
        }
        switch (o) {
            case null, default:
                break;
        }
        switch (i) {
            case 1, 2 -> {}
            case null, default -> {}
        }
    }

    void unnamedAndGuards(Object o) {
        switch (o) {
            case String _, Integer _ -> {}
            case Long l when l > 0 -> {}
            case Long l -> {}
            case Circle(double r) when r > 1 && ENABLED -> {}
            case Circle(var r) -> {}
            default -> {}
        }
    }

    void statementGroups(Object o) {
        switch (o) {
            case String s:
                System.out.println(s);
                break;
            case Integer i when i > 0:
                break;
            case Integer i:
                System.out.println(i);
            default:
                System.out.println();
        }
        switch (o) {
            case String _:
            case Integer _:
                System.out.println();
                break;
            default:
                break;
        }
        switch (o) {
            case Long l when o instanceof Number n:
                System.out.println(n);
                break;
            case String s:
                return;
            case Double d:
                throw new IllegalStateException(d.toString());
            case Float f:
                if (f > 0) {
                    break;
                } else {
                    return;
                }
            case Short s:
                break;
            default:
                break;
        }
    }

    void sealedSwitch(Shape shape) {
        switch (shape) {
            case Circle c -> {}
            case Square s -> {}
        }
    }

    void constantsOnConstantSelectors(int i, Integer boxed, Character c, String s, Color color, byte b) {
        switch (i) {
            case 1, 2 -> {}
            default -> {}
        }
        switch (boxed) {
            case -1 -> {}
            case null -> {}
            default -> {}
        }
        switch (c) {
            case 'a' -> {}
            default -> {}
        }
        switch (s) {
            case "a", "b" -> {}
            default -> {}
        }
        switch (color) {
            case RED -> {}
            case GREEN -> {}
        }
        switch (b) {
            case 1 -> {}
            default -> {}
        }
    }

    void enumConstantsInPatternSwitch(Object o, Color color) {
        switch (o) {
            case Color.RED -> {}
            default -> {}
        }
        Object selected = color;
        switch (selected) {
            case Color c when c == Color.GREEN -> {}
            default -> {}
        }
    }

    Integer count;

    void bindingNamedLikeField(Object o) {
        switch (o) {
            case CharSequence count:
                break;
            default:
                int n = switch (count) {
                    case 1 -> 1;
                    default -> 0;
                };
                break;
        }
    }

    void localClassDeclaredLater(String s) {
        switch (s) {
            case "a" -> {}
            default -> {}
        }
        class String {}
    }

    <T extends CharSequence> void typeVariable(T value) {
        switch (value) {
            case String s -> {}
            default -> {}
        }
    }
}
//? diag none

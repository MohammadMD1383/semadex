class Clean {
    static final int CONST = 1;
    int field;

    Clean() {
        super();
    }

    Clean(int x) {
        this();
    }

    enum Color { RED, GREEN }

    int f(int n) {
        final int fin = 2;
        switch (n) {
            case CONST:
            case fin:
            case 1 + 2:
            default:
                break;
        }
        switch (Color.RED) {
            case RED:
                break;
            default:
                break;
        }
        return field;
    }
}
//? diag none

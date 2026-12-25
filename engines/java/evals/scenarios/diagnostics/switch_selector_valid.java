class Main {
    enum Color { RED, GREEN }

    void valid(int i, char c, Integer boxed, String s, Color color, byte b, short sh) {
        switch (i) {
            case 1:
                break;
        }
        switch (c) {
            case 'a':
                break;
        }
        switch (boxed) {
            case 1:
                break;
        }
        switch (s) {
            case "a":
                break;
        }
        switch (color) {
            case RED:
                break;
        }
        switch (b) {
            case 1:
                break;
        }
        switch (sh) {
            case 1:
                break;
        }
    }

    int pattern(Object o) {
        return switch (o) {
            case String s -> 1;
            default -> 0;
        };
    }
}
//? diag none

class Main {
    String lastGroupEmpty(int i) {
        return switch (i) {
            case 0: yield "";
            default:
        /*@groups*/};
    }

    String emptyRule(int i) {
        return switch (i) {
            case 0 -> {/*@rule*/}
            default -> "";
        };
    }

    String ifWithoutElse(int i, boolean b) {
        return switch (i) {
            case 0 -> {
                if (b) {
                    yield "a";
                }
            /*@ifrule*/}
            default -> "";
        };
    }

    int catchCompletes(int i) {
        return switch (i) {
            case 0 -> {
                try {
                    yield 1;
                } catch (RuntimeException e) {
                    System.out.println(e);
                }
            /*@catch*/}
            default -> 0;
        };
    }

    int searchLoop(int i, java.util.List<String> names) {
        return switch (i) {
            case 0 -> {
                for (String name : names) {
                    if (name.isEmpty()) {
                        yield 1;
                    }
                }
            /*@search*/}
            default -> 0;
        };
    }

    int lastGroupStatement(int i) {
        return switch (i) {
            case 0:
            case 1:
                yield 1;
            default:
                System.out.println(i);
        /*@last*/};
    }
}
//? diag invalid-switch groups
//? diag invalid-switch rule
//? diag invalid-switch ifrule
//? diag invalid-switch catch
//? diag invalid-switch search
//? diag invalid-switch last
//? diag exact

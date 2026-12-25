// javac 接受这些同名：字段、else 分支、if 之后、不同 case、不同方法、块外。
class Main {
    String s;

    void fieldAndPattern(Object o) {
        if (o instanceof String s) { System.out.println(s); }
    }

    void elseBranch(Object o) {
        if (o instanceof String s) {
            System.out.println(s);
        } else {
            String s = "a";
            System.out.println(s);
        }
    }

    void afterIf(Object o) {
        if (o instanceof String s) { System.out.println(s); }
        String s = "a";
        System.out.println(s);
    }

    int separateCases(Object o) {
        return switch (o) {
            case String s -> s.length();
            case Integer s -> s;
            default -> 0;
        };
    }

    int colonCases(Object o) {
        switch (o) {
            case String s: return s.length();
            case Integer s: return s;
            default: return 0;
        }
    }

    void separateMethods(Object o) {
        if (o instanceof String s) { System.out.println(s); }
    }

    void otherMethod(Object o) {
        if (o instanceof Integer s) { System.out.println(s); }
    }

    void laterBlock(Object o) {
        { if (o instanceof String s) { System.out.println(s); } }
        String s = "a";
        System.out.println(s);
    }

    void afterWhile(Object o) {
        while (o instanceof String s) { System.out.println(s); }
        String s = "a";
        System.out.println(s);
    }

    void afterReturn(Object o) {
        if (o instanceof String s) return;
        String s = "a";
        System.out.println(s);
    }

    void afterNegated(Object o) {
        if (!(o instanceof String s)) { } else { }
        String s = "a";
        System.out.println(s);
    }
}
//? diag none

class Main {
    class Inner {}
    static class Nested {}

    Inner instanceMethod() {
        return new Inner();
    }

    Inner field = new Inner();

    {
        new Inner();
    }

    void qualified(Main main) {
        main.new Inner();
        Main.Inner inner = main.new Inner();
    }

    static Nested staticNested() {
        return new Nested();
    }

    static Inner qualifiedInStatic(Main main) {
        return main.new Inner();
    }

    static void localInStatic() {
        class Local {
            Local make() {
                return new Local();
            }
        }
        new Local().make();
    }

    void localInInstance() {
        class Local {
            Inner make() {
                return new Inner();
            }
        }
        new Local().make();
        Runnable r = new Runnable() {
            public void run() {
                new Inner();
            }
        };
        r.run();
    }

    class InnerWithDeeper {
        class Deeper {}

        Deeper make() {
            return new Deeper();
        }
    }

    static class StaticNested {
        class In {}

        In make() {
            return new In();
        }
    }
}

class Sub extends Main {
    Inner inherited() {
        return new Inner();
    }
}
//? diag none

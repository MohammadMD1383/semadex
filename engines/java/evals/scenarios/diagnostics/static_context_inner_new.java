class Main {
    class Inner {}

    static Inner staticMethod() {
        return new /*@static_method*/Inner();
    }

    static Inner staticField = new /*@static_field*/Inner();

    static {
        new /*@static_block*/Inner();
    }

    static class Nested {
        Inner instanceMethod() {
            return new /*@nested_instance_method*/Inner();
        }

        static Inner staticMethod() {
            return new /*@nested_static_method*/Inner();
        }
    }

    static void locals() {
        class Local {
            Inner instanceMethod() {
                return new /*@local_class*/Inner();
            }
        }
        new Local().instanceMethod();
        Runnable r = new Runnable() {
            public void run() {
                new /*@anonymous_class*/Inner();
            }
        };
        r.run();
    }

    static Object anonymousSubclass() {
        return new /*@anonymous_subclass*/Inner() {};
    }

    class Outer2 {
        static Outer2 staticMethod() {
            return new /*@inner_static_method*/Outer2();
        }
    }
}
//? diag static-context static_method
//? diag static-context static_field
//? diag static-context static_block
//? diag static-context nested_instance_method
//? diag static-context nested_static_method
//? diag static-context local_class
//? diag static-context anonymous_class
//? diag static-context anonymous_subclass
//? diag static-context inner_static_method
//? diag exact

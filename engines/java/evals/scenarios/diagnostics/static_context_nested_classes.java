class Main {
    int field;

    static void inStaticMethod() {
        Runnable r = new Runnable() {
            public void run() {
                /*@anon_outer_field*/field++;
            }
        };
        r.run();
        class Local {
            void g() {
                /*@local_outer_field*/field++;
            }
        }
        new Local().g();
        /*@qualified_this*/Main.this.field++;
        class Local2 {
            void g() {
                /*@local_qualified_this*/Main.this.field++;
            }
        }
        new Local2().g();
    }

    static class Nested {
        void g() {
            /*@nested_outer_field*/field++;
        }

        void h() {
            /*@nested_qualified_this*/Main.this.field++;
        }
    }

    static class NestedSub extends Main {
        static void s() {
            /*@sub_static_field*/field++;
        }
    }

    static {
        /*@static_block*/field++;
    }

    static class Nested2 {
        {
            /*@nested_instance_block*/field++;
        }
    }

    enum Color {
        RED {
            void f() {
                /*@enum_qualified_this*/Color.this.field++;
            }
        };
        int field;
    }
}
//? diag static-context anon_outer_field
//? diag static-context local_outer_field
//? diag static-context qualified_this
//? diag static-context local_qualified_this
//? diag static-context nested_outer_field
//? diag static-context nested_qualified_this
//? diag static-context sub_static_field
//? diag static-context static_block
//? diag static-context nested_instance_block
//? diag static-context enum_qualified_this
//? diag exact

class Main {
    int field;

    Runnable initializer = new Runnable() {
        public void run() {
            field++;
        }
    };

    void inInstanceMethod() {
        Runnable r = new Runnable() {
            public void run() {
                field++;
            }
        };
        r.run();
        class Local {
            int own;

            void g() {
                field++;
                own++;
            }
        }
        new Local().g();
        Main.this.field++;
        class Local2 {
            void g() {
                Main.this.field++;
            }
        }
        new Local2().g();
        class LocalSub extends Main {
            void g() {
                field++;
            }
        }
        new LocalSub().g();
    }

    class Inner {
        int inner;

        void g() {
            field++;
            inner++;
            Main.this.field++;
        }

        class Deeper {
            void h() {
                field++;
                inner++;
            }
        }
    }

    {
        field++;
    }

    static class Nested {
        int own;

        void g() {
            own++;
        }

        void h() {
            class LocalInStatic {
                int local;

                void f() {
                    local++;
                }
            }
            new LocalInStatic().f();
        }
    }

    static void statics() {
        class LocalInStatic {
            int local;

            void f() {
                local++;
            }

            void g() {
                new Object() {
                    int anon;

                    void h() {
                        anon++;
                    }
                };
            }
        }
        new LocalInStatic().f();
    }

    static class NestedSub extends Main {
        void g() {
            field++;
        }
    }

    enum Mode {
        ON {
            void bump() {
                value++;
            }
        };
        int value;
    }

    static void anonymousSubclass() {
        new Main() {
            void g() {
                field++;
            }
        };
    }
}
//? diag none

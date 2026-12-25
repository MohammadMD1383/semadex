//- /p/Locals.java
package p;

class Locals {
    static class Base {
        static class X {
            int inherited;

            X(int count) {}
        }
    }

    static class Holder<T> {}

    void localClassBeforeInheritedMember() {
        class Child extends Base {
            void use(int n) {
                class /*@localX*/X {
                    int local;

                    X copy() {
                        return new X();
                    }
                }
                X x = new /*@local*/X();
                int a = x.local + ((X) x).copy().local;
                X[] array = {new X()};
                Runnable r = () -> {
                    int b = new X().local;
                };
                new Object() {
                    int c = new X().local;
                };
                new Holder<>() {
                    private X same(X other, X[] others) {
                        X first = others[0];
                        X same = other;
                        return same;
                    }
                };
            }
        }
        new Base() {
            void use(int n) {
                switch (n) {
                    case 1:
                        class X {
                            int local;
                        }
                        int a = new X().local;
                        break;
                    default:
                        int b = new X(1).inherited;
                }
            }
        };
    }

    void inheritedMemberBeforeOuterLocalClass() {
        class X {}
        class Child extends Base {
            int a = new X(1).inherited;
        }
    }

    void inheritedMemberOutsideTheScope() {
        class Child extends Base {
            void use() {
                int a = new X(1).inherited;
                {
                    class X {}
                }
                int b = new X(1).inherited;
                class X {}
            }
        }
    }
}
//? diag none
//? def local -> localX

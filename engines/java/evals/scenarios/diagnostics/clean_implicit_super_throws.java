// 隐式 super() 抛出的受检异常已经声明（或父类构造器不抛受检异常）时不报。
class Main {
    static class E1 extends Exception {}

    static class B {
        B() throws E1 {}
    }

    static class Declared extends B {
        Declared() throws E1 { }
    }

    static class Wider extends B {
        Wider() throws Exception { }
    }

    static class ExplicitHandled extends B {
        ExplicitHandled() throws E1 { super(); }
    }

    static class NoChecked extends Object {
        NoChecked() { }
    }

    static class UncheckedOnly {
        UncheckedOnly() throws IllegalStateException { }
    }

    static class UsesUnchecked extends UncheckedOnly {
        UsesUnchecked() { }
    }
}
//? diag none

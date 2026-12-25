//? level 25
class InMethod {
    InMethod() {}
    void f() { /*@in_method_this*/this(); }
}

class SuperInMethod {
    void f() { /*@in_method_super*/super(); }
}

class InLambda {
    InLambda() {}
    InLambda(String s) {
        Runnable r = () -> { /*@in_lambda*/this(); };
    }
}

class InInitializer {
    InInitializer() {}
    { /*@in_initializer*/this(); }
}

class AnonInitializer {
    AnonInitializer() {}
    void f() {
        Runnable r = new Runnable() {
            { /*@anon_initializer*/super(); }
            public void run() { /*@anon_method*/this(); }
        };
    }
}

class LocalMethod {
    void f() {
        class Local {
            Local() {}
            void m() { /*@local_method*/this(); }
        }
        new Local();
    }
}
//? diag misplaced-constructor-call in_method_this
//? diag misplaced-constructor-call in_method_super
//? diag misplaced-constructor-call in_lambda
//? diag misplaced-constructor-call in_initializer
//? diag misplaced-constructor-call anon_initializer
//? diag misplaced-constructor-call anon_method
//? diag misplaced-constructor-call local_method
//? diag only misplaced-constructor-call
//? diag exact

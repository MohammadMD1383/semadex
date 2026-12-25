abstract class Main {
    void /*@missing*/missing();

    native void /*@nativeBody*/nativeBody() {
    }

    Runnable r = new Runnable() {
        public void /*@anonymousMissing*/run();
    };
}

enum Kind {
    A {
        void /*@constantMissing*/m();
    };

    void /*@enumMissing*/n();
}

//? diag invalid-declaration missing
//? diag illegal-modifiers nativeBody
//? diag invalid-declaration anonymousMissing
//? diag invalid-declaration constantMissing
//? diag invalid-declaration enumMissing
//? diag exact

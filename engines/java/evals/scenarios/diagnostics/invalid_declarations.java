class Main {
    public /*@repeated*/public void twice() {
    }

    /*@noReturnType*/helper() {
    }

    void varargs(/*@varargs*/String... names, int count) {
    }

    void trailing(int a/*@trailing*/, ) {
    }

    Runnable r = new Runnable() {
        public void run() {
        }

        /*@anonymousConstructor*/Runnable() {
        }
    };

    void large() {
        System.out.println("this body is large enough to be analysed on its own tree");
        System.out.println("so the check also runs on separately cached bodies");
        System.out.println("one more line of padding to pass the size threshold");
        System.out.println("and another one, to be on the safe side of the limit");
        System.out.println("the limit is five hundred and twelve bytes of text");
        final /*@localRepeated*/final int x = 1;
        System.out.println(x);
    }
}

record Point(int x, int y/*@recordTrailing*/, ) {
}
//? diag illegal-modifiers repeated
//? diag invalid-declaration noReturnType
//? diag invalid-declaration varargs
//? diag invalid-declaration trailing
//? diag invalid-declaration anonymousConstructor
//? diag illegal-modifiers localRepeated
//? diag invalid-declaration recordTrailing
//? diag exact

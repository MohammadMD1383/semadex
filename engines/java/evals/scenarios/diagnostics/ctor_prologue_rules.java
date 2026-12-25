//? level 25
class Base {
    Base(int x) { }
}

class Prologue extends Base {
    int f;
    int initialized = 1;
    static int stat;

    void g() { }

    Prologue(int x) {
        int y = /*@field_read*/f;
        super(x);
    }

    Prologue(int x, int y) {
        /*@method_call*/g();
        super(x);
    }

    Prologue(long x) {
        Object o = /*@this_ref*/this;
        super((int) x);
    }

    Prologue(boolean x) {
        /*@initialized_assign*/initialized = 1;
        super(0);
    }

    Prologue(double x) {
        this./*@initialized_this_assign*/initialized = 1;
        super(0);
    }

    Prologue(char x) {
        Runnable r = () -> { int z = /*@lambda_capture*/f; };
        super(0);
    }
}

class BF {
    BF(int x) { }
}

class Q6 extends BF {
    final int fg;
    Q6(int x) { fg = x; super(x); /*@after_super*/fg = x + 1; }
}

class Q5 extends BF {
    final int ff;
    Q5(int x) { ff = x; /*@in_prologue*/ff = x + 1; super(x); }
}
//? diag constructor-prologue field_read
//? diag constructor-prologue method_call
//? diag static-context this_ref
//? diag constructor-prologue initialized_assign
//? diag constructor-prologue initialized_this_assign
//? diag constructor-prologue lambda_capture
//? diag assign-to-final after_super
//? diag assign-to-final in_prologue
//? diag exact

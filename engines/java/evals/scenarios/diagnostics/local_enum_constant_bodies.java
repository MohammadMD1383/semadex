interface Left {
    default void go() {}
}

interface Right {
    default void go() {}
}

interface Copy {
    Object clone();
}

class LocalEnums {
    void constants() {
        enum Mixed implements Runnable {
            WITH_BODY { public void run() {} },
            /*@no_body*/WITHOUT_BODY
        }
        enum Wrong implements Runnable {
            RIGHT_NAME { public void run() {} },
            /*@wrong_body*/WRONG_NAME { public void walk() {} }
        }
        // 没有常量带类体：报在枚举上
        enum /*@no_bodies*/Plain implements Runnable { ONE, TWO }
        System.out.println(Mixed.WITH_BODY + "" + Wrong.RIGHT_NAME + Plain.ONE);
    }

    // 继承来的方法本身的问题和常量的类体无关，仍报在枚举上
    void conflict() {
        enum /*@conflict*/Both implements Left, Right {
            ONE { public void go() {} }
        }
        enum /*@weaker*/Copied implements Copy {
            /*@weaker_constant*/ONE { public void go() {} }
        }
        System.out.println(Both.ONE + "" + Copied.ONE);
    }
}
//? diag missing-implementation no_body
//? diag missing-implementation wrong_body
//? diag missing-implementation no_bodies
//? diag incompatible-defaults conflict
//? diag invalid-override weaker
//? diag invalid-override weaker_constant
//? diag exact

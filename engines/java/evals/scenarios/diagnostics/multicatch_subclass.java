class Main {
    static class E1 extends Exception {}
    static class E1Sub extends E1 {}
    static class E1SubSub extends E1Sub {}

    // javac: Alternatives in a multi-catch statement cannot be related by subclassing
    void subclassAlternative() {
        try {
            throw new E1();
        } catch (E1 | /*@sub*/E1Sub e) {
            System.out.println(e);
        }
    }

    // 前面的备选是后面的子类：诊断也标在后面的备选上
    void superclassAlternative() {
        try {
            throw new E1();
        } catch (E1 | /*@sup*/Exception e) {
            System.out.println(e);
        }
    }

    // 三个备选里有两对相关：每个备选各报一对
    void threeAlternatives() {
        try {
            throw new E1();
        } catch (E1 | /*@threeSub*/E1Sub | /*@threeSubSub*/E1SubSub e) {
            System.out.println(e);
        }
    }

    // 重复的备选 javac 也按 related by subclassing 报
    void duplicateAlternatives() {
        try {
            throw new E1();
        } catch (E1 | /*@dup*/E1 e) {
            System.out.println(e);
        }
    }

    void disjointAlternatives() {
        try {
            throw new java.io.IOException();
        } catch (java.io.IOException | RuntimeException e) {
            System.out.println(e);
        }
    }

    void siblingRoots() {
        try {
            throw new IllegalStateException();
        } catch (Exception | Error e) {
            System.out.println(e);
        }
    }

    void singleAlternative() {
        try {
            throw new E1Sub();
        } catch (E1Sub e) {
            System.out.println(e);
        }
    }
}
//? diag multicatch-subclass sub
//? diag multicatch-subclass sup
//? diag multicatch-subclass threeSub
//? diag multicatch-subclass threeSubSub
//? diag multicatch-subclass dup
//? diag exact

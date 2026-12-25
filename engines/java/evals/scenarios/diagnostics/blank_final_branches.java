class Main {
    void bothBranches(boolean b) {
        final int f;
        if (b) {
            f = 1;
        } else {
            f = 2;
        }
        System.out.println(f);
    }

    void secondOnlyOnTheOtherPath(boolean b) {
        final int f;
        if (b) {
            f = 1;
            return;
        }
        f = 2;
        System.out.println(f);
    }

    static class BranchesInConstructor {
        final int f;

        BranchesInConstructor(boolean b) {
            if (b) {
                f = 1;
            } else {
                f = 2;
            }
        }
    }

    static class AssignedInEveryConstructor {
        final int f;

        AssignedInEveryConstructor(int f) {
            this.f = f;
        }

        AssignedInEveryConstructor() {
            this(1);
        }
    }

    static class InitializerOnly {
        final int f;

        {
            f = 1;
        }
    }
}
//? diag none

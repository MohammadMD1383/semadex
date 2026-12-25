class Main {
    void condition() {
        int x;
        assert (x = 1) > 0;
        int y = /*@condition*/x;
        System.out.println(y);
    }

    void message() {
        int m;
        assert false : (m = 1);
        int n = /*@message*/m;
        System.out.println(n);
    }

    void readInside() {
        int r;
        assert /*@read_inside*/r > 0;
    }

    static class Ctor {
        final int f;

        Ctor() {
            assert (f = 1) > 0;
            /*@ctor_twice*/f = 2;
        }
    }

    static class OnlyAssert {
        final int g;

        OnlyAssert() {
            assert (g = 1) > 0;
        /*@only_assert*/}
    }

    static class MessageThenAssign {
        final int h;

        MessageThenAssign() {
            assert false : (h = 1);
            h = 2;
        }
    }

    static class AssignedThenMessage {
        final int i;

        AssignedThenMessage() {
            i = 1;
            assert false : (/*@message_twice*/i = 2);
        }
    }

    void clean(int n) {
        int x;
        x = 0;
        assert x > 0 : "message";
        assert (x = n) > 0;
        int y = x;
        System.out.println(y);
    }
}
//? diag uninitialized-variable condition
//? diag uninitialized-variable message
//? diag uninitialized-variable read_inside
//? diag assign-to-final ctor_twice
//? diag uninitialized-final-field only_assert
//? diag assign-to-final message_twice
//? diag exact

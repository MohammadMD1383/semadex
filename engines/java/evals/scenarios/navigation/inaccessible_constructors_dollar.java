//- /A.java lib:prefix
public class A {}
//- /src/A.java
class A {}
//- /A$B.java
class A$B {
    private /*@good*/A$B(int i) {}
    public A$B(long i) throws java.io.IOException { throw new java.io.IOException(); }

    static class Inner {
        void f() {
            new /*@call*/A$B(1);
        }
    }
}
//? def call -> good
//? diag none

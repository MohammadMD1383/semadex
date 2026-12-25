interface J { }
class B { }
enum EKind { K1, K2 }
@interface Ann { }

class C implements J { }
interface I extends J { }
class C2 extends B { }
enum E1 implements J { A }
record R(int x) implements J { }
class G implements java.lang.Comparable<G> {
    public int compareTo(G o) { return 0; }
}
interface IG extends java.lang.Comparable<IG>, J { }
interface IAnn extends Ann { }
enum E2 implements java.lang.CharSequence {
    A;
    public int length() { return 0; }
    public char charAt(int index) { return 0; }
    public java.lang.CharSequence subSequence(int start, int end) { return null; }
}
//? diag none

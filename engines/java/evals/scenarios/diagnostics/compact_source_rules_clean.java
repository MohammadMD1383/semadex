//- /app/Clean.java
static int sf = 1;
int f = 2;
static void sm() { }
void im() { }
void use() { im(); System.out.println(f); }
static void useStatic() { sm(); System.out.println(sf); }
native void n();
synchronized void sy() { }
void Compact() { }
abstract class A { abstract void m(); }
interface I { void m(); }
class Inner { void read() { System.out.println(f); } }
void main() { }

//? diag none

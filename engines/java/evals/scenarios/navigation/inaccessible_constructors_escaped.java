//- /p/C.java
package \u0070; public class C { /*@pkg*/C(String s){} protected /*@prot*/C(Integer i){} public C(Object o) throws java.io.IOException {} }
//- /p/Use.java
package p; import \u0070.C; class Use {void f(){new /*@a*/C(""); new /*@b*/C(1);}}
//? def a -> pkg
//? def b -> prot
//? diag none

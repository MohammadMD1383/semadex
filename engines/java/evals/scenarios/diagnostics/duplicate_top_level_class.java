// 同一个包里的重复顶层类：javac 报 duplicate class: app.C。
// 同一个文件里的两个报后面的声明；两个文件里的报编译顺序靠后的那个文件；
// 类型种类不同（class / interface / enum）也算重复。

//- /app/Both.java
package app;

class Same { }
class /*@same*/Same { }
//- /app/C1.java
package app;

class C { }
//- /app/C2.java
package app;

class /*@c2*/C { }
//- /app/Kinds.java
package app;

interface Kind { }
enum /*@kind*/Kind { A }
//? diag duplicate-class same
//? diag duplicate-class c2
//? diag duplicate-class kind
//? diag exact

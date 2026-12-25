// 不算重复的顶层类名：和成员类 / 局部类 / 匿名类体里的类同名，不同包里的同名顶层类，
// 以及依赖库（类路径）里已有的同名类（源码优先，javac 不报 duplicate class）。

//- /app/Outer.java
package app;

class Outer {
    class C { }
}
class C { }
//- /app/Locals.java
package app;

class Locals {
    class C { }
    void run() {
        class C { }
        Runnable r = new Runnable() {
            class Inner { }
            public void run() { }
        };
        Object o = r;
    }
}
//- /app/Shared.java
package app;

class Alpha { }
class Shared { }
//- /other/Shared.java
package other;

class Beta { }
class Shared { }
//- /libsrc/p/C.java lib:lib
package p;

public class C { }
//- /app/src/p/C.java
package p;

class C { }
//? diag none

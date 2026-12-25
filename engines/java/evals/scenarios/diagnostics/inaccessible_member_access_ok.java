//- /p1/A.java
package p1;

public class A {
    int packageField;
    protected int protectedField;
    protected void protectedMethod() {}
    public int publicField;
    public void publicMethod() {}
    private int privateField;
    private void privateMethod() {}

    void ownPrivate() {
        privateField = 1;
        privateMethod();
    }

    class Inner {
        void nestedPrivate() {
            privateField = 2;
            privateMethod();
        }
    }
}
//- /p1/C.java
package p1;

class C {
    // 同一个包里，包私有和 protected 成员都可以经由任意接收者访问
    void samePackage(A a) {
        int a1 = a.packageField;
        int a2 = a.protectedField;
        a.protectedMethod();
        int a3 = a.publicField;
        a.publicMethod();
    }
}
//- /p2/B.java
package p2;

public class B extends p1.A {
    protected void ownProtected() {}

    // 接收者是子类（或子类型的子类）时 protected 合法
    void viaSubclassReceiver(B b) {
        b.protectedMethod();
        int n = b.protectedField;
    }

    void viaThis() {
        this.protectedMethod();
        int n = this.protectedField;
    }

    // super.m() 等价于通过 this 访问
    void viaSuper() {
        super.protectedMethod();
        int n = super.protectedField;
    }

    // 子类自己声明的 protected 成员
    void ownProtectedAccess() {
        ownProtected();
    }

    // public 成员经由父类型的实例访问也合法
    void publicViaSupertype(p1.A a) {
        a.publicMethod();
        int n = a.publicField;
    }

    class Inner {
        // 在子类的体内，不带限定符的 protected 访问继承来的成员
        void inheritedProtected() {
            protectedMethod();
            int n = protectedField;
        }
    }
}
//- /p2/Local.java
package p2;

class Local {
    void run() {
        class LocalSub extends p1.A {
            void inherited() {
                protectedMethod();
                int n = protectedField;
            }
        }
        new LocalSub().inherited();

        p1.A anon = new p1.A() {
            void inherited() {
                protectedMethod();
                int n = protectedField;
            }
        };
        anon.toString();
    }
}
//- /p3/Sub.java
package p3;

import p2.B;

public class Sub extends B {
    // 接收者是访问发生处的类 Sub（或它的子类型）时 protected 合法
    void viaOwnType(Sub s) {
        s.protectedMethod();
        int n = s.protectedField;
        s.ownProtected();
    }
}
//- /p3/Holder.java
package p3;

class Holder {
    // 子类是中间一层的成员类：它里面的匿名类也在子类的类体里
    class Reader extends p1.A {
        void install() {
            Runnable r = new Runnable() {
                @Override
                public void run() {
                    protectedMethod();
                    int n = protectedField;
                }
            };
            r.run();
        }
    }
}
//? diag none

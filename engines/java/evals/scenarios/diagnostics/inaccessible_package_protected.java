//- /p1/A.java
package p1;

public class A {
    int packageField;
    protected int protectedField;
    protected void protectedMethod() {}

    public static class Nested {
        int nestedField;
    }
}
//- /p2/B.java
package p2;

public class B extends p1.A {
    int badPackageField(p1.A a) {
        return a./*@package_field*/packageField;
    }

    int badPackageFieldViaSubclass(B b) {
        return b./*@package_field_subclass*/packageField;
    }

    void badProtectedMethod(p1.A a) {
        a./*@protected_method*/protectedMethod();
    }

    int badProtectedField(p1.A a) {
        return a./*@protected_field*/protectedField;
    }

    void badNestedPackageField(p1.A.Nested n) {
        int x = n./*@nested_field*/nestedField;
    }

    // 接收者是子类（或子类型的子类）时 protected 合法
    void okProtected(B b) {
        b.protectedMethod();
        int n = b.protectedField;
    }

    // 不带限定符时等价于通过 this 访问
    void okUnqualified() {
        protectedMethod();
        int n = protectedField;
    }

    // public 成员怎么访问都行
    void okPublic(p1.A a) {
        a.toString();
    }
}
//- /p3/Sub.java
package p3;

import p2.B;

public class Sub extends B {
    // 接收者是超类 B，不是访问发生处的类 Sub 或它的子类
    void badSupertypeReceiver(B b) {
        b./*@supertype_receiver_method*/protectedMethod();
        int n = b./*@supertype_receiver_field*/protectedField;
    }
}
//? diag inaccessible-member package_field
//? diag inaccessible-member package_field_subclass
//? diag inaccessible-member protected_method
//? diag inaccessible-member protected_field
//? diag inaccessible-member nested_field
//? diag inaccessible-member supertype_receiver_method
//? diag inaccessible-member supertype_receiver_field
//? diag exact

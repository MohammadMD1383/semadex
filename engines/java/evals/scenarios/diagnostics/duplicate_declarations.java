// 同一作用域里重复的声明：字段、方法、成员类型、类型参数、枚举常量、记录组件。
// javac 对这些都报 already.defined / name clash。
class Duplicates {
    int field;
    long /*@dup_field*/field;

    void method() {}
    void /*@dup_method*/method() {}

    // 形参不同、擦除后相同：javac 报 name clash
    void erased(java.util.List<String> values) {}
    void /*@dup_erasure*/erased(java.util.List<Integer> values) {}

    void varargs(int... values) {}
    void /*@dup_varargs*/varargs(int[] values) {}

    void overloaded(int value) {}
    void overloaded(String value) {}

    class Member {}
    class /*@dup_member*/Member {}

    interface Nested {}
    enum /*@dup_member_kind*/Nested { A }

    enum Color { RED, /*@dup_enum*/RED }

    record Point(int x, int /*@dup_component*/x) {}

    <T, /*@dup_type_param*/T> void generic() {}
}

class Generic<T, /*@dup_class_type_param*/T> {}

class Scopes {
    void local() {
        class Local {
            void f() {}
            void /*@dup_local_method*/f() {}
        }
    }

    Runnable anonymous = new Runnable() {
        public void run() {}
        public void /*@dup_anon_method*/run() {}
    };

    <T, /*@dup_ctor_type_param*/T> Scopes() {}
}

//? diag duplicate-variable dup_field
//? diag duplicate-variable dup_method
//? diag name-clash dup_erasure
//? diag duplicate-variable dup_varargs
//? diag duplicate-variable dup_member
//? diag duplicate-variable dup_member_kind
//? diag duplicate-variable dup_enum
//? diag duplicate-variable dup_component
//? diag duplicate-variable dup_type_param
//? diag duplicate-variable dup_class_type_param
//? diag duplicate-variable dup_local_method
//? diag duplicate-variable dup_anon_method
//? diag duplicate-variable dup_ctor_type_param
//? diag exact

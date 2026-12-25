// javac 拒绝不能转换成 switch 选择器类型的常量 case 标签（JLS 14.11）：
// "constant label of type String is not compatible with switch selector type Object"。
// Object 选择器下连可以装箱成 Integer 的 int 常量也不接受；枚举选择器只接受这个枚举的常量。
class ConstantCaseSelector {
    enum E { X, Y }
    enum F { Z }

    static int objectString(Object o) {
        return switch (o) { case /*@object_string*/"a" -> 1; default -> 2; };
    }

    static void objectInt(Object o) {
        switch (o) { case /*@object_int*/1 -> { } default -> { } }
    }

    static void enumInt(E e) {
        switch (e) { case /*@enum_int*/1 -> { } default -> { } }
    }

    static void enumString(E e) {
        switch (e) { case /*@enum_string*/"a" -> { } default -> { } }
    }

    static void enumOther(E e) {
        switch (e) { case /*@enum_other*/F.Z -> { } default -> { } }
    }

    static void numberInt(Number n) {
        switch (n) { case /*@number_int*/1 -> { } default -> { } }
    }
}
//? diag incompatible-case-label object_string
//? diag incompatible-case-label object_int
//? diag incompatible-case-label enum_int
//? diag incompatible-case-label enum_string
//? diag incompatible-case-label enum_other
//? diag incompatible-case-label number_int
//? diag exact

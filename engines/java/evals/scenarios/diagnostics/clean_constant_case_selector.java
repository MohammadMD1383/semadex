// 和选择器类型相容的常量 case 标签不报：Integer 对 int、String 对字符串、
// 枚举自己的常量（简单名和限定名）、Object 选择器下的枚举常量、null。
class CleanConstantCaseSelector {
    enum E { X, Y }

    static void f(Integer i, String s, E e, Object o, Boolean b, int n, char c) {
        switch (i) { case 1 -> { } default -> { } }
        switch (s) { case "a" -> { } default -> { } }
        switch (e) { case X -> { } case E.Y -> { } default -> { } }
        switch (o) { case E.X -> { } case null -> { } default -> { } }
        switch (n) { case 1 -> { } case 'a' -> { } default -> { } }
        switch (c) { case 'a' -> { } default -> { } }
    }
}
//? diag none

// boolean 守卫不报：名字、方法调用、比较、短路运算，以及 Boolean 包装类（自动拆箱）
// 和显式转换。
class CleanNonBooleanGuard {
    int f(Object o, boolean b, boolean other, Boolean boxed) {
        return switch (o) {
            case String s when /*@name*/b -> 1;
            case String s when /*@call*/s.isEmpty() -> 2;
            case String s when /*@compare*/s != null -> 3;
            case String s when /*@and*/b && other -> 4;
            case String s when /*@cast*/(Boolean) b -> 5;
            case String s when /*@boxed*/boxed -> 6;
            default -> 0;
        };
    }
}
//? diag none

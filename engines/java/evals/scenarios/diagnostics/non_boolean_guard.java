// `when` 的守卫必须是 boolean（JLS 14.11.1）：int、String 守卫都要报 type-mismatch
// （javac：incompatible types: X cannot be converted to boolean）。
class NonBooleanGuard {
    int f(Object o, int n) {
        return switch (o) {
            case String s when /*@int_guard*/s.length() -> 1;
            case String s when /*@int_name*/n -> 2;
            case String s when /*@string_guard*/s -> 3;
            default -> 0;
        };
    }
}
//? diag type-mismatch int_guard
//? diag type-mismatch int_name
//? diag type-mismatch string_guard
//? diag exact

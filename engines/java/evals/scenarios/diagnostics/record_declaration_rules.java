// 记录体里的字段必须是 static，字段不能和组件同名；同名无参方法就是访问器，
// 返回类型必须和组件类型兼容（JLS 8.10）。
record InstanceField(int x) {
    int /*@instance_field*/y;
}

record BadAccessor(int x) {
    @Override public String /*@accessor*/x() { return ""; }
}

record StaticComponentConflict(int x) {
    static int /*@static_conflict*/x = 1;
}

record InstanceComponentConflict(int x) {
    int /*@instance_conflict*/x = 1;
}

//? diag invalid-record-field instance_field
//? diag type-mismatch accessor
//? diag duplicate-variable static_conflict
//? diag invalid-record-field instance_conflict
//? diag duplicate-variable instance_conflict
//? diag exact

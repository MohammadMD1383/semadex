//- /app/Arr.java
package app;

class Arr {
    void /*@ints*/take(int[] a) {}
    void /*@strings*/take(String[] a) {}
    void /*@int_boxed*/opts(Integer... a) {}
    void /*@string_varargs*/opts(String... a) {}
    void use(Sub s) {
        /*@call_ints*/take(new int[0]);
        /*@call_strings*/take(new String[0]);
        /*@call_int_boxed*/opts(1, 2);
        /*@call_string_varargs*/opts("a", "b");
        s./*@call_longs*/take(new long[0]);
    }
}
//- /app/Sub.java
package app;

class Sub extends Arr {
    void /*@longs*/take(long[] a) {}
}
// 只有数组元素类型不同的重载不是同一条覆写链
//? refs ints = call_ints
//? refs strings = call_strings
//? refs int_boxed = call_int_boxed
//? refs string_varargs = call_string_varargs
//? refs longs = call_longs
//? impl ints -> none
//? impl strings -> none
//? impl int_boxed -> none
//? impl string_varargs -> none
//? impl longs -> none
//? diag none

// 注解类型声明的规则（#421-#426）：元素类型、形参、元素类型循环、默认值、
// 重复使用不是 @Repeatable 的注解、@Repeatable 容器不合法。javac 对这些写法都报错。

import java.lang.annotation.Repeatable;

@interface Objects { Object/*@bad_object*/ v(); }
@interface Lists { java.util.List<String>/*@bad_list*/ v(); }
@interface Boxed { Integer/*@bad_boxed*/ v(); }
@interface Voids { void/*@bad_void*/ v(); }
@interface Matrices { int[][]/*@bad_matrix*/ v(); }

@interface Params { int value(/*@bad_params*/int x); }

@interface Cyclic { Cyclic/*@bad_cyclic*/ value(); }
@interface CyclicArray { CyclicArray[]/*@bad_cyclic_array*/ values(); }
@interface Other { Cyclic/*@ok_other*/ c(); }

class Const { static final int C = 3; }

@interface Defaults {
    int f();
    int call() default /*@bad_default_call*/f();
    String nul() default /*@bad_default_null*/null;
    int literal() default 1;
    String text() default "x";
    int[] array() default {1, 2};
    int[] single() default 1;
    int constant() default Const.C;
    Class<?> klass() default String.class;
}

@interface NotRepeatable { }
@NotRepeatable @/*@bad_repeated*/NotRepeatable class Repeated { }

@interface NoValue { }
@/*@bad_container*/Repeatable(NoValue.class) @interface A { }
@/*@bad_container_type*/Repeatable(java.lang.annotation.Retention.class) @interface R { }

@interface BadList { B[] value(); int other(); }
@/*@bad_container_default*/Repeatable(BadList.class) @interface B { }
@/*@bad_repeatable_use*/B @B class BadUse { }

//? diag invalid-annotation bad_object
//? diag invalid-annotation bad_list
//? diag invalid-annotation bad_boxed
//? diag invalid-annotation bad_void
//? diag invalid-annotation bad_matrix
//? diag invalid-annotation bad_params
//? diag invalid-annotation bad_cyclic
//? diag invalid-annotation bad_cyclic_array
//? diag invalid-annotation bad_default_call
//? diag invalid-annotation bad_default_null
//? diag invalid-annotation bad_repeated
//? diag invalid-annotation bad_container
//? diag invalid-annotation bad_container_type
//? diag invalid-annotation bad_container_default
//? diag invalid-annotation bad_repeatable_use
//? diag exact

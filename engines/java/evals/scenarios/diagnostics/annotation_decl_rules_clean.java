// 注解类型声明的合法写法：元素类型、常量默认值和 @Repeatable 容器都合法，
// 正确可重复的注解可以重复使用。

import java.lang.annotation.Repeatable;

enum Color { RED }

@interface Other { }

class Const { static final int C = 3; }

@interface Valid {
    int i();
    int[] ints();
    String s();
    String[] strings();
    Class<?> c();
    Class<?>[] classes();
    Color color();
    Color[] colors();
    Other other();
    Other[] others();
    int value() default 1;
    String text() default "x";
    int[] array() default {1, 2};
    int[] single() default 1;
    int constant() default Const.C;
    Class<?> klass() default String.class;
    Color colorDefault() default Color.RED;
}

@Repeatable(RepeatedList.class)
@interface Repeated { }
@interface RepeatedList { Repeated[] value(); }

@Repeated @Repeated @Repeated class Uses { }

//? diag none

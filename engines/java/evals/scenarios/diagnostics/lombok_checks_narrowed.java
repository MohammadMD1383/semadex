//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/experimental/ExtensionMethod.java
package lombok.experimental;
public @interface ExtensionMethod { Class<?>[] value() default {}; }
//- /app/Utils.java
package app;
class Utils {
    public static String twice(String s) { return s + s; }
}
//- /app/Main.java
package app;

import lombok.Data;
import lombok.Getter;
import lombok.experimental.ExtensionMethod;

/** 只 import Lombok 的文件照常检查：String 上不存在的成员、实参不匹配都报。 */
class ImportOnly {
    Class<?> marker = Getter.class;

    String helper(int x) { return "" + x; }

    void run() {
        "abc"./*@string_missing*/noSuchMethod();
        /*@bad_args*/helper(1, 2);
        new Other()./*@other_missing*/noSuch2();
    }
}

class Other {}

/** 带 Lombok 注解的类：生成成员的查找保持安静，但别的接收者照常检查，实参检查也不受影响。 */
@Data
class Annotated {
    private int age;

    String helper(int x) { return "" + x; }

    int run() {
        setAge(1);
        int a = getAge();
        unmodelledLombokMember();
        "abc"./*@annotated_string_missing*/noSuchMethod();
        /*@annotated_bad_args*/helper(1, 2);
        setAge("not an int");
        return a + hashCode() + toString().length() + (equals(this) ? 1 : 0);
    }
}

/** `@ExtensionMethod` 给任意接收者加方法：带它的类里不报找不到成员。 */
@ExtensionMethod(Utils.class)
class Extended {
    void run() {
        "a".twice();
        "a".notARealMethod();
    }
}
//? diag unresolved-method string_missing
//? diag argument-mismatch bad_args
//? diag unresolved-method other_missing
//? diag unresolved-method annotated_string_missing
//? diag argument-mismatch annotated_bad_args
//? diag exact

//- /lombok/AccessLevel.java
package lombok;
public enum AccessLevel { PUBLIC, MODULE, PROTECTED, PACKAGE, PRIVATE, NONE }
//- /lombok/AllArgsConstructor.java
package lombok;
public @interface AllArgsConstructor { String staticName() default ""; AccessLevel access() default AccessLevel.PUBLIC; }
//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/ToString.java
package lombok;
public @interface ToString {
    String[] exclude() default {};
    String[] of() default {};
    boolean onlyExplicitlyIncluded() default false;
    @interface Exclude {}
    @interface Include {}
}
//- /lombok/EqualsAndHashCode.java
package lombok;
public @interface EqualsAndHashCode {}
//- /lombok/Builder.java
package lombok;
public @interface Builder { @interface Default {} }
//- /lombok/Singular.java
package lombok;
public @interface Singular { String value() default ""; }
//- /lombok/val.java
package lombok;
public @interface val {}
//- /lombok/experimental/UtilityClass.java
package lombok.experimental;
public @interface UtilityClass {}
//- /app/Main.java
package app;

import java.util.List;
import lombok.AccessLevel;
import lombok.AllArgsConstructor;
import lombok.Builder;
import lombok.Data;
import lombok.EqualsAndHashCode;
import lombok.Getter;
import lombok.Singular;
import lombok.ToString;
import lombok.experimental.UtilityClass;
import lombok.val;

class Main {
    void valErrors() {
        val /*@val_no_init*/x;
        val /*@val_null*/z = null;
        val /*@val_lambda*/f = () -> {};
        val ok = "s";
        for (val item : List.of(ok)) {
            item.length();
        }
    }

    Point point() { return new /*@private_ctor*/Point(1, 2); }

    Util util() { return new /*@utility_new*/Util(); }
}

@AllArgsConstructor(access = AccessLevel.PRIVATE)
class Point {
    private int x;
    private int y;
}

@UtilityClass
class Util {
    String pick(String s) { return s; }
}

@UtilityClass
class BadUtil {
    /*@utility_ctor*/BadUtil() {
    }
}

@/*@data_record*/Data
record RecD(int n) {
}

@/*@record_getter*/Getter
record RecG(int n) {
}

@/*@tostring_record*/ToString
@/*@eqhash_record*/EqualsAndHashCode
record RecT(int n) {
}

@/*@iface_getter*/Getter
interface GIface {
    String getName();
}

@Builder
class User {
    @Singular
    @/*@singular_default*/Builder.Default
    private List<String> groups = List.of("g");
}

@/*@tostring_mixed*/ToString(exclude = "hidden")
class Kid {
    @ToString.Exclude
    private String hidden;
}
//? diag invalid-lombok val_no_init
//? diag invalid-lombok val_null
//? diag invalid-lombok val_lambda
//? diag inaccessible-member private_ctor
//? diag inaccessible-member utility_new
//? diag invalid-lombok utility_ctor
//? diag invalid-lombok data_record
//? diag invalid-lombok record_getter
//? diag invalid-lombok tostring_record
//? diag invalid-lombok eqhash_record
//? diag invalid-lombok iface_getter
//? diag invalid-lombok singular_default
//? diag invalid-lombok tostring_mixed
//? diag exact
//? diag only invalid-lombok

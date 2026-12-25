//- /lombok/Builder.java
package lombok;
public @interface Builder { @interface Default {} }
//- /lombok/Singular.java
package lombok;
public @interface Singular { String value() default ""; }
//- /lombok/ToString.java
package lombok;
public @interface ToString {
    String[] exclude() default {};
    String[] of() default {};
    boolean onlyExplicitlyIncluded() default false;
    @interface Exclude {}
    @interface Include {}
}
//- /lombok/With.java
package lombok;
public @interface With {}
//- /lombok/val.java
package lombok;
public @interface val {}
//- /lombok/experimental/UtilityClass.java
package lombok.experimental;
public @interface UtilityClass {}
//- /app/Clean.java
package app;

import java.util.List;
import lombok.Builder;
import lombok.Singular;
import lombok.ToString;
import lombok.With;
import lombok.experimental.UtilityClass;
import lombok.val;

class Clean {
    @Builder
    record RecB(int n) {
    }

    @With
    record RecW(int n) {
    }

    @Builder
    static class User {
        @Singular
        private List<String> groups;
        @Builder.Default
        private int count = 1;
    }

    @ToString
    static class Printer {
        private String shown;
        private int count;
    }

    @ToString(exclude = "count")
    static class OldStyle {
        private String shown;
        private int count;
    }

    @ToString(onlyExplicitlyIncluded = true)
    static class NewStyle {
        @ToString.Include
        private String shown;
        @ToString.Exclude
        private int count;
    }

    void vals(List<String> list) {
        val a = "x";
        val b = (String) null;
        val c = (Runnable) () -> {};
        val d = true ? 1 : 2;
        val e = new Object();
        for (val item : list) {
            item.length();
        }
    }

    @UtilityClass
    static class Util {
        String pick(String s) { return s; }
        String twice(String s) { return s + s; }
    }

    String use() {
        return Util.pick("x") + Util.twice("y");
    }
}
//? diag none

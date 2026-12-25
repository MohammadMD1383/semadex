//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /lombok/extern/slf4j/Slf4j.java
package lombok.extern.slf4j;
public @interface Slf4j {}
//- /org/slf4j/Logger.java
package org.slf4j;
public interface Logger { void info(String message); }
//- /lombok/experimental/ExtensionMethod.java
package lombok.experimental;
public @interface ExtensionMethod { Class<?>[] value() default {}; }
//- /app/Utils.java
package app;
class Utils {
    public static String twice(String s) { return s + s; }
}
//- /app/Model.java
package app;

import lombok.Builder;
import lombok.Data;
import lombok.extern.slf4j.Slf4j;
import lombok.experimental.ExtensionMethod;

@Data
class User {
    private int age;
    String describe() { return getAge() + ""; }
    void update() { setAge(2); }
}

@Builder
class Point {
    int x;
    int y;
}

@Slf4j
class Service {
    void run() {
        log.info("start");
        Point p = Point.builder().x(1).y(2).build();
        User u = new User();
        u.setAge(p.x);
        u.update();
        u.describe();
    }
}

@ExtensionMethod(Utils.class)
class Extended {
    String run() {
        return "a".twice();
    }
}
//? diag none

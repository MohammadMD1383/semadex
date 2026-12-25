//- /lombok.config
# 实例字段默认是 private final
lombok.fieldDefaults.defaultFinal = true
lombok.fieldDefaults.defaultPrivate = true
//- /open/lombok.config
clear lombok.fieldDefaults.defaultPrivate
lombok.fieldDefaults.defaultFinal = false
//- /lombok/AccessLevel.java
package lombok;
public enum AccessLevel { PUBLIC, PROTECTED, PACKAGE, PRIVATE, NONE }
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /org/springframework/stereotype/Component.java lib:spring
package org.springframework.stereotype;
public @interface Component { String value() default ""; }
//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/Value.java
package lombok;
public @interface Value {}
//- /lombok/RequiredArgsConstructor.java
package lombok;
public @interface RequiredArgsConstructor {}
//- /lombok/experimental/FieldDefaults.java
package lombok.experimental;
public @interface FieldDefaults { lombok.AccessLevel level() default lombok.AccessLevel.NONE; boolean makeFinal() default false; }
//- /lombok/experimental/NonFinal.java
package lombok.experimental;
public @interface NonFinal {}
//- /app/Repo.java
package app;

import org.springframework.stereotype.Component;

@Component
public class /*@repo_bean*/Repo {
    // 没有 Lombok 注解的类不动
    int size;

    void grow() { size++; }
}
//- /app/Service.java
package app;

import lombok.RequiredArgsConstructor;
import lombok.experimental.NonFinal;
import org.springframework.stereotype.Component;

@Component
@RequiredArgsConstructor
public class Service {
    Repo /*@injected*/repo;
    String name;
    int limit = 5;
    @NonFinal int hits;

    void hit() {
        hits++;
        /*@limit_write*/limit = 6;
    }
}
//- /app/User.java
package app;

import lombok.Data;
import lombok.experimental.NonFinal;

@Data
public class User {
    String name;
    @NonFinal int age;
}
//- /app/Size.java
package app;

import lombok.Value;
import lombok.experimental.FieldDefaults;

@Value
@FieldDefaults(makeFinal = false)
public class Size {
    int width;
    // 加上 final 会把它从构造器里去掉，不提示
    int depth = 1;

    Size widen() {
        width = width + 1;
        return this;
    }
}
//- /open/Point.java
package open;

import lombok.Data;

@Data
public class Point {
    int x;

    static int read(Point p) {
        p.setX(1);
        return p.x;
    }
}
//- /open/Shape.java
package open;

import lombok.AccessLevel;
import lombok.Value;
import lombok.experimental.FieldDefaults;

// `@FieldDefaults` 代替 `@Value` 的默认值：字段不是 final
@Value
@FieldDefaults(level = AccessLevel.PROTECTED)
public class Shape {
    int sides;

    static void reset(Shape shape) {
        shape.sides = 0;
    }
}
//- /open/Label.java
package open;

import java.util.function.Function;
import lombok.AccessLevel;
import lombok.Builder;
import lombok.Value;
import lombok.experimental.FieldDefaults;

// 有初值的字段不是 final，但 `@Value` 的构建器仍然不带它
@Value
@Builder
@FieldDefaults(level = AccessLevel.PRIVATE)
public class Label {
    int size = 1;
    String text;

    static Label of(Function<String, Label> make) {
        return make.apply("x");
    }

    static Label create() {
        Label.builder()./*@label*/text("x").build();
        return of(Label::new);
    }
}
//- /app/Main.java
package app;

class Main {
    void run(Repo repo) {
        Service service = new Service(/*@args*/repo, "x");
        User user = new User("x");
        user./*@user*/setAge(3);
        String name = user./*@private_name*/name;
        repo.size = 2;
    }
}
//? sig args ~ "Repo repo, String name"
//? complete user has getName getAge setAge
//? complete user lacks setName name
//? complete label has text build
//? complete label lacks size
//? beans injected toBean = repo_bean
//? diag only field-may-be-final
//? diag assign-to-final limit_write
//? diag inaccessible-member private_name
//? diag exact

//- /app/Main.java
package app;

class Main {
    @/*@value*/Value("${spring.data.redis.host}")
    String host;
}
//- /jackson/Values.java
package com.fasterxml.jackson.annotation;

public class Values {
    public static class JacksonInject { public static class Value {} }
    public static class JsonAutoDetect { public static class Value {} }
    public static class JsonFormat { public static class Value {} }
    public static class JsonIgnoreProperties { public static class Value {} }
    public static class JsonInclude { public static class Value {} }
    public static class JsonIncludeProperties { public static class Value {} }
    public static class JsonSetter { public static class Value {} }
    public static class JsonTypeInfo { public static class Value {} }
}
//- /spring/Value.java
package org.springframework.beans.factory.annotation;

public @interface Value {
    String value() default "";
}
//? assist add_import value ; has "import org.springframework.beans.factory.annotation.Value;" ; lacks "import com.fasterxml.jackson.annotation"

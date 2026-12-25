//- /lombok/extern/slf4j/Slf4j.java
package lombok.extern.slf4j;
public @interface Slf4j {}
//- /lombok/extern/java/Log.java
package lombok.extern.java;
public @interface Log {}
//- /lombok/CustomLog.java
package lombok;
public @interface CustomLog {}
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/Setter.java
package lombok;
public @interface Setter {}
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /lombok/experimental/Delegate.java
package lombok.experimental;
public @interface Delegate {}
//- /lombok/experimental/WithBy.java
package lombok.experimental;
public @interface WithBy {}
//- /lombok/experimental/Accessors.java
package lombok.experimental;
public @interface Accessors { String[] prefix() default {}; }
//- /spring/Service.java
package spring;
public @interface Service {}
//- /service/Base.java
package service;

import lombok.CustomLog;

@CustomLog
public abstract class Base { public void start() {} }
//- /service/Files.java
package service;

import lombok.extern.slf4j.Slf4j;
import spring.Service;

@Slf4j
@Service
public class Files extends Base {
    private String name;
    public void delete(String id) {}
    public Files self() { return this; }
}
//- /service/Sessions.java
package service;

import lombok.*;
import spring.Service;

@Service
public class Sessions { public void delete(String id) {} }
//- /service/Fields.java
package service;

import java.util.List;
import lombok.Getter;
import lombok.Setter;
import lombok.extern.java.Log;

@Log
public class Fields {
    @Getter @Setter private String title;
    private String plain;

    @Log
    public static class Nested {}
}
//- /service/Wrapping.java
package service;

import java.util.List;
import lombok.experimental.Delegate;
import lombok.extern.slf4j.Slf4j;

@Slf4j
public class Wrapping { @Delegate private List<String> items; }
//- /service/Copied.java
package service;

import lombok.experimental.WithBy;
import lombok.extern.slf4j.Slf4j;

@Slf4j
public class Copied {
    @WithBy private final String title;
    public Copied(String title) { this.title = title; }
}
//- /service/Row.java
package service;

import java.util.List;
import lombok.experimental.Delegate;
import lombok.experimental.WithBy;
import lombok.extern.slf4j.Slf4j;

@Slf4j
public record Row(@WithBy String title, @Delegate List<String> cells) {}
//- /service/Forwarding.java
package service;

import java.util.List;
import lombok.*;
import lombok.experimental.Delegate;
import spring.Service;

@Service
public class Forwarding {
    @Delegate private List<String> items() { return null; }
}
//- /service/Renamed.java
package service;

import lombok.experimental.WithBy;

public class Renamed {
    @WithBy private final String title;
    public Renamed(String title) { this.title = title; }
}
//- /service/RenamedLogged.java
package service;

import lombok.extern.slf4j.Slf4j;

@Slf4j
public class RenamedLogged extends Renamed {
    public RenamedLogged() { super(""); }
}
//- /service/FilesCopied.java
package service;

import lombok.experimental.WithBy;

public class FilesCopied extends Files {
    @WithBy private String title;
    public FilesCopied(String title) {}
}
//- /service/Prefixed.java
package service;

import lombok.Getter;
import lombok.experimental.Accessors;
import lombok.extern.slf4j.Slf4j;

@Slf4j
@Accessors(prefix = "field")
public class Prefixed {
    public static class Item { @Getter private String fieldTitle; }
}
//- /service/PrefixedLogged.java
package service;

import lombok.extern.slf4j.Slf4j;

@Slf4j
public class PrefixedLogged extends Prefixed.Item {}
//- /service/Built.java
package service;

import lombok.Builder;
import lombok.extern.slf4j.Slf4j;

@Slf4j
public class Built {
    private String title;
    @Builder
    public static Built of(String title) { return new Built(); }
}
//- /app/Main.java
package app;

import service.*;

class Main {
    void run(Files files, Sessions sessions, Fields fields, Fields.Nested nested, Renamed renamed) {
        files.delete("x");
        files.start();
        files./*@log*/deleteAll("x");
        files.self()./*@chained*/deleteAll("x");
        Runnable r = files::/*@reference*/deleteAll;
        sessions.delete("x");
        sessions./*@wildcard*/deleteAll("x");
        fields.setTitle(fields.getTitle());
        fields./*@field*/getText();
        nested./*@nested*/deleteAll();
        renamed./*@unannotated*/deleteAll();
    }

    /** Lombok 生成的方法：不报。 */
    void generated(Wrapping wrapping, Copied copied, Row row, Forwarding forwarding,
                   RenamedLogged renamedLogged, FilesCopied filesCopied,
                   Prefixed.Item item, PrefixedLogged prefixedLogged) {
        wrapping.size();
        copied.withTitleBy(t -> t + "x");
        row.withTitleBy(t -> t + "x");
        row.size();
        forwarding.size();
        renamedLogged.withTitleBy(t -> t + "x");
        filesCopied.withTitleBy(t -> t + "x");
        item.getTitle();
        prefixedLogged.getTitle();
        Built.builder().title("x").build();
    }
}
//? diag unresolved-method log
//? diag unresolved-method chained
//? diag unresolved-method reference
//? diag unresolved-method wildcard
//? diag unresolved-method field
//? diag unresolved-method nested
//? diag unresolved-method unannotated
//? diag exact

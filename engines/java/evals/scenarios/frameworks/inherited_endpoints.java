//- /org/springframework/web/bind/annotation/RequestMapping.java
package org.springframework.web.bind.annotation;
public @interface RequestMapping { String[] value() default {}; String[] path() default {}; }
//- /org/springframework/web/bind/annotation/GetMapping.java
package org.springframework.web.bind.annotation;
public @interface GetMapping { String[] value() default {}; String[] path() default {}; }
//- /org/springframework/web/bind/annotation/PostMapping.java
package org.springframework.web.bind.annotation;
public @interface PostMapping { String[] value() default {}; String[] path() default {}; }
//- /org/springframework/web/bind/annotation/RestController.java
package org.springframework.web.bind.annotation;
public @interface RestController {}
//- /org/springframework/cloud/openfeign/FeignClient.java
package org.springframework.cloud.openfeign;
public @interface FeignClient { String value() default ""; String name() default ""; }
//- /app/BaseCrud.java
package app;

import org.springframework.web.bind.annotation.*;

public abstract class BaseCrud<T> {
    @GetMapping("/list")
    public T /*@baseList*/list() { return null; }

    @PostMapping("/create")
    public T /*@baseCreate*/create(T body) { return body; }
}
//- /app/MiddleCrud.java
package app;

import org.springframework.web.bind.annotation.*;

@RequestMapping("/middle")
public abstract class MiddleCrud<T> extends BaseCrud<T> {}
//- /app/OrderController.java
package app;

import org.springframework.web.bind.annotation.*;

@RestController
@RequestMapping("/orders")
public class OrderController extends MiddleCrud<String> {}
//- /app/UserController.java
package app;

import org.springframework.web.bind.annotation.*;

@RestController
public class UserController extends MiddleCrud<String> {
    @Override
    public String /*@userList*/list() { return ""; }
}
//- /app/OrderClient.java
package app;

import org.springframework.cloud.openfeign.FeignClient;
import org.springframework.web.bind.annotation.*;

@FeignClient("order-service")
public interface OrderClient {
    @GetMapping("/orders/list")
    String /*@cliList*/list();

    @PostMapping("/orders/create")
    String /*@cliCreate*/create(String body);
}
//? symbol "/orders" "GET /orders/list" baseList
//? symbol "/orders" "POST /orders/create" baseCreate
//? symbol "/middle" "GET /middle/list" userList
//? symbol "/middle" "POST /middle/create" baseCreate
//? def cliList -> baseList
//? def cliCreate -> baseCreate
//? hover baseList ~ "GET /orders/list"
//? hover userList ~ "GET /middle/list"
//? diag none

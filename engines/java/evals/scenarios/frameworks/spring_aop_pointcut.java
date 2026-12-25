//- /org/aspectj/lang/annotation/Aspect.java lib:aspectj
package org.aspectj.lang.annotation;
public @interface Aspect {}
//- /org/aspectj/lang/annotation/Pointcut.java lib:aspectj
package org.aspectj.lang.annotation;
public @interface Pointcut { String value() default ""; }
//- /org/aspectj/lang/annotation/Before.java lib:aspectj
package org.aspectj.lang.annotation;
public @interface Before { String value(); }
//- /org/aspectj/lang/annotation/AfterReturning.java lib:aspectj
package org.aspectj.lang.annotation;
public @interface AfterReturning { String value() default ""; String pointcut() default ""; String returning() default ""; }
//- /org/aspectj/lang/annotation/Around.java lib:aspectj
package org.aspectj.lang.annotation;
public @interface Around { String value(); }
//- /org/springframework/core/annotation/Order.java lib:spring
package org.springframework.core.annotation;
public @interface Order { int value() default 0; }
//- /org/springframework/core/Ordered.java lib:spring
package org.springframework.core;
public interface Ordered { int HIGHEST_PRECEDENCE = 5; int getOrder(); }
//- /org/springframework/stereotype/Component.java lib:spring
package org.springframework.stereotype;
public @interface Component {}
//- /src/main/java/demo/Logged.java
package demo;

public @interface Logged {}
//- /src/main/java/demo/Checkout.java
package demo;

import org.springframework.stereotype.Component;

@Component
@Logged
public class Checkout {
    public void /*@pay*/pay(String card) {}

    @Logged
    public void /*@status*/status() {}

    @Logged
    public void /*@cancel*/cancel() {}
}
//- /src/main/java/demo/AuditAspect.java
package demo;

import org.aspectj.lang.annotation.AfterReturning;
import org.aspectj.lang.annotation.Around;
import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;
import org.aspectj.lang.annotation.Pointcut;
import org.springframework.core.annotation.Order;
import org.springframework.stereotype.Component;

@Component
@Aspect
@Order(1)
public class AuditAspect {
    @Pointcut("execution(* demo.Checkout.pay(..))")
    public void payments() {}

    @Before("payments()")
    public void /*@audit*/audit() {}

    @AfterReturning(pointcut = "execution(* demo.Checkout.status(..))", returning = "result")
    public void /*@afterStatus*/afterStatus() {}

    @Around("execution(* demo.Checkout.*(..)) && !execution(* demo.Checkout.cancel(..))")
    public Object /*@around*/around() {
        return null;
    }
}
//- /src/main/java/demo/SecurityAspect.java
package demo;

import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;
import org.springframework.core.Ordered;
import org.springframework.stereotype.Component;

@Component
@Aspect
public class SecurityAspect implements Ordered {
    @Override
    public int getOrder() {
        return 2;
    }

    @Before("within(demo.Checkout) || AuditAspect.payments()")
    public void /*@guard*/guard() {}

    @Before("@annotation(Logged)")
    public void /*@logged*/logged() {}
}
//? aop pay toAdvice = audit around guard
//? aop status toAdvice = afterStatus around guard logged
//? aop cancel toAdvice = guard logged
//? aop audit toAdvised = pay
//? aop around toAdvised = pay status
//? aop guard toAdvised = pay status cancel
//? aop logged toAdvised = status cancel
//? diag none

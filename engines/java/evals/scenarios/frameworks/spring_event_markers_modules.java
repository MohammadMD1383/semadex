//- /org/springframework/context/ApplicationEvent.java lib:spring
package org.springframework.context;
public abstract class ApplicationEvent extends java.util.EventObject {
    public ApplicationEvent(Object source) { super(source); }
}
//- /org/springframework/context/PayloadApplicationEvent.java lib:spring
package org.springframework.context;
public class PayloadApplicationEvent<T> extends ApplicationEvent {
    public PayloadApplicationEvent(Object source, T payload) { super(source); }
    public T getPayload() { return null; }
}
//- /org/springframework/context/ApplicationListener.java lib:spring
package org.springframework.context;
@FunctionalInterface
public interface ApplicationListener<E extends ApplicationEvent> extends java.util.EventListener {
    void onApplicationEvent(E event);
}
//- /org/springframework/context/event/GenericApplicationListener.java lib:spring
package org.springframework.context.event;
import org.springframework.context.*;
public interface GenericApplicationListener extends ApplicationListener<ApplicationEvent> {}
//- /org/springframework/context/ApplicationEventPublisher.java lib:spring
package org.springframework.context;
@FunctionalInterface
public interface ApplicationEventPublisher {
    default void publishEvent(ApplicationEvent event) { publishEvent((Object) event); }
    void publishEvent(Object event);
}
//- /org/springframework/context/ApplicationContext.java lib:spring
package org.springframework.context;
public interface ApplicationContext extends ApplicationEventPublisher {}
//- /org/springframework/context/ConfigurableApplicationContext.java lib:spring
package org.springframework.context;
public interface ConfigurableApplicationContext extends ApplicationContext {}
//- /org/springframework/context/annotation/Bean.java lib:spring
package org.springframework.context.annotation;
import java.lang.annotation.*;
@Retention(RetentionPolicy.RUNTIME)
public @interface Bean {}
//- /org/springframework/core/annotation/AliasFor.java lib:spring
package org.springframework.core.annotation;
import java.lang.annotation.*;
@Retention(RetentionPolicy.RUNTIME)
public @interface AliasFor {
    String value() default "";
    String attribute() default "";
    Class<? extends Annotation> annotation() default Annotation.class;
}
//- /org/springframework/context/event/EventListener.java lib:spring
package org.springframework.context.event;
import java.lang.annotation.*;
@Retention(RetentionPolicy.RUNTIME)
public @interface EventListener {
    Class<?>[] value() default {};
    Class<?>[] classes() default {};
    String condition() default "";
}
//- /org/springframework/transaction/event/TransactionalEventListener.java lib:spring
package org.springframework.transaction.event;
import java.lang.annotation.*;
import org.springframework.context.event.EventListener;
@Retention(RetentionPolicy.RUNTIME)
@EventListener
public @interface TransactionalEventListener {
    Class<?>[] value() default {};
    Class<?>[] classes() default {};
}
//- /org/springframework/scheduling/annotation/Async.java lib:spring
package org.springframework.scheduling.annotation;
import java.lang.annotation.*;
@Retention(RetentionPolicy.RUNTIME)
public @interface Async {}
//- /events/src/shop/OrderPlaced.java module:events
package shop;
public class OrderPlaced {}
//- /orders/src/orders/Orders.java module:orders
package orders;
import org.springframework.context.ApplicationEventPublisher;
class Orders {
    void place(ApplicationEventPublisher publisher) { publisher./*@publish*/publishEvent(new shop.OrderPlaced()); }
}
//- /mail/src/mail/Mail.java module:mail
package mail;
import org.springframework.context.event.EventListener;
class Mail {
    @EventListener void /*@mail*/on(shop.OrderPlaced event) {}
}
//- /audit/src/audit/Audit.java module:audit
package audit;
import org.springframework.context.event.EventListener;
class Audit {
    @EventListener void /*@audit*/on(shop.OrderPlaced event) {}
}
//- /app/src/app/App.java module:app
package app;
class App {}
//? module events lib:spring
//? module orders events lib:spring
//? module mail events lib:spring
//? module audit events lib:spring
//? module app orders mail
//? events publish toListener = mail
//? events mail toPublisher = publish
//? events audit toPublisher =
//? diag none

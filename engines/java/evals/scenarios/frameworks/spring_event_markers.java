//- /org/springframework/context/ApplicationEvent.java lib:spring
package org.springframework.context;
public abstract class ApplicationEvent extends java.util.EventObject {
    public ApplicationEvent(Object source) { super(source); }
}
//- /org/springframework/context/PayloadApplicationEvent.java lib:spring
package org.springframework.context;
public class PayloadApplicationEvent<T> extends ApplicationEvent implements org.springframework.core.ResolvableTypeProvider {
    public PayloadApplicationEvent(Object source, T payload) { super(source); }
    public T getPayload() { return null; }
}
//- /org/springframework/core/ResolvableTypeProvider.java lib:spring
package org.springframework.core;
public interface ResolvableTypeProvider {}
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
//- /org/springframework/modulith/events/ApplicationModuleListener.java lib:spring
package org.springframework.modulith.events;
import java.lang.annotation.*;
@Retention(RetentionPolicy.RUNTIME)
@org.springframework.scheduling.annotation.Async
@org.springframework.transaction.event.TransactionalEventListener
public @interface ApplicationModuleListener {}
//- /com/acme/OnInvoice.java lib:spring
package com.acme;
import java.lang.annotation.*;
import org.springframework.context.event.EventListener;
@Retention(RetentionPolicy.RUNTIME)
@EventListener(classes = String.class)
public @interface OnInvoice {}
//- /com/acme/AcmeBus.java lib:spring open
package com.acme;
import org.springframework.context.ApplicationEventPublisher;
public class AcmeBus {
    public void send(ApplicationEventPublisher publisher) { publisher./*@pubLibrary*/publishEvent(42); }
}
//- /org/mockito/Mockito.java lib:mockito
package org.mockito;
public class Mockito { public static <T> T verify(T mock) { return mock; } }
//- /src/main/java/demo/Events.java
package demo;

import org.springframework.context.ApplicationEvent;

interface DomainEvent {}
class OrderPlaced implements DomainEvent {}
class GiftOrderPlaced extends OrderPlaced {}
class OrderCancelled implements DomainEvent {}
class Unrelated {}
class OrderShipped {}
class OrderArchived {}
class Invoice {}
class StockChanged extends ApplicationEvent { StockChanged(Object source) { super(source); } }
class StockSoldOut extends StockChanged { StockSoldOut(Object source) { super(source); } }
class Entity<T> { Entity(T value) {} }
class PersonEntity extends Entity<Person> { PersonEntity() { super(null); } }
class Changed<T> implements org.springframework.core.ResolvableTypeProvider { Changed(T value) {} }
interface Created<T> {}
class Person {}
class Order {}
class Refund {}
class Nested {}
class StockMoved extends ApplicationEvent implements DomainEvent { StockMoved(Object source) { super(source); } }
//- /src/main/java/demo/Publisher.java
package demo;

import java.util.List;
import org.springframework.context.*;

class Publisher {
    private final ApplicationEventPublisher publisher;
    private final ApplicationContext context;
    private final ConfigurableApplicationContext configurable;
    private final Bus bus;
    private final DomainEvent field = new OrderCancelled();

    Publisher(ApplicationEventPublisher publisher, ApplicationContext context, ConfigurableApplicationContext configurable, Bus bus) {
        this.publisher = publisher;
        this.context = context;
        this.configurable = configurable;
        this.bus = bus;
    }

    OrderPlaced make() { return new OrderPlaced(); }

    void direct() { publisher./*@pubNew*/publishEvent(new OrderPlaced()); }
    void subclass() { publisher./*@pubGift*/publishEvent(new GiftOrderPlaced()); }
    void variable() { var event = new OrderPlaced(); context./*@pubVar*/publishEvent(event); }
    void call() { configurable./*@pubCall*/publishEvent(make()); }
    void field() { publisher./*@pubField*/publishEvent(field); }
    void other() { publisher./*@pubUnrelated*/publishEvent(new Unrelated()); }
    void object(Object event) { publisher./*@pubObject*/publishEvent(event); }
    void generic() { publisher./*@pubPerson*/publishEvent(new Entity<Person>(new Person())); }
    void genericOrder() { publisher./*@pubOrder*/publishEvent(new Entity<>(new Order())); }
    void personEntity() { publisher./*@pubPersonEntity*/publishEvent(new PersonEntity()); }
    void changedPerson() { publisher./*@pubChangedPerson*/publishEvent(new Changed<>(new Person())); }
    void changedOrder() { publisher./*@pubChangedOrder*/publishEvent(new Changed<>(new Order())); }
    void created(Created<Person> event) { publisher./*@pubCreated*/publishEvent(event); }
    <T> void changedVariable(T value) { publisher./*@pubChangedVariable*/publishEvent(new Changed<>(value)); }
    void raw() { publisher./*@pubRaw*/publishEvent(new Entity(new Order())); }
    <T extends OrderCancelled> void bounded(T event) { publisher./*@pubBounded*/publishEvent(event); }
    <T> void unbounded(T event) { publisher./*@pubUnbounded*/publishEvent(event); }
    void payload() { publisher./*@pubPayload*/publishEvent(new PayloadApplicationEvent<>(this, new OrderCancelled())); }
    void stock() { publisher./*@pubStock*/publishEvent(new StockChanged(this)); }
    void soldOut() { publisher./*@pubSoldOut*/publishEvent(new StockSoldOut(this)); }
    void number() { publisher./*@pubInt*/publishEvent(42); }
    void nothing() { publisher./*@pubNull*/publishEvent(null); }
    void lambda(List<OrderPlaced> events) { events.forEach(event -> publisher./*@pubLambda*/publishEvent(event)); }
    void ref(List<OrderPlaced> events) { events.forEach(publisher::/*@pubRef*/publishEvent); }
    void anonymous() { new Thread() { public void run() { publisher./*@pubAnonymous*/publishEvent(new OrderPlaced()); } }.start(); }
    void notSpring() { bus./*@pubBus*/publishEvent(new OrderPlaced()); }
    void twoArgs(Wrapper wrapper) { wrapper./*@pubTwo*/publishEvent(new OrderPlaced(), "topic"); }
    void payloadStock() { publisher./*@pubPayloadStock*/publishEvent(new PayloadApplicationEvent<>(this, new StockChanged(this))); }
    void payloadMoved() { publisher./*@pubPayloadMoved*/publishEvent(new PayloadApplicationEvent<>(this, new StockMoved(this))); }
    void array(String[] names) { publisher./*@pubArray*/publishEvent(names); }
    void string() { publisher./*@pubString*/publishEvent("name"); }
    void unbound() { java.util.function.BiConsumer<ApplicationEventPublisher, Refund> send = ApplicationEventPublisher::/*@pubUnbound*/publishEvent; }
    void inheritedUnbound() { java.util.function.BiConsumer<InheritingPublisher, Refund> send = InheritingPublisher::/*@pubInheritedUnbound*/publishEvent; }
    void inherited(InheritingPublisher inheriting) { inheriting./*@pubInherited*/publishEvent(new Refund()); }
    void inheritedRef(InheritingPublisher inheriting, List<Refund> events) { events.forEach(inheriting::/*@pubInheritedRef*/publishEvent); }
    void base(BasePublisher base) { base./*@pubBase*/publishEvent(new Refund()); }
    void wrapped(Wrapper wrapper) { wrapper./*@pubWrapper*/publishEvent(new OrderCancelled()); }
}

class BasePublisher { public void publishEvent(Object event) {} }

class InheritingPublisher extends BasePublisher implements ApplicationEventPublisher {
    void own() { /*@pubOwn*/publishEvent(new Refund()); }
}

class Bus { void publishEvent(Object event) {} }

class Wrapper implements ApplicationEventPublisher {
    public void publishEvent(Object event) {}
    void publishEvent(Object event, String topic) {}
}
//- /src/main/java/demo/Composed.java
package demo;

import org.springframework.context.event.EventListener;
import org.springframework.core.annotation.AliasFor;

@EventListener
@interface DomainListener {
    @AliasFor(annotation = EventListener.class, attribute = "classes")
    Class<?>[] types() default {};

    @AliasFor(annotation = EventListener.class, attribute = "classes")
    Class<?>[] value() default {};
}

@DomainListener(types = OrderCancelled.class)
@interface CancelListener {}

@DomainListener(types = OrderCancelled.class)
@interface Indirect {
    @AliasFor(annotation = EventListener.class, attribute = "classes")
    Class<?>[] value() default {};
}

@EventListener
@interface Defaulted {
    @AliasFor(annotation = EventListener.class, attribute = "classes")
    Class<?>[] value() default { Invoice.class };

    @AliasFor(annotation = EventListener.class, attribute = "classes")
    Class<?>[] types() default { Invoice.class };
}

@EventListener
@interface MixedAliases {
    @AliasFor(annotation = EventListener.class, attribute = "value")
    Class<?>[] value() default { Invoice.class };

    @AliasFor(annotation = EventListener.class, attribute = "classes")
    Class<?>[] types() default { Invoice.class };
}

@EventListener(classes = Invoice.class)
@interface Overridden {
    @AliasFor(annotation = EventListener.class, attribute = "classes")
    Class<?>[] value() default {};
}

@interface NotAListener {}

@SelfMarked
@interface SelfMarked {}
//- /src/main/java/demo/Listeners.java
package demo;

import java.util.*;
import java.util.concurrent.CompletableFuture;
import org.springframework.context.PayloadApplicationEvent;
import org.springframework.context.event.EventListener;
import org.springframework.modulith.events.ApplicationModuleListener;
import org.springframework.scheduling.annotation.Async;
import org.springframework.transaction.event.TransactionalEventListener;

class Listeners {
    @EventListener void /*@onPlaced*/onPlaced(OrderPlaced event) {}
    @TransactionalEventListener void /*@onTx*/onTx(OrderPlaced event) {}
    @TransactionalEventListener(classes = StockSoldOut.class) void /*@onTxClasses*/onTxClasses() {}
    @EventListener(GiftOrderPlaced.class) void /*@onValue*/onValue() {}
    @EventListener(classes = { OrderCancelled.class, demo.StockSoldOut.class }) void /*@onMany*/onMany(Object event) {}
    @EventListener(classes = {}) void /*@onEmpty*/onEmpty(OrderCancelled event) {}
    @EventListener void /*@onDomain*/onDomain(DomainEvent event) {}
    @EventListener void /*@onNothing*/onNothing() {}
    @EventListener void /*@onTwo*/onTwo(OrderPlaced event, String extra) {}
    @EventListener void /*@onMissing*/onMissing(Missing event) {}
    @EventListener(Missing.class) void /*@onMissingClass*/onMissingClass(OrderPlaced event) {}
    @EventListener void /*@onPerson*/onPerson(Entity<Person> event) {}
    @EventListener void /*@onAnyEntity*/onAnyEntity(Entity<?> event) {}
    @EventListener void /*@onChangedPerson*/onChangedPerson(Changed<Person> event) {}
    @EventListener void /*@onCreatedPerson*/onCreatedPerson(Created<Person> event) {}
    @EventListener void /*@onCreatedOrder*/onCreatedOrder(Created<Order> event) {}
    @EventListener void /*@onPayload*/onPayload(PayloadApplicationEvent<OrderCancelled> event) {}
    @EventListener void /*@onInteger*/onInteger(Integer event) {}
    @DomainListener void /*@onComposed*/onComposed(OrderCancelled event) {}
    @DomainListener(types = StockSoldOut.class) void /*@onAlias*/onAlias() {}
    @DomainListener(StockSoldOut.class) void /*@onAliasValue*/onAliasValue() {}
    @CancelListener void /*@onNested*/onNested() {}
    @ApplicationModuleListener void /*@onModule*/onModule(OrderCancelled event) {}
    @EventListener void /*@onRefund*/onRefund(Refund event) {}
    @Indirect(Refund.class) void /*@onIndirect*/onIndirect() {}
    @Defaulted(Refund.class) void /*@onDefaulted*/onDefaulted() {}
    @Defaulted(types = Refund.class) void /*@onDefaultedTypes*/onDefaultedTypes() {}
    @Defaulted void /*@onDefaultedNone*/onDefaultedNone() {}
    @Defaulted({}) void /*@onDefaultedEmpty*/onDefaultedEmpty(Refund event) {}
    @MixedAliases(Refund.class) void /*@onMixed*/onMixed() {}
    @Overridden void /*@onOverridden*/onOverridden(Refund event) {}
    @EventListener void /*@onVarargs*/onVarargs(String... names) {}
    @EventListener void /*@onDims*/onDims(String names[]) {}
    @EventListener void /*@onString*/onString(String name) {}
    @com.acme.OnInvoice void /*@onLibrary*/onLibrary(Object event) {}
    @NotAListener void /*@plain*/plain(OrderPlaced event) {}
    @SelfMarked void /*@selfMarked*/selfMarked(OrderPlaced event) {}
}

interface DefaultListener {
    @EventListener default void /*@onDefault*/onDefault(StockChanged event) {}
}

class Chain {
    @EventListener OrderShipped /*@ship*/ship(GiftOrderPlaced event) { return new OrderShipped(); }
    @EventListener List<OrderArchived> /*@archive*/archive(OrderShipped event) { return List.of(); }
    @EventListener CompletableFuture<Invoice> /*@invoice*/invoice(OrderArchived event) { return null; }
    @Async @EventListener OrderShipped /*@async*/async(Invoice event) { return null; }
    @EventListener Invoice[] /*@invoices*/invoices(OrderArchived event) { return null; }
}

class Results {
    @EventListener CompletableFuture<CompletableFuture<Refund>> /*@nestedFuture*/nestedFuture(Nested event) { return null; }
    @EventListener CompletableFuture<List<Refund>> /*@futureList*/futureList(Nested event) { return null; }
    @EventListener CompletableFuture<Refund[]> /*@futureArray*/futureArray(Nested event) { return null; }
    @EventListener int[] /*@ints*/ints(Nested event) { return null; }
    @EventListener List<List<Refund>> /*@listOfLists*/listOfLists(Nested event) { return null; }
}

class AsyncChain {
    @Async @EventListener CompletableFuture<Invoice> /*@asyncFuture*/asyncFuture(OrderArchived event) { return null; }
}

abstract class Base<E, B extends Invoice> {
    @EventListener void /*@onVariable*/onVariable(E event) {}
    @EventListener void /*@onBoundedVariable*/onBoundedVariable(B event) {}
}
//- /src/main/java/demo/ApplicationListeners.java
package demo;

import org.springframework.context.*;
import org.springframework.context.annotation.Bean;
import org.springframework.context.event.GenericApplicationListener;

class StockListener implements ApplicationListener<StockChanged> {
    @Override public void /*@stockListener*/onApplicationEvent(StockChanged event) {}
}

abstract class GenericBase<E extends ApplicationEvent> implements ApplicationListener<E> {
    public void /*@genericBase*/onApplicationEvent(E event) {}
}

class PlainGeneric<E extends ApplicationEvent> implements ApplicationListener<E> {
    public void /*@plainGeneric*/onApplicationEvent(E event) {}
}

class Dynamic implements GenericApplicationListener {
    public void /*@dynamic*/onApplicationEvent(ApplicationEvent event) {}
}

class RawListener implements ApplicationListener {
    public void /*@rawListener*/onApplicationEvent(ApplicationEvent event) {}
}

class /*@inheritsStock*/InheritsStock extends StockListener {}

class Config {
    @Bean ApplicationListener<StockSoldOut> /*@beanLambda*/beanLambda() { return event -> {}; }
    @Bean ApplicationListener<StockSoldOut> /*@beanAnonymous*/beanAnonymous() {
        return new ApplicationListener<StockSoldOut>() { public void onApplicationEvent(StockSoldOut event) {} };
    }
    @Bean ApplicationListener<StockChanged> /*@beanNew*/beanNew() { return new StockListener(); }
    @Bean StockListener /*@beanConcrete*/beanConcrete() { return new StockListener(); }
    @Bean ApplicationListener<PayloadApplicationEvent<OrderCancelled>> /*@beanPayload*/beanPayload() { return event -> {}; }
    @Bean ApplicationListener<StockSoldOut> /*@beanGeneric*/beanGeneric() { return new PlainGeneric<StockSoldOut>(); }
    @Bean ApplicationListener<?> /*@beanWildcard*/beanWildcard() { return null; }
    ApplicationListener<StockChanged> /*@notBean*/notBean() { return event -> {}; }
}
//- /src/main/java/demo/SoldOutListener.java
package demo;

class /*@concrete*/SoldOutListener extends GenericBase<StockSoldOut> {}
//- /src/main/java/demo/EverythingListener.java
package demo;

import org.springframework.context.event.EventListener;

class EverythingListener {
    @EventListener void /*@onObject*/onObject(Object event) {}
}
//- /src/main/java/other/EventListener.java
package other;

public @interface EventListener {}
//- /src/main/java/other/OtherListener.java
package other;

class OtherListener {
    @EventListener void /*@otherListener*/on(Integer event) {}
}
//- /src/test/java/demo/PublisherTest.java root:test
package demo;

import org.mockito.Mockito;
import org.springframework.context.ApplicationEventPublisher;
import org.springframework.context.event.EventListener;

class PublisherTest {
    void publishes(ApplicationEventPublisher publisher) {
        publisher./*@testPublish*/publishEvent(new OrderShipped());
        Mockito.verify(publisher)./*@testVerify*/publishEvent(new OrderShipped());
    }

    @EventListener void /*@testListener*/on(OrderShipped event) {}
}
//? events pubNew toListener = onPlaced onTx onDomain onObject
//? events pubVar toListener = onPlaced onTx onDomain onObject
//? events pubCall toListener = onPlaced onTx onDomain onObject
//? events pubLambda toListener = onPlaced onTx onDomain onObject
//? events pubRef toListener = onPlaced onTx onDomain onObject
//? events pubAnonymous toListener = onPlaced onTx onDomain onObject
//? events pubGift toListener = onPlaced onTx onDomain onValue ship onObject
//? events pubField toListener = onDomain onObject
//? events pubUnrelated toListener = onObject
//? events pubObject toListener = onObject
//? events pubPerson toListener = onAnyEntity onObject
//? events pubOrder toListener = onAnyEntity onObject
//? events pubRaw toListener = onAnyEntity onObject
//? events pubPersonEntity toListener = onPerson onAnyEntity onObject
//? events pubChangedPerson toListener = onChangedPerson onObject
//? events pubChangedOrder toListener = onObject
//? events pubChangedVariable toListener = onObject
//? events pubCreated toListener = onCreatedPerson onObject
//? events onCreatedOrder toPublisher =
//? events asyncFuture toListener = async onBoundedVariable onDefaultedNone onObject
//? events asyncFuture toPublisher = archive
//? events pubBounded toListener = onMany onEmpty onDomain onPayload onComposed onNested onModule beanPayload onObject
//? events pubUnbounded toListener = onObject
//? events onAliasValue toPublisher = pubSoldOut
//? events pubPayload toListener = onMany onEmpty onDomain onPayload onComposed onNested onModule beanPayload onObject
//? events pubWrapper toListener = onMany onEmpty onDomain onPayload onComposed onNested onModule beanPayload onObject
//? events onDefault toPublisher = pubStock pubSoldOut
//? events pubStock toListener = stockListener onDefault onObject
//? events pubSoldOut toListener = stockListener onDefault onTxClasses onMany onAlias onAliasValue beanLambda beanAnonymous beanGeneric concrete onObject
//? events pubInt toListener = onInteger onObject
//? events beanGeneric toPublisher = pubSoldOut
//? events plainGeneric toPublisher =
//? events pubPayloadStock toListener = onObject
//? events pubPayloadMoved toListener = onDomain onObject
//? events pubArray toListener = onVarargs onDims onObject
//? events pubString toListener = onString onObject
//? events onVarargs toPublisher = pubArray
//? events onDims toPublisher = pubArray
//? events pubInheritedUnbound toListener = onRefund onIndirect onDefaulted onDefaultedTypes onDefaultedEmpty onMixed onOverridden onObject
//? events onIndirect toPublisher = pubUnbound pubInherited pubInheritedRef pubInheritedUnbound pubOwn futureList futureArray
//? events pubUnbound toListener = onRefund onIndirect onDefaulted onDefaultedTypes onDefaultedEmpty onMixed onOverridden onObject
//? events onRefund toPublisher = pubUnbound pubInherited pubInheritedRef pubInheritedUnbound pubOwn futureList futureArray
//? events onDefaulted toPublisher = pubUnbound pubInherited pubInheritedRef pubInheritedUnbound pubOwn futureList futureArray
//? events onDefaultedNone toPublisher = invoice invoices asyncFuture
//? events onMixed toPublisher = pubUnbound pubInherited pubInheritedRef pubInheritedUnbound pubOwn futureList futureArray
//? events onOverridden toPublisher = pubUnbound pubInherited pubInheritedRef pubInheritedUnbound pubOwn futureList futureArray
//? events pubBase toListener =
//? events nestedFuture toListener = onObject
//? events listOfLists toListener = onObject
//? events ints toListener = onInteger onObject
//? events onLibrary toPublisher =
//? events pubLibrary toListener =
//? events pubNull toListener =
//? events pubBus toListener =
//? events pubTwo toListener =
//? events onPlaced toPublisher = pubNew pubVar pubCall pubLambda pubRef pubAnonymous pubGift
//? events onTx toPublisher = pubNew pubVar pubCall pubLambda pubRef pubAnonymous pubGift
//? events onValue toPublisher = pubGift
//? events onTxClasses toPublisher = pubSoldOut
//? events onMany toPublisher = pubBounded pubPayload pubWrapper pubSoldOut
//? events onEmpty toPublisher = pubBounded pubPayload pubWrapper
//? events onDomain toPublisher = pubNew pubVar pubCall pubLambda pubRef pubAnonymous pubGift pubField pubBounded pubPayload pubWrapper pubPayloadMoved
//? events onNothing toPublisher =
//? events onTwo toPublisher =
//? events onMissing toPublisher =
//? events onMissingClass toPublisher =
//? events plain toPublisher =
//? events selfMarked toPublisher =
//? events onVariable toPublisher =
//? events genericBase toPublisher =
//? events dynamic toPublisher =
//? events rawListener toPublisher =
//? events inheritsStock toPublisher =
//? events beanNew toPublisher =
//? events beanConcrete toPublisher =
//? events beanWildcard toPublisher =
//? events notBean toPublisher =
//? events otherListener toPublisher =
//? events onPerson toPublisher = pubPersonEntity
//? events onAnyEntity toPublisher = pubPerson pubOrder pubRaw pubPersonEntity
//? events onPayload toPublisher = pubPayload pubWrapper pubBounded
//? events onInteger toPublisher = pubInt ints
//? events onAlias toPublisher = pubSoldOut
//? events onNested toPublisher = pubBounded pubPayload pubWrapper
//? events onModule toPublisher = pubBounded pubPayload pubWrapper
//? events stockListener toPublisher = pubStock pubSoldOut
//? events beanLambda toPublisher = pubSoldOut
//? events beanAnonymous toPublisher = pubSoldOut
//? events concrete toPublisher = pubSoldOut
//? events beanPayload toPublisher = pubPayload pubWrapper pubBounded
//? events ship toListener = archive onObject
//? events archive toPublisher = ship testPublish
//? events archive toListener = invoice invoices asyncFuture onObject
//? events invoice toPublisher = archive
//? events invoice toListener = async onBoundedVariable onDefaultedNone onObject
//? events invoices toListener = async onBoundedVariable onDefaultedNone onObject
//? events async toPublisher = invoice invoices asyncFuture
//? events async toListener =
//? events onBoundedVariable toPublisher = invoice invoices asyncFuture
//? events testPublish toListener = archive testListener onObject
//? events testVerify toListener =
//? events testListener toPublisher = testPublish

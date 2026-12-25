//- /lombok/experimental/SuperBuilder.java
package lombok.experimental;
public @interface SuperBuilder { String buildMethodName() default "build"; }
//- /app/Valid.java
package app;

import lombok.experimental.SuperBuilder;

// 自己写 `BuilderImpl` 时 Lombok 补上 `self()`，没写 `build()` 时也补
@SuperBuilder
class Order {
    int amount;

    private static final class OrderBuilderImpl extends OrderBuilder<Order, OrderBuilderImpl> {
        @Override
        public Order build() {
            if (self().getClass() != OrderBuilderImpl.class) {
                throw new IllegalStateException();
            }
            return new Order(this);
        }
    }
}

@SuperBuilder
class PaidOrder extends Order {
    String receipt;

    static class PaidOrderBuilderImpl extends PaidOrderBuilder<PaidOrder, PaidOrderBuilderImpl> {
        @Override
        public PaidOrderBuilderImpl receipt(String receipt) {
            return super.receipt(receipt.trim());
        }
    }

    static PaidOrder create() {
        return new PaidOrderBuilderImpl().amount(1).receipt("r").build();
    }
}

@SuperBuilder(buildMethodName = "make")
class Box<T> {
    T content;

    static class BoxBuilderImpl<T> extends BoxBuilder<T, Box<T>, BoxBuilderImpl<T>> {}
}
//- /app/Invalid.java
package app;

import java.util.function.Supplier;
import lombok.experimental.SuperBuilder;

@SuperBuilder
class Other {
    int a;

    // 名字不是 `OtherBuilderImpl`
    static class /*@other_name*/Custom extends OtherBuilder<Other, Custom> {}
}

@SuperBuilder
class Overloaded {
    int a;

    // 有叫 `build` 的方法，Lombok 不生成 `build()`
    static class /*@overload*/OverloadedBuilderImpl
            extends OverloadedBuilder<Overloaded, OverloadedBuilderImpl> {
        public Overloaded build(int a) { return null; }
    }
}

@SuperBuilder
class Extra {
    int a;

    static class /*@interface*/ExtraBuilderImpl extends ExtraBuilder<Extra, ExtraBuilderImpl>
            implements Supplier<Extra> {}
}

@SuperBuilder
abstract class Base {
    int a;

    static class /*@abstract_outer*/BaseBuilderImpl extends BaseBuilder<Base, BaseBuilderImpl> {}
}
//? diag missing-implementation other_name
//? diag missing-implementation overload
//? diag missing-implementation interface
//? diag missing-implementation abstract_outer
//? diag exact

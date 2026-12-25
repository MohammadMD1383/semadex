//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/experimental/SuperBuilder.java
package lombok.experimental;
public @interface SuperBuilder {}
//- /app/Order.java
package app;
import lombok.Data;
@Data
class Order {
    String id;
    Page<Order> related;
}
//- /app/RushOrder.java
package app;
import lombok.Data;
@Data
class RushOrder extends Order implements Runnable {
    public void run() {}
}
//- /app/Page.java
package app;
import java.util.List;
import lombok.Data;
@Data
class Page<T> {
    T first;
    List<T> items;
}
//- /app/Base.java
package app;
import lombok.experimental.SuperBuilder;
@SuperBuilder
class Base {
    int width;
    int height;
}
//- /app/Panel.java
package app;
import lombok.experimental.SuperBuilder;
@SuperBuilder
class Panel extends Base implements Runnable {
    String title;
    public void run() {}
}
//- /app/Wrong.java
package app;
import java.util.List;
import java.util.Optional;
class Wrong {
    void ship(List<Order> orders) {}
    void assign(List<Order> orders, Order order) {
        List<String> ids = /*@assign*/orders;
        Page<Order> page = /*@getter*/order.getId();
    }
    void argument(List<String> ids, List<Page<Order>> pages) {
        /*@argument*/ship(ids);
        pages./*@add*/add("page");
    }
    Order[] result(List<Order> orders) { return /*@result*/orders; }
    Object cast(String id) { return (Order) /*@cast*/id; }
    boolean test(String id) { return /*@test*/id instanceof Order; }
    boolean inferred(Order order) { return Optional.of(order) instanceof /*@inferred*/Page<Order>; }
}
//- /app/Clean.java
package app;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.stream.Collectors;
class Clean {
    void ship(List<? extends Order> orders) {}
    void open(Panel panel) {}
    void plan(Map<String, List<Runnable>> tasks) {}
    Order fine(List<RushOrder> rush, Page<RushOrder> page, Object any, List<Panel> panels) {
        ship(rush);
        plan(rush.stream().collect(Collectors.groupingBy(Order::getId, Collectors.toList())));
        Page<? extends Order> orders = page;
        Runnable task = page.getFirst();
        List<RushOrder> items = page.getItems();
        boolean known = page.getFirst() instanceof Runnable && any instanceof Order;
        open(Panel.builder().width(1).height(2).build());
        panels.add(Panel.builder().width(1).height(2).build());
        Runnable built = Panel.builder().title("t").width(1).height(2).build();
        Optional<Panel> panel = Optional.of(Panel.builder().width(1).height(2).build());
        return known ? page.getFirst() : new Order().getRelated().getFirst();
    }
}
//? diag type-mismatch assign
//? diag type-mismatch getter
//? diag argument-mismatch argument
//? diag argument-mismatch add
//? diag type-mismatch result
//? diag type-mismatch cast
//? diag type-mismatch test
//? diag type-mismatch inferred
//? diag exact

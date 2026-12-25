//- /app/Item.java
package app;
class Item {
    String sku() { return ""; }
    boolean ok() { return true; }
}
//- /app/Book.java
package app;
class Book extends Item {
    int pages() { return 0; }
}
//- /app/Novel.java
package app;
class Novel extends Book {}
//- /app/Label.java
package app;
class Label {
    Label(Book book) {}
    Label(String text) {}
}
//- /app/Clean.java
package app;
import java.util.*;
import java.util.function.Function;
import java.util.stream.Collectors;
class Clean {
    int supertype(List<Book> books) {
        return books.stream().collect(Collectors.groupingBy(Item::sku)).get("k").get(0).pages()
            + books.stream().collect(Collectors.groupingBy(Object::toString)).get("k").get(0).pages()
            + books.stream().collect(Collectors.groupingBy(Item::sku, Collectors.toSet())).get("k").iterator().next().pages()
            + books.stream().collect(Collectors.partitioningBy(Item::ok)).get(true).get(0).pages()
            + books.stream().collect(Collectors.toMap(Item::sku, Function.identity())).get("k").pages();
    }
    int captured(List<? extends Book> books) {
        return books.stream().collect(Collectors.groupingBy(Book::sku)).get("k").get(0).pages()
            + books.stream().collect(Collectors.groupingBy(Item::sku)).get("k").get(0).pages();
    }
    void wider(List<Book> books) {
        Map<String, List<Item>> direct = books.stream().collect(Collectors.groupingBy(Item::sku));
        Map<String, List<Item>> wrapped =
            Collections.unmodifiableMap(books.stream().collect(Collectors.groupingBy(Item::sku)));
        Map<String, List<Item>> copied = Map.copyOf(books.stream().collect(Collectors.groupingBy(Item::sku)));
        Map<String, List<Book>> exact = books.stream().collect(Collectors.groupingBy(Item::sku));
        Map<String, List<Item>> subtype = books.stream().collect(Collectors.groupingByConcurrent(Item::sku));
        Map<String, List<Item>> filtered =
            Map.copyOf(books.stream().filter(Objects::nonNull).collect(Collectors.groupingBy(Item::sku)));
    }
    void constructor(List<Novel> novels, List<String> names) {
        Map<Label, List<Novel>> exact = novels.stream().collect(Collectors.groupingBy(Label::new));
        Map<Label, Set<Item>> sets = novels.stream().collect(Collectors.groupingBy(Label::new, Collectors.toSet()));
        Map<StringBuilder, List<String>> builders = names.stream().collect(Collectors.groupingBy(StringBuilder::new));
        Map<StringBuilder, List<CharSequence>> chars = names.stream().collect(Collectors.groupingBy(StringBuilder::new));
    }
    void widest(List<Novel> novels) {
        Map<String, Set<Item>> sets = novels.stream().collect(Collectors.groupingBy(Book::sku, Collectors.toSet()));
    }
}
//- /app/Main.java
package app;
import java.util.*;
import java.util.stream.Collectors;
class Main {
    void run(List<Book> books, List<Novel> novels) {
        books.stream().collect(Collectors.groupingBy(Item::sku)).get("k").get(0)./*@nope*/nope();
        Map<Label, List<Item>> label = /*@label*/books.stream().collect(Collectors.groupingBy(Label::new));
        Map<Label, List<Item>> copy = /*@copy*/Map.copyOf(novels.stream().collect(Collectors.groupingBy(Label::new)));
        List<List<Item>> typed = /*@typed*/Collections.singletonList(List.<Book>of());
    }
}
//? diag unresolved-method nope
//? diag type-mismatch label
//? diag type-mismatch copy
//? diag type-mismatch typed
//? diag exact

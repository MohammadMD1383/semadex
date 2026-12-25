//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/experimental/Delegate.java
package lombok.experimental;
public @interface Delegate {
    Class<?>[] types() default {};
    Class<?>[] excludes() default {};
}
//- /app/Dog.java
package app;
import lombok.Data;
@Data
class Dog { String name; }
//- /app/Crud.java
package app;
import java.util.List;
import java.util.Optional;
interface Crud<T, K> {
    List<T> save(Iterable<T> all);
    T save(T one);
    Optional<T> find(K key);
}
//- /app/Repo.java
package app;
interface Repo extends Crud<Dog, Long> {
    Dog find(String name);
}
//- /app/Kennel.java
package app;
import java.util.List;
import lombok.experimental.Delegate;
class Kennel {
    @Delegate List<Dog> dogs;
    public Dog remove(String name) { return null; }
}
//- /app/Service.java
package app;
import lombok.experimental.Delegate;
class Service {
    @Delegate Repo repo;
}
//- /app/Forward.java
package app;
import java.util.List;
import lombok.experimental.Delegate;
class Forward<E> {
    @Delegate List<E> items;
}
//- /app/Partial.java
package app;
import java.util.List;
import lombok.experimental.Delegate;
class Partial {
    interface Skipped { boolean add(Dog dog); }
    @Delegate(excludes = Skipped.class) List<Dog> dogs;
}
//- /app/Typed.java
package app;
import lombok.experimental.Delegate;
class Base {
    interface Finder { Dog find(String name); }
}
class Typed extends Base implements Base.Finder {
    static class Finders implements Base.Finder {
        public String find(Object key) { return ""; }
        public Dog find(String name) { return null; }
    }
    @Delegate(types = Finder.class) Finders finders;
}
//- /app/Hidden.java
package app;
import lombok.experimental.Delegate;
class Node {
    public Dog dog() { return null; }
    public String dog(String name) { return name; }
}
class Tree {
    private static class Node { }
}
interface HasDog { Dog dog(); }
class Hidden extends Tree implements HasDog {
    @Delegate Node node;
    String name = dog("rex");
}
//- /app/Inside.java
package app;
import java.util.List;
import lombok.experimental.Delegate;
class Inside {
    class Member {
        class Inner implements HasDog { @Delegate Node node; }
    }
    void run() {
        new Object() {
            class /*@anonymous*/InAnonymous implements HasDog { @Delegate Node node; }
        };
        class /*@local*/Local implements List<Dog> { @Delegate List<Dog> dogs; }
        class Holder {
            static class /*@nested*/Nested implements HasDog { @Delegate Node node; }
        }
        class Written implements HasDog {
            @Delegate Node node;
            public Dog dog() { return null; }
        }
    }
}
//- /app/Use.java
package app;
import java.util.List;
import java.util.Optional;
class Use {
    void walk(Dog dog) {}
    void all(List<Dog> dogs) {}
    void maybe(Optional<Dog> dog) {}
    void clean(Kennel kennel, Service service, List<Dog> dogs) {
        Dog first = kennel.remove(0);
        walk(kennel.remove("rex"));
        boolean gone = kennel.remove(first);
        Object cast = (Dog) kennel.remove(0);
        walk(service.save(first));
        all(service.save(dogs));
        maybe(service.find(1L));
        walk(service.find("rex"));
    }
    void flag(boolean value) { }
    void clean(Forward<Dog> forward, Partial partial, Typed typed) {
        walk(typed.find("rex"));
        walk(forward.get(0));
        Dog last = forward.remove(0);
        Dog first = partial.remove(0);
        walk(partial.remove(0));
        Object same = (Dog) partial.remove(0);
        boolean gone = partial.remove(last);
        flag(partial.remove(last));
        Object done = (boolean) partial.remove(last);
    }
    void wrong(Kennel kennel, Service service, Forward<Dog> forward, Partial partial, Typed typed, Dog dog) {
        String name = /*@index*/kennel.remove(0);
        List<Dog> own = /*@own*/service.find("rex");
        List<Dog> inherited = /*@inherited*/service.save(dog);
        String generic = /*@generic*/forward.remove(0);
        String removed = /*@excludes*/partial.remove(dog);
        String only = /*@types*/typed.find("rex");
    }
}
//? diag type-mismatch index
//? diag type-mismatch own
//? diag type-mismatch inherited
//? diag type-mismatch generic
//? diag type-mismatch excludes
//? diag type-mismatch types
//? diag missing-implementation anonymous
//? diag missing-implementation local
//? diag missing-implementation nested
//? diag exact

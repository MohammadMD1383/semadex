import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.Map;
import java.util.function.BiFunction;
import java.util.function.BiPredicate;
import java.util.function.Function;
import java.util.function.IntFunction;
import java.util.function.IntSupplier;
import java.util.function.Supplier;
import java.util.function.ToIntFunction;
import java.util.stream.Stream;

interface Shape {
    default int sides() { return 0; }
    static int origin() { return 0; }
}

record Point(int x) implements Shape {}

enum Color { RED }

class Base {
    void base() {}
}

class CleanRefs<T extends CharSequence> extends Base {
    static class Box<V> {
        V value;
        V get() { return value; }
    }

    static int parse(String s) { return 0; }
    int parse(Object o) { return 1; }

    void own() {}

    void refs(List<? extends CharSequence> items) {
        Function<Runnable, String> objectOnInterface = Runnable::toString;
        Function<Shape, Integer> hash = Shape::hashCode;
        BiPredicate<Shape, Object> same = Shape::equals;
        Function<Shape, Class<?>> kind = Shape::getClass;
        Function<int[], Object> copy = int[]::clone;
        IntFunction<String[]> make = String[]::new;
        Runnable self = this::own;
        Runnable parent = super::base;
        Runnable inherited = this::base;
        ToIntFunction<Point> accessor = Point::x;
        ToIntFunction<Point> fromDefault = Point::sides;
        IntSupplier fromStatic = Shape::origin;
        Supplier<Color[]> values = Color::values;
        Function<String, Color> valueOf = Color::valueOf;
        ToIntFunction<Color> ordinal = Color::ordinal;
        Function<Map.Entry<String, Integer>, String> key = Map.Entry::getKey;
        Function<List<String>, Stream<String>> stream = List::stream;
        ToIntFunction<T> length = T::length;
        ToIntFunction<String> overload = CleanRefs::parse;
        BiFunction<String, Integer, Character> unbound = String::charAt;
        Function<Object[], List<Object>> varargs = Arrays::asList;
        BiFunction<Integer, Integer, Integer> boxing = Math::max;
        Function<Box<String>, String> generic = Box::get;
        Supplier<Box<String>> constructor = Box::new;
        Supplier<List<String>> typeArgs = Collections::<String>emptyList;
        Supplier<ArrayList<String>> paramCtor = ArrayList<String>::new;
        ToIntFunction<List<String>> paramType = List<String>::size;
        items.forEach(CharSequence::length);
        items.stream().map(Object::toString).forEach(System.out::println);
        class Local {
            void local() {}
            void use() { Runnable r = this::local; }
        }
        Object anonymous = new Object() {
            void anon() {}
            void use() { Runnable r = this::anon; }
        };
    }

    class Inner {
        void use() {
            Runnable outer = CleanRefs.this::own;
            Runnable outerSuper = CleanRefs.super::base;
        }
    }

    <U extends Number> void bounded() {
        ToIntFunction<U> value = U::intValue;
    }
}
//? diag none

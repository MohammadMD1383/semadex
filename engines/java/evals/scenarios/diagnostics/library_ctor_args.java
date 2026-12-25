//- /lib/Box.java lib:lib
package lib;

public class Box<T> {
    public Box() {}
    public Box(T t) {}

    public class Inner {
        public Inner(T t) {}
        public Inner(int n, T t) {}
    }

    public class Plain {
        public Plain(int n) {}
    }

    public static class Nested {
        public Nested(String s) {}
    }

    public static class Varargs {
        public Varargs(String... parts) {}
    }
}
//- /Main.java
import java.io.File;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Scanner;

import lib.Box;

class Main {
    void consume(List<String> names) {}

    void bad() {
        new /*@arraylist_array*/ArrayList<String>(new String[0]);
        new /*@arraylist_arity*/ArrayList<String>("a", "b");
        new /*@scanner*/Scanner();
        new /*@thread*/Thread(1, 2);
        new /*@builder*/StringBuilder(1, 2, 3);
        new /*@integer*/Integer();
        new Box./*@nested*/Nested(1);
    }

    void good(Box<String> box, List<String> names) {
        new ArrayList<>();
        new ArrayList<>(List.of(1));
        new ArrayList<String>(10);
        new ArrayList<String>(names);
        new String("x");
        new File("a");
        new HashMap<>();
        new HashMap<>(Map.of("a", 1));
        new Thread(() -> {});
        new Scanner("x");
        new StringBuilder("x");
        new StringBuilder(10);
        List<String> target = new ArrayList<>();
        target.add("x");
        consume(target);
        new ProcessBuilder("a", "b");
        new ProcessBuilder();
        // 非静态成员类的构造器带着合成的外层实例形参：正确的调用不能报
        box.new Inner("x");
        box.new Inner(1, "x");
        box.new Plain(1);
        new Box.Nested("x");
        new Box.Varargs("a", "b");
        new Box.Varargs();
        Box<String> inferred = new Box<>("x");
        inferred.hashCode();
    }
}
//? diag argument-mismatch arraylist_array
//? diag argument-mismatch arraylist_arity
//? diag argument-mismatch scanner
//? diag argument-mismatch thread
//? diag argument-mismatch builder
//? diag argument-mismatch integer
//? diag argument-mismatch nested
//? diag exact

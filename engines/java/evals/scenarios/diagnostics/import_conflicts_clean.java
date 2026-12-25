//- /app/List.java
package p;

class List {}
//- /app/Main.java
package p;

import java.util.List;

class Main {
    List<String> names;
}
//- /app/Nested.java
import java.util.List;
import java.util.Map;

class Nested {
    java.util.List<String> list;
    Map<String, String> map;

    static class List {}
}
//- /app/Duplicate.java
import java.util.List;
import java.util.List;

class Duplicate {
    List<String> names;
}
//- /app/Self.java
package self;

import self.List;

class List {}
//? diag none

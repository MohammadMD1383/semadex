//- /lib/Base.java
package lib;

public class Base {
    static class Entry {}
}
//- /lib/Use.java
package lib;

class Use {
    void f(p.Sub./*@qualified*/Entry e) {}
}
//- /lib/Same.java
package lib;

class Same extends Base {
    Entry make() {
        return new Entry();
    }
}
//- /q/Entry.java
package q;

public class Entry {
    public void hello() {}
}
//- /p/Sub.java
package p;

import q.Entry;

public class Sub extends lib.Base {
    void simple(Entry e) {
        e.hello();
    }
}
//- /p/Recent.java
package p;

import java.util.Comparator;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Map.Entry;
import java.util.Set;

class Recent extends LinkedHashMap<String, String> {
    Set<Entry<String, String>> copy() {
        Map<String, String> m = new LinkedHashMap<>();
        return m.entrySet();
    }

    Comparator<Entry<String, Integer>> byKey() {
        return Entry.comparingByKey();
    }

    Map<String, String> bounded() {
        return new LinkedHashMap<>() {
            @Override
            protected boolean removeEldestEntry(Entry<String, String> eldest) {
                Comparator<Entry<String, Integer>> order = Entry.comparingByKey();
                return order != null && size() > 8;
            }
        };
    }
}
//? diag unresolved-type qualified
//? diag exact

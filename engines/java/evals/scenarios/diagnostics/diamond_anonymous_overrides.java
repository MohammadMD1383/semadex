import java.util.Comparator;

class Main {
    void m() {
        Comparator<String> weaker = new Comparator<>() {
            int /*@weaker*/compare(String a, String b) { return 0; }
        };
        Comparator<String> staticOverride = new Comparator<>() {
            static int /*@staticOverride*/compare(String a, String b) { return 0; }
        };
        Comparator<String> badReturn = new /*@badReturnClass*/Comparator<>() {
            public Object /*@badReturn*/compare(String a, String b) { return 0; }
        };
        Comparator<String> missing = new /*@missing*/Comparator<>() {};
    }
}
//? diag invalid-override weaker
//? diag invalid-override staticOverride
//? diag missing-implementation badReturnClass
//? diag invalid-override badReturn
//? diag missing-implementation missing
//? diag exact

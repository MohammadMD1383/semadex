import java.io.Reader;
import java.io.StringReader;

class Main {
    String text = """
        try { }
        """;

    // try { }
    void resourcesOnly(Reader reader) throws Exception {
        try (Reader r = reader) {
        }
        try (reader) {
        }
        try (var s = new StringReader("")) {
        }
    }

    void caught() {
        try {
            System.out.println();
        } catch (RuntimeException e) {
            System.out.println(e);
        }
    }

    void cleanup() {
        try {
            System.out.println();
        } finally {
            System.out.println();
        }
    }

    Runnable lambda = () -> {
        try {
            System.out.println();
        } catch (IllegalStateException | IllegalArgumentException e) {
            System.out.println(e);
        } finally {
            System.out.println();
        }
    };
}
//? diag none

import java.util.List;

class EscapedComment {
    // \u005c\\\u000a Object field = new List<String>[1];

    void m() {
        // \u005c\\\u000a Object local = new List<String>[1];
        // \uD800\\\u000a Object surrogate = new <String> Object[1];
    }
}
//? diag none

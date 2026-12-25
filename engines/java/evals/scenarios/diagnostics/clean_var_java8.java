import java.util.List;

class var {}

class Uses {
    var field;
    var[] fields;
    List<var> list;

    var get(var v) { return v; }

    void call(Accept accept) {
        accept.accept(new var(), 1);
    }
}

interface Accept {
    void accept(var a, int b);
}
//? level 8
//? diag none

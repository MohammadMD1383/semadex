import java.util.List;

class Self</*@self*/T extends T> { }

class New<T> { Object o = new /*@newT*/T(); }

class Lit<T> { Object o = /*@lit*/T.class; }

class Cap {
    void write(List<? extends Number> up) { up./*@add*/add(1); }
    void read(List<? super Integer> down) { Integer i = /*@read*/down.get(0); }
}

class Arity { List</*@arity*/String, Integer> l; }
//? diag cyclic-inheritance self
//? diag type-mismatch newT
//? diag type-mismatch lit
//? diag argument-mismatch add
//? diag type-mismatch read
//? diag type-mismatch arity
//? diag exact

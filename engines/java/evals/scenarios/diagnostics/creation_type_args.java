import java.util.ArrayList;
import java.util.List;
import java.util.Map;

class CreationTypeArgs<T> {
    static class Outer<V> {
        class In {}
    }

    static class Box<U> {
        <Z> Box(Z seed) {}
    }

    Object typeArgs = new /*@typeArgs*/<Integer> Object[3];
    Object diamond = new Object/*@diamond*/<>[3];
    Object concrete = new /*@concrete*/ArrayList<T>[3];
    Object nested = new /*@nested*/List<String>[3][];
    Object initializer = new /*@initializer*/List<String>[] {};
    Object mixed = new /*@mixed*/Map.Entry<String, ?>[2];
    Object qualified = new /*@qualified*/Outer<String>.In[2];
    Object explicitDiamond = new <Integer> Box/*@explicitDiamond*/<>("seed");

    <M> Object methodTypeParam() {
        return new /*@methodTypeParam*/M[1];
    }

    <C> CreationTypeArgs(C seed) {
        Object ctorTypeParam = new /*@ctorTypeParam*/C[1];
    }

    Object anonymous = new Object() {
        Object inner = new /*@anonymous*/List<String>[1];
    };
}
//? diag type-mismatch typeArgs
//? diag type-mismatch diamond
//? diag type-mismatch concrete
//? diag type-mismatch nested
//? diag type-mismatch initializer
//? diag type-mismatch mixed
//? diag type-mismatch qualified
//? diag type-mismatch explicitDiamond
//? diag type-mismatch methodTypeParam
//? diag type-mismatch ctorTypeParam
//? diag type-mismatch anonymous
//? diag only type-mismatch
//? diag exact

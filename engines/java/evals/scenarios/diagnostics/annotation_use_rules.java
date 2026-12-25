@interface IntElem { int v(); }
@IntElem(v = /*@str_to_int*/"s")
class C1 {}

@interface Lossy { int v(); }
@Lossy(v = /*@lossy*/1.5)
class C2 {}

@interface NullInt { int v(); }
@NullInt(v = /*@null_int*/null)
class C3 {}

@interface ClassElem { Class<?> value(); }
@ClassElem(/*@str_to_class*/"x")
class C4 {}

@interface Missing { int value(); }
@/*@missing*/Missing
class C5 {}

@interface UnknownElem { int value(); }
@/*@unknown_owner*/UnknownElem(/*@unknown*/x = 1)
class C6 {}

@interface Duplicate { int value(); }
@Duplicate(value = 1, /*@duplicate*/value = 2)
class C7 {}

@interface Shorthand { int x(); }
@/*@shorthand_owner*/Shorthand(/*@shorthand*/1)
class C8 {}

//? diag invalid-annotation str_to_int
//? diag invalid-annotation lossy
//? diag invalid-annotation null_int
//? diag invalid-annotation str_to_class
//? diag invalid-annotation missing
//? diag invalid-annotation unknown_owner
//? diag invalid-annotation unknown
//? diag invalid-annotation duplicate
//? diag invalid-annotation shorthand_owner
//? diag invalid-annotation shorthand
//? diag only invalid-annotation

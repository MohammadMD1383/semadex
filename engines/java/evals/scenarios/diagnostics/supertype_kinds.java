class A { }
final class FA { }
enum E { X }
@interface Ann { }
interface Empty { }

class B implements /*@impl_class*/A { }
interface I extends /*@itf_ext_class*/A { }
class D extends /*@ext_enum*/E { }
class /*@impl_ann*/F implements Ann { }
class G extends /*@ext_itf*/Empty { }
class H extends /*@ext_final*/FA { }

//? diag invalid-supertype impl_class
//? diag invalid-supertype itf_ext_class
//? diag invalid-supertype ext_enum
//? diag missing-implementation impl_ann
//? diag invalid-supertype ext_itf
//? diag illegal-modifiers ext_final
//? diag exact

final class FinalBase {}

class ExtendsFinal extends /*@extends_final*/FinalBase {}

class ImplementsFinal implements /*@implements_final*/FinalBase {}

abstract class AbstractBody {
    abstract void /*@abstract_body*/f() {}
}

abstract final class /*@abstract_final_class*/D {}

class PrivateAbstract {
    private abstract void /*@private_abstract*/f();
}

class StaticAbstract {
    static abstract void /*@static_abstract*/g();
}

final enum /*@final_enum*/G { A }

interface DefaultFinal {
    default final void /*@final_default*/m() {}
}

interface StaticFinal {
    static final void /*@final_static*/n() {}
}

abstract class AbstractFinalMethod {
    abstract final void /*@abstract_final_method*/m();
}

abstract class AbstractNative {
    abstract native void /*@abstract_native*/m();
}

abstract class AbstractSynchronized {
    abstract synchronized void /*@abstract_sync*/m();
}

final interface /*@final_interface*/FI {}

abstract enum /*@abstract_enum*/AE { A }

abstract record /*@abstract_record*/AR() {}

class AnonymousFinal {
    Object o = new /*@anon_final*/FinalBase() {};
}

class UnresolvedSuper extends /*@unresolved*/MissingType {}
//? diag illegal-modifiers extends_final
//? diag invalid-supertype implements_final
//? diag illegal-modifiers abstract_body
//? diag illegal-modifiers abstract_final_class
//? diag illegal-modifiers private_abstract
//? diag illegal-modifiers static_abstract
//? diag illegal-modifiers final_enum
//? diag illegal-modifiers final_default
//? diag illegal-modifiers final_static
//? diag illegal-modifiers abstract_final_method
//? diag illegal-modifiers abstract_native
//? diag illegal-modifiers abstract_sync
//? diag illegal-modifiers final_interface
//? diag illegal-modifiers abstract_enum
//? diag illegal-modifiers abstract_record
//? diag illegal-modifiers anon_final
//? diag unresolved-type unresolved
//? diag exact

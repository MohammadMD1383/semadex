interface D1 { default void f() { } }
interface D2 { default void f() { } }
interface DSub extends D1 { }
interface DRedecl extends D1, D2 { default void f() { } }

class COverrides implements D1, D2 { public void f() { } }
class COneDefault implements D1 { }
class CSub implements D1, DSub { }
class CRedecl implements D1, DRedecl { }

class ProvidesConcrete { public void f() { } }
class CSubclassConcrete extends ProvidesConcrete implements D1, D2 { }

class ProvidesDefault implements D1 { }
class CSubclassDefault extends ProvidesDefault { }

interface ODefault extends D1 { default void f() { } }
class CDefaultRedeclared implements ODefault { }

interface OAbstract extends D1 { void f(); }
abstract class PAbstract implements OAbstract { }
class PConcrete implements OAbstract { public void f() { } }

interface IGeneric<T> { default void g(T t) { } }
interface IGenericString extends IGeneric<String> { default void g(String t) { } }
class CGenericDefault implements IGenericString { }

interface IRaw<T> { default void h(T t) { } }
interface JRaw extends IRaw { default void h(Object t) { } }
class CRawDefault implements JRaw { }

interface IRawAbstract<T> { void k(T t); }
interface JRawAbstract extends IRawAbstract { default void k(Object t) { } }
class CRawAbstract implements JRawAbstract { }
//? diag none

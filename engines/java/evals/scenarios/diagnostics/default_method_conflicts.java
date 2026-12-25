interface D1 { default void f() { } }
interface D2 { default void f() { } }
interface A1 { void f(); }

class /*@unrelated*/CUnrelated implements D1, D2 { }
abstract class /*@unrelated_abstract*/CUnrelatedAbstract implements D1, D2 { }
interface /*@unrelated_iface*/IUnrelated extends D1, D2 { }

class /*@abstract_default*/CDefaultAbstract implements D1, A1 { }
abstract class /*@abstract_default_abstract*/CDefaultAbstractAbstract implements D1, A1 { }
interface /*@abstract_default_iface*/IDefaultAbstract extends D1, A1 { }

interface OAbstract extends D1 { void f(); }
class /*@abstract_redeclaration*/PImplementsOAbstract implements OAbstract { }

interface ODefault extends D1 { default void f() { } }
class CInterfaceRedecl implements ODefault { }

class COverrides implements D1, D2 { public void f() { } }

class ProvidesConcrete { public void f() { } }
class CSubclassConcrete extends ProvidesConcrete implements D1, D2 { }

class ProvidesDefault implements D1 { }
class /*@via_superclass*/CInheritedDefaultViaSuper extends ProvidesDefault implements D2 { }

interface DSub extends D1 { }
class CSubinterface implements D1, DSub { }

interface DSubRedecl extends D1 { default void f() { } }
class CSubinterfaceRedecl implements D1, DSubRedecl { }

abstract class ProvidesAbstract { public abstract void f(); }
class /*@super_abstract*/CSuperAbstract extends ProvidesAbstract implements D1 { }
abstract class ASuperAbstract extends ProvidesAbstract implements D1 { }

abstract class AbstractIface implements A1 { }
class /*@abstract_via_super*/CAbstractViaSuper extends AbstractIface implements D2 { }

interface IGeneric<T> { default void g(T t) { } }
interface IGenericString extends IGeneric<String> { default void g(String t) { } }
class CGenericDefault implements IGenericString { }
//? diag incompatible-defaults unrelated
//? diag incompatible-defaults unrelated_abstract
//? diag incompatible-defaults unrelated_iface
//? diag missing-implementation abstract_default
//? diag incompatible-defaults abstract_default_abstract
//? diag incompatible-defaults abstract_default_iface
//? diag missing-implementation abstract_redeclaration
//? diag incompatible-defaults via_superclass
//? diag missing-implementation super_abstract
//? diag missing-implementation abstract_via_super
//? diag exact

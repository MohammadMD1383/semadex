//- /app/Shape.java
package app;

sealed interface Shape permits OkFinal, OkSealed, OkOpen, OkRecord, OkEnum, PlainClass, AbstractClass, PlainIface {}
//- /app/OkFinal.java
package app;

final class OkFinal implements Shape {}
//- /app/OkSealed.java
package app;

sealed class OkSealed implements Shape permits OkLeaf {}
//- /app/OkLeaf.java
package app;

final class OkLeaf extends OkSealed {}
//- /app/OkOpen.java
package app;

non-sealed class OkOpen implements Shape {}
//- /app/OkRecord.java
package app;

record OkRecord(int value) implements Shape {}
//- /app/OkEnum.java
package app;

enum OkEnum implements Shape { ONE }
//- /app/PlainClass.java
package app;

class /*@plain_class*/PlainClass implements Shape {}
//- /app/AbstractClass.java
package app;

abstract class /*@abstract_class*/AbstractClass implements Shape {}
//- /app/PlainIface.java
package app;

interface /*@plain_iface*/PlainIface extends Shape {}
//- /app/Orphan.java
package app;

/*@orphan*/non-sealed class Orphan {}
//- /app/Base.java
package app;

sealed class Base permits OpenWithPermits {}
//- /app/OpenWithPermits.java
package app;

non-sealed class OpenWithPermits extends Base /*@permits*/permits Free {}
//- /app/Free.java
package app;

class Free extends OpenWithPermits {}
//- /app/Root.java
package app;

sealed interface Root permits Middle {}
//- /app/Middle.java
package app;

non-sealed class Middle implements Root {}
//- /app/Indirect.java
package app;

/*@indirect*/non-sealed class Indirect extends Middle {}
//- /app/FinalSealed.java
package app;

final /*@final_sealed*/sealed class FinalSealed {}
//- /app/FinalNonSealed.java
package app;

final /*@final_non_sealed*/non-sealed class FinalNonSealed {}
//- /app/SealedNonSealed.java
package app;

sealed /*@sealed_non_sealed*/non-sealed class SealedNonSealed {}
//? diag sealed-subtype plain_class
//? diag sealed-subtype abstract_class
//? diag sealed-subtype plain_iface
//? diag sealed-subtype orphan
//? diag sealed-subtype permits
//? diag sealed-subtype indirect
//? diag sealed-subtype final_sealed
//? diag sealed-subtype final_non_sealed
//? diag sealed-subtype sealed_non_sealed
//? diag exact

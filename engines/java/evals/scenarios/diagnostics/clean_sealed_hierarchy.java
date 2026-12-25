//- /app/Shape.java
package app;

sealed interface Shape permits Circle, Square, Group, Sub, Unit, OpenClass {}

record Circle(double r) implements Shape {}
final class Square implements Shape {}
sealed interface Group extends Shape permits Pair, Open {}
record Pair(Circle a, Circle b) implements Group {}
non-sealed interface Open extends Group {}
abstract sealed class Sub implements Shape permits Leaf {}
final class Leaf extends Sub {}
enum Unit implements Shape { ONE }
non-sealed class OpenClass implements Shape {}
//- /app/Expr.java
package app;

sealed abstract class Expr permits Num, Add {}
final class Num extends Expr {}
non-sealed class Add extends Expr {}
class ExtendedAdd extends Add {}
//- /app/More.java
package app;

class More implements Open {}
class MoreChild extends More {}
final class FinalMore extends More {}
//- /app/NewRoot.java
package app;

sealed class NewRoot extends OpenClass permits NewLeaf {}
final class NewLeaf extends NewRoot {}
//? diag none

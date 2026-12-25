// 合法继承：多层单链，以及两条路径到同一个祖先的菱形（类和接口都有）。
interface Root {}
interface Left extends Root {}
interface Right extends Root {}
interface Diamond extends Left, Right {}

class Base implements Left {}
class Middle extends Base {}
class Leaf extends Middle {}
class Both extends Leaf implements Right, Diamond {}

//? diag none

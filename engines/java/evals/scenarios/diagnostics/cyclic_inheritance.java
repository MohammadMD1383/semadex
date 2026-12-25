class /*@a*/A extends B {}
class /*@b*/B extends A {}

class /*@self*/Self extends Self {}

interface /*@i*/I extends J {}
interface /*@j*/J extends I {}

//? diag cyclic-inheritance a
//? diag cyclic-inheritance b
//? diag cyclic-inheritance self
//? diag cyclic-inheritance i
//? diag cyclic-inheritance j
//? diag exact

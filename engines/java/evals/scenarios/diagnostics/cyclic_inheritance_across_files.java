//- /app/A.java
package app;

class /*@a*/A extends B {}
//- /app/B.java
package app;

class /*@b*/B extends A {}
//? diag cyclic-inheritance a
//? diag cyclic-inheritance b
//? diag exact

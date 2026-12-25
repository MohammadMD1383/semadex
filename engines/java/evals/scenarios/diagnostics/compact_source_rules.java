//- /app/Ctor.java
/*@ctor*/Compact() { }
void main() { }

//- /app/CtorMain.java
/*@ctorMain*/Main() { }
void main() { }

//- /app/Abs.java
abstract void /*@absM*/absM();
void main() { }

//- /app/StaticCtx.java
int field = 1;
void instanceMethod() { }
static void s() {
    /*@call*/instanceMethod();
    System.out.println(/*@read*/field);
}
void main() { }

//? diag compact-source-file ctor
//? diag compact-source-file ctorMain
//? diag missing-implementation absM
//? diag static-context call
//? diag static-context read
//? diag exact

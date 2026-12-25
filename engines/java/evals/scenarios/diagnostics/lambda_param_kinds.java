import java.util.function.IntBinaryOperator;

class Lambdas {
    IntBinaryOperator varImplicit = /*@vi*/(x, var y) -> x + y;
    IntBinaryOperator varExplicit = /*@ve*/(int x, var y) -> x + y;
    IntBinaryOperator implicitExplicit = /*@ie*/(int x, y) -> x + y;
    IntBinaryOperator explicitImplicit = /*@ei*/(x, int y) -> x + y;
    IntBinaryOperator finalVar = /*@fv*/(final var x, int y) -> x + y;

    void body() {
        // Long enough for the diagnostics of this body to be cached on their own.
        IntBinaryOperator inBody = /*@body*/(var x, y) -> x + y;
        IntBinaryOperator fine = (var x, var y) -> x - y;
        IntBinaryOperator alsoFine = (int x, int y) -> x * y;
        IntBinaryOperator implicitFine = (x, y) -> x / y;
        System.out.println(inBody.applyAsInt(1, 2) + fine.applyAsInt(3, 4)
                + alsoFine.applyAsInt(5, 6) + implicitFine.applyAsInt(7, 8));
        System.out.println("padding to make this method body longer than the caching threshold");
        System.out.println("padding to make this method body longer than the caching threshold");
    }
}
//? diag invalid-lambda-parameters vi
//? diag invalid-lambda-parameters ve
//? diag invalid-lambda-parameters ie
//? diag invalid-lambda-parameters ei
//? diag invalid-lambda-parameters fv
//? diag invalid-lambda-parameters body
//? diag only invalid-lambda-parameters
//? diag exact

interface Named {
}

interface Sized {
}

public class /*@publicName*/Other implements Named, Sized, /*@repeated*/Named {
}

interface Both extends Named, /*@repeatedExtends*/Named {
}

enum Kind implements Sized, /*@repeatedEnum*/Sized {
    A
}

class Base {
}

class Twice implements /*@classOnce*/Base, /*@classTwice*/Base {
}

interface Printable {
    default String /*@toString*/toString() {
        return "printable";
    }

    default int /*@hashCode*/hashCode() {
        return 1;
    }
}
//? diag public-type-file-name publicName
//? diag invalid-supertype repeated
//? diag invalid-supertype repeatedExtends
//? diag invalid-supertype repeatedEnum
//? diag invalid-supertype classOnce
//? diag invalid-supertype classTwice
//? diag invalid-override toString
//? diag invalid-override hashCode
//? diag exact
import java.io.StringReader;
import java.util.List;
import java.util.function.Function;

class Holder {
    /*@field*/var name = "";
    var/*@fieldarr*/[] names = null;

    /*@ret*/var get() { return null; }

    void take(/*@param*/var x, /*@varargs*/var... rest) {}

    Holder(/*@ctor*/var x) {}
}

record Point(/*@comp*/var x) {}

class Base extends /*@ext*/var {}

class Uses {
    void body(String[] words, String[][] grid, Object o) throws Exception {
        // Long enough for the diagnostics of this body to be cached on their own.
        /*@localarr*/var[] copy = words;
        for (/*@foreacharr*/var[] row : grid) {
            System.out.println(row.length);
        }
        try (/*@resarr*/var[] readers = new StringReader[0]) {
            System.out.println(readers.length);
        }
        List</*@typearg*/var> items = null;
        Object cast = (/*@cast*/var) o;
        boolean test = o instanceof /*@inst*/var;
        Function<String[], String> first = (var /*@lambdaarr*/s[]) -> s[0];
        try {
            System.out.println(copy.length + items.size());
        } catch (/*@catch*/var e) {
            System.out.println(e);
        }
    }

    int patterns(Object o) {
        if (o instanceof /*@pattern*/var v) {
            return 1;
        }
        return switch (o) {
            case /*@casevar*/var x -> 2;
        };
    }
}
//? diag illegal-var field
//? diag illegal-var fieldarr
//? diag illegal-var ret
//? diag illegal-var param
//? diag illegal-var varargs
//? diag illegal-var ctor
//? diag illegal-var comp
//? diag illegal-var ext
//? diag illegal-var localarr
//? diag illegal-var foreacharr
//? diag illegal-var resarr
//? diag illegal-var typearg
//? diag illegal-var cast
//? diag illegal-var inst
//? diag illegal-var lambdaarr
//? diag illegal-var catch
//? diag illegal-var pattern
//? diag illegal-var casevar
//? diag only illegal-var
//? diag exact

class Main {
    int calc(int x) { return x * 2; }

    int repeat(int n) {
        return /*@call1*/calc(n)/*@call2*/ + calc(n);
    }

    String keys() {
        return /*@lit1*/"|"/*@lit2*/ + "x" + "|";
    }

    String one() {
        return /*@one*/"z";
    }

    int size() { return 1; }

    int twice() {
        return /*@field1*/size()/*@field2*/ + size();
    }
}
//? assist extract_variable#1 call1 call2 ; has "int calc = calc(n);" ; has "return calc + calc(n);" ; lacks "return calc + calc;"
//? assist extract_variable#2 call1 call2 ; has "int calc = calc(n);" ; has "return calc + calc;"
//? assist extract_constant#1 lit1 lit2 ; has "return EXTRACTED + \"x\" + \"|\";" ; has "private static final String EXTRACTED = \"|\";"
//? assist extract_constant#2 lit1 lit2 ; has "return EXTRACTED + \"x\" + EXTRACTED;" ; has "private static final String EXTRACTED = \"|\";"
//? noassist extract_constant#2 one
//? assist extract_field#2 field1 field2 ; has "private final int size = size();" ; has "return size + size;"

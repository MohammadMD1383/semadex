import java.util.List;

class Main {
    void compare(int i, long l, double d, char c, boolean z, float f, short s, byte b,
                 Integer boxedInt, Long boxedLong, Double boxedDouble,
                 Character boxedChar, Boolean boxedBool,
                 Object o, Number number, String text, List<String> list,
                 Integer otherInt) {
        boolean ok1 = i == boxedInt;
        boolean ok2 = i == boxedLong;
        boolean ok3 = i == boxedDouble;
        boolean ok4 = i == boxedChar;
        boolean ok5 = z == boxedBool;
        boolean ok6 = l == boxedInt;
        boolean ok7 = d == boxedChar;
        boolean ok8 = c == boxedInt;
        boolean ok9 = f == boxedLong;
        boolean ok10 = s == boxedInt;
        boolean ok11 = b == boxedInt;

        boolean ref1 = o == text;
        boolean ref2 = number == boxedInt;
        boolean ref3 = boxedInt == o;
        boolean ref4 = text == text;
        boolean ref5 = list == o;
        boolean ref6 = boxedChar == boxedChar;
        boolean ref7 = boxedInt == otherInt;
        boolean ref8 = boxedBool == o;
        boolean ref9 = list == list;
        boolean ref10 = boxedInt == null;
        boolean ref11 = o == null;

        System.out.println("" + ok1 + ok2 + ok3 + ok4 + ok5 + ok6 + ok7 + ok8 + ok9 + ok10
                + ok11 + ref1 + ref2 + ref3 + ref4 + ref5 + ref6 + ref7 + ref8 + ref9 + ref10
                + ref11);
    }
}
//? diag none

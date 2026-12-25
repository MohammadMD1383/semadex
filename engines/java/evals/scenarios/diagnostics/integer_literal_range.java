// JLS 3.10.1: out-of-range int/long literals are rejected by javac
// ("integer number too large"). Hex/octal/binary literals are 32/64-bit bit
// patterns and may fill all the bits; the boundary negatives below must stay clean.
class IntegerLiteralRange {
    // Rejected: decimal int > 2147483647 (2147483648 only as operand of unary minus).
    int decInt = /*@dec_int*/2147483648;
    long intToLong = /*@int_to_long*/2147483648; // the int literal itself is too large
    int decIntBig = /*@dec_int_big*/2147483649;
    long maxLongPlusOne = /*@max_long_plus_one*/9223372036854775808L;
    long maxLongPlusTwo = /*@max_long_plus_two*/9223372036854775809L;
    long huge = /*@huge*/99999999999999999999999999999999999999999L;

    // Rejected: hex/octal/binary values that do not fit in 32/64 bits.
    int hex33 = /*@hex33*/0x1_0000_0000;
    int oct33 = /*@oct33*/040000000000; // octal 2^32
    int bin33 = /*@bin33*/0b100000000000000000000000000000000;
    long hex65 = /*@hex65*/0x1_0000_0000_0000_0000L;

    // Accepted boundaries — must produce no diagnostics.
    int maxInt = 2147483647;
    int minInt = -2147483648;
    int hexIntAllBits = 0xFFFFFFFF;
    int hexIntSign = 0x80000000;
    int octIntAllBits = 037777777777; // octal 2^32 - 1
    int octIntSign = 020000000000; // octal 2^31
    int binIntAllBits = 0b11111111111111111111111111111111;
    int underscoredMax = 2_147_483_647;
    int underscoredMin = -2_147_483_648;
    int minusInExpr = 1 + -2147483648; // literal is operand of unary minus
    long maxLong = 9223372036854775807L;
    long minLong = -9223372036854775808L;
    long hexLongAllBits = 0xFFFFFFFFFFFFFFFFL;
    long hexLongSign = 0x8000000000000000L;
    long octLongAllBits = 01777777777777777777777L;
    long validLong = 2147483648L;
    long validHexLong = 0xFFFFFFFFL;
}
//? diag integer-literal-out-of-range dec_int
//? diag integer-literal-out-of-range int_to_long
//? diag integer-literal-out-of-range dec_int_big
//? diag integer-literal-out-of-range max_long_plus_one
//? diag integer-literal-out-of-range max_long_plus_two
//? diag integer-literal-out-of-range huge
//? diag integer-literal-out-of-range hex33
//? diag integer-literal-out-of-range oct33
//? diag integer-literal-out-of-range bin33
//? diag integer-literal-out-of-range hex65
//? diag only integer-literal-out-of-range
//? diag exact

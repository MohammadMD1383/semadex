class Main {
    static final boolean FLAG = true;
    static final int SMALL = 2;

    void legal(boolean flag, byte b1, byte b2, short sh1, short sh2, char c1, char c2) {
        byte constByte = true ? 1 : 2;
        short constShort = true ? 1 : 2;
        char constChar = true ? 1 : 2;
        byte constField = FLAG ? 1 : 2;
        final boolean localFlag = true;
        byte constLocal = localFlag ? 1 : 2;
        byte constCondition = (1 == 1) ? 1 : 2;
        byte sameByte = flag ? b1 : b2;
        short narrower = flag ? b1 : b2;
        char sameChar = flag ? c1 : c2;
        short sameShort = flag ? sh1 : sh2;
        long widenLong = flag ? 1 : 2;
        double widenDouble = flag ? 1 : 2;
        int sameInt = flag ? 1 : 2;
        byte castBranches = flag ? (byte) 1 : (byte) 2;
        byte literalNarrowing = flag ? b1 : 2;
        byte binaryConstant = flag ? b1 : 1 + 1;
        byte castConstant = flag ? b1 : (int) 2;
        byte fieldConstant = flag ? b1 : SMALL;
        System.out.println("" + constByte + constShort + constChar + constField + constLocal
            + constCondition + sameByte + narrower + sameChar + sameShort + widenLong
            + widenDouble + sameInt + castBranches + literalNarrowing + binaryConstant
            + castConstant + fieldConstant);
    }
}
//? diag none

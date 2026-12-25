class Main {
    static final int FIELD = 10;

    void constants(int n, short sh) {
        byte ok1 = 10 + 20;
        byte ok2 = -128;
        byte ok3 = 127 + 0;
        short ok4 = 32767 + 0;
        char ok5 = 65535 + 0;
        char ok6 = 0 - 1 + 1;
        byte ok7 = (byte) 200;
        short ok8 = (short) 40000;
        char ok9 = (char) -1;
        byte ok10 = 1 << 6;
        byte ok11 = 0xFFFFFFFF;
        byte ok12 = (byte) n;
        short ok13 = sh;
        int ok14 = n + 1;
        byte ok15 = 100 + 20;
        short ok16 = 30000 + 100;
        char ok17 = 60000 + 100;
        byte ok18 = (1 + 2) * 3;
        byte ok19 = 1 - 129;
        char ok20 = -1 + 65536;
        byte ok21 = 128 - 1;
        byte ok22 = FIELD;
    }
}
//? diag none

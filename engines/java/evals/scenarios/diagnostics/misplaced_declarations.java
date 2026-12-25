class Main {
    void statements(boolean b, int[] values) {
        if (b) /*@ifVar*/int x = 0;
        if (b) {
        } else /*@elseVar*/int y = 0;
        while (b) /*@whileClass*/class Local {
        }
        for (int i = 0; i < 1; i++) /*@forVar*/int z = 0;
        for (int v : values) /*@foreachRecord*/record R() {
        }
        do /*@doVar*/int w = 0; while (b);
        label: /*@labeledVar*/int u = 0;
    }

    int[] missing = /*@dimMissing*/new int[];
    int[][] both = /*@both*/new int[2][] {{1}};
}

interface Shape {
    /*@staticInit*/static {
    }
}

@interface Tag {
    /*@instanceInit*/{
    }
}
//? diag not-allowed-here ifVar
//? diag not-allowed-here elseVar
//? diag not-allowed-here whileClass
//? diag not-allowed-here forVar
//? diag not-allowed-here foreachRecord
//? diag not-allowed-here doVar
//? diag not-allowed-here labeledVar
//? diag invalid-array-creation dimMissing
//? diag invalid-array-creation both
//? diag not-allowed-here staticInit
//? diag not-allowed-here instanceInit
//? diag exact
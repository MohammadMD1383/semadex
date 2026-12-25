class Main {
    void invalid(long l, float f, double d, boolean z) {
        switch (/*@long*/l) {}
        switch (/*@float*/f) {}
        switch (/*@double*/d) {}
        switch (/*@boolean*/z) {}
    }

    int expression(long l) {
        return switch (/*@expr*/l) {
            default -> 0;
        };
    }
}
//? diag feature-not-available long
//? diag feature-not-available float
//? diag feature-not-available double
//? diag feature-not-available boolean
//? diag feature-not-available expr
//? diag exact

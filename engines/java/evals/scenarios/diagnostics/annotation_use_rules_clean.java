@interface Inner { int n() default 0; }

@interface Clean {
    int i();
    int sum();
    int neg();
    char c();
    byte b();
    short s();
    long l();
    float f();
    double d();
    boolean z();
    String str();
    Class<?> cls();
    int[] arr();
    int[] single();
    String[] strs();
    Inner nested();
    Inner[] nestedArr();
    String maybe();
}

class Constants { static final int K = 3; }

@Clean(i = 1, sum = 1 + 2, neg = -1, c = 'x', b = 1, s = 1, l = 1, f = 1, d = 1.5,
       z = true, str = "a" + "b", cls = String.class, arr = {1, 2}, single = 1,
       strs = "a", nested = @Inner, nestedArr = @Inner, maybe = "m")
class Main {}

@Deprecated
@SuppressWarnings("unused")
class Old {}

//? diag none

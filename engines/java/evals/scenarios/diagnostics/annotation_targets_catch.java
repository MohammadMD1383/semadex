import java.lang.annotation.ElementType;
import java.lang.annotation.Target;

@Target(ElementType.LOCAL_VARIABLE)
@interface LV {}

class Main {
    void g() {
        int q = 1;
        try {
            q++;
        } catch (@/*@catch_local*/LV RuntimeException e) {
            q--;
        }
    }
}
//? diag annotation-not-applicable catch_local
//? diag only annotation-not-applicable

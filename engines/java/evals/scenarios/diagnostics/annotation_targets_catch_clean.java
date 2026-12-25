import java.lang.annotation.ElementType;
import java.lang.annotation.Target;

@Target(ElementType.LOCAL_VARIABLE)
@interface LV {}

@Target(ElementType.PARAMETER)
@interface Param {}

@Target(ElementType.TYPE_USE)
@interface TypeUse {}

class Main {
    void g() {
        @LV int q = 1;
        try {
            q++;
        } catch (@Param @TypeUse RuntimeException e) {
            e.toString();
            q--;
        }
    }
}
//? diag none

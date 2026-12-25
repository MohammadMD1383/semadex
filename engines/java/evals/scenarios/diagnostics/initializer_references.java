import java.util.HashMap;
import java.util.Map;
import java.util.function.IntSupplier;

class Main {
    int a = /*@field_init*/b;
    int b = 1;
    int c = (/*@parenthesized*/d) + 1;
    int d;
    int e = /*@increment*/f++;
    int f;
    {
        int z = /*@instance_block*/g;
        /*@compound*/g += 1;
    }
    int g;
    static int s1 = /*@static_field*/s2;
    static int s2 = 1;
    static {
        int q = /*@static_block*/s3;
    }
    static int s3;
    IntSupplier lambda = () -> /*@in_lambda*/h;
    int h;
    int self = /*@self*/self + 1;
    static int staticSelf = /*@static_self*/staticSelf;
    Runnable selfLambda = () -> /*@self_lambda*/selfLambda.run();
    int i = /*@same_declaration*/j, j = 1;

    interface Limits {
        int MIN = /*@interface_field*/MAX - 1;
        int MAX = 10;
    }

    enum Color {
        RED(/*@enum_argument*/GREEN),
        GREEN(null),
        BLUE(/*@enum_self*/BLUE),
        GRAY(null) {
            Object other = /*@constant_body_field*/RED;

            {
                Object more = /*@constant_body_block*/BY_NAME;
            }
        };

        private static final Map<String, Color> BY_NAME = new HashMap<>();
        static int created;
        static final Integer BOXED = 1;
        Object boxed = /*@boxed_constant*/BOXED;
        Object qualified = Color./*@qualified*/created;

        Color(Color next) {
            /*@constructor*/created++;
            /*@constructor_map*/BY_NAME.put(name(), this);
            Runnable r = () -> System.out.println(/*@constructor_lambda*/created);
        }

        {
            /*@instance_block_assign*/created = 0;
        }
    }
}
//? diag illegal-forward-reference field_init
//? diag illegal-forward-reference parenthesized
//? diag illegal-forward-reference increment
//? diag illegal-forward-reference instance_block
//? diag illegal-forward-reference compound
//? diag illegal-forward-reference static_field
//? diag illegal-forward-reference static_block
//? diag illegal-forward-reference in_lambda
//? diag illegal-forward-reference self
//? diag illegal-forward-reference static_self
//? diag illegal-forward-reference self_lambda
//? diag illegal-forward-reference same_declaration
//? diag illegal-forward-reference interface_field
//? diag illegal-forward-reference enum_argument
//? diag illegal-forward-reference enum_self
//? diag illegal-enum-static-reference constant_body_field
//? diag illegal-enum-static-reference constant_body_block
//? diag illegal-enum-static-reference boxed_constant
//? diag illegal-enum-static-reference qualified
//? diag illegal-enum-static-reference constructor
//? diag illegal-enum-static-reference constructor_map
//? diag illegal-enum-static-reference constructor_lambda
//? diag illegal-enum-static-reference instance_block_assign
//? diag exact

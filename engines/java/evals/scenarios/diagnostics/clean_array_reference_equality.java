import java.io.Serializable;
class Main {
    boolean clean(Object o, int[] a, int[] b, Object[] oa, String[] sa,
                  Cloneable c, Serializable ser) {
        boolean t1 = o == a;
        boolean t2 = a == o;
        boolean t3 = a == b;
        boolean t4 = oa == sa;
        boolean t5 = sa == o;
        boolean t6 = c == a;
        boolean t7 = ser == a;
        boolean t8 = null == a;
        boolean t9 = a == null;
        boolean t10 = null != a;
        return t1 | t2 | t3 | t4 | t5 | t6 | t7 | t8 | t9 | t10;
    }
}
//? diag none

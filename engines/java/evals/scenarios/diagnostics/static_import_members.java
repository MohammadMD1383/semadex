import static java.lang.String./*@missing*/missing;
import static java.lang.String./*@length*/length;
import static java.lang.String.CASE_INSENSITIVE_ORDER;
import static java.lang.Integer.MAX_VALUE;
import static java.lang.Math.*;
import static java.util.Map.Entry;

// 静态导入的成员必须存在并且是静态的：不存在的成员和实例方法都报错
class StaticImportMembers {
    int max = MAX_VALUE;
    String empty = CASE_INSENSITIVE_ORDER == null ? "" : "";
    double root = sqrt(4);
    Entry<String, String> entry;
}

//? diag unresolved-import missing
//? diag unresolved-import length
//? diag exact

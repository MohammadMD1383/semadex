import java.util.Arrays;
import java.util.List;

// 实参类型解析不出来时，重载决议可能退到变参构造器上：这样得到的 this(...) 环不可信，不报
class Chain {
    Chain(String... names) {
        this(Arrays.asList(names), 0);
    }

    Chain(List<String> names, int depth) {
        this(names, Missing.VALUE, depth);
    }

    Chain(List<String> names, Object extra, int depth) {
    }
}
//? diag only infinite-recursion

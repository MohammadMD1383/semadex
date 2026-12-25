import java.util.*;
import java.util.concurrent.*;
import java.util.function.*;
import java.util.stream.*;

class T {
    void m(List<String> ls, List<String> list, Map<String, Integer> map,
            Function<String, Integer> f, Function<Integer, String> g) {
        // #464：调用链的结果类型是对的，但没和赋值目标比较
        List<Integer> a = /*@collectToList*/ls.stream().collect(Collectors.toList());
        CompletableFuture<String> b = /*@thenApply*/CompletableFuture.supplyAsync(() -> "a").thenApply(x -> x.length() + 1);
        Function<Integer, Integer> c = /*@andThen*/f.andThen(g).andThen(f);
        Function<Integer, String> d = /*@compose*/f.andThen(g).compose(f);
        List<Integer> e = /*@mapToList*/ls.stream().map(x -> List.of(x)).toList();
        // #467：实参本身是调用时，通配符界也要检查
        list./*@addAll*/addAll(List.of(1));
        map./*@putAll*/putAll(Map.of(1, 2));
        String sa = String./*@joinIterable*/join(",", List.of(1, 2));
        String sb = String./*@joinVarargs*/join(",", new ArrayList<Object>());

        // 合法的对应写法：不能被上面的检查波及
        List<String> ok1 = /*@okCollect*/ls.stream().collect(Collectors.toList());
        List<Object> ok2 = /*@okCollectObject*/ls.stream().collect(Collectors.toList());
        CompletableFuture<Integer> ok3 = /*@okThen*/CompletableFuture.supplyAsync(() -> "a").thenApply(x -> x.length() + 1);
        Function<String, Integer> ok4 = /*@okAndThen*/f.andThen(g).andThen(f);
        list./*@okAddAll*/addAll(List.of("a"));
        list./*@okAddAllEmpty*/addAll(List.of());
        map./*@okPutAll*/putAll(Map.of("a", 1));
        map./*@okPutAllEmpty*/putAll(Map.of());
        String ok5 = String./*@okJoin*/join(",", List.of("a", "b"));
        String ok6 = String./*@okJoinEmpty*/join(",", List.of());
        String ok7 = String./*@okJoinStrings*/join(",", new ArrayList<String>());
        System.out.println("" + a + b + c + d + e + sa + sb + ok1 + ok2 + ok3 + ok4 + ok5 + ok6 + ok7);
    }

    // #465：分类器 lambda 的形参来自流的元素类型，不是下游收集器的输入类型
    void grouping(List<String> list) {
        Map<String, String> /*@groupByJoin*/ga = list.stream()
                .collect(Collectors.groupingBy(s -> s.substring(0, 1), Collectors.joining(",")));
        Map<String, String> /*@groupByJoin3*/gb = list.stream()
                .collect(Collectors.groupingBy(s -> s.substring(0, 1), Collectors.joining("", "[", "]")));
        var /*@groupByJoinVar*/v = list.stream()
                .collect(Collectors.groupingBy(s -> s.substring(0, 1), Collectors.joining(",")));
        System.out.println("" + ga + gb + v);
    }

    // #466：泛型方法引用的元素类型要由流的元素类型推断
    void mapping(List<String> list) {
        List<List<String>> /*@mapToListOk*/ma = list.stream().map(List::of).toList();
        List<Set<String>> /*@mapSetToList*/mb = list.stream().map(Set::of).toList();
        var /*@mapToListVar*/v1 = list.stream().map(List::of).toList();
        var /*@mapVar*/v2 = list.stream().map(List::of);
        System.out.println("" + ma + mb + v1 + v2);
    }
}
//? diag type-mismatch collectToList
//? diag type-mismatch thenApply
//? diag type-mismatch andThen
//? diag type-mismatch compose
//? diag type-mismatch mapToList
//? diag argument-mismatch addAll
//? diag argument-mismatch putAll
//? diag argument-mismatch joinIterable
//? diag argument-mismatch joinVarargs
//? diag exact
//? hover groupByJoinVar ~ "Map<String, String> v"
//? hover mapToListVar ~ "List<List<String>> v1"
//? hover mapVar ~ "Stream<List<String>> v2"

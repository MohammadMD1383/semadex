class Box<T> {
    Box(T t) {}
}

class Main {
    void f() {
        Box<String> b = new /*@dia*/Box<>("d");
        Box<String> c = new /*@explicit*/Box<String>("d");
    }
}
//? hover dia ~ "Box(String t)"
//? hover dia !~ "Box(T t)"
//? hover explicit ~ "Box(String t)"
//? diag none

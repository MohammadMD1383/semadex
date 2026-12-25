// 紧凑规范构造器沿用最后一个记录组件的可变参数（JLS 8.10.4.2）
record Names(String... values) {
    Names {
        values = values.clone();
    }
}

record Tagged(int id, String... tags) {
    public Tagged {
        if (id < 0) throw new IllegalArgumentException();
    }
}

class UseRecords {
    Object none = new Names();
    Object one = new Names("a");
    Object two = new Names("a", "b");
    Object array = new Names(new String[] {"a"});
    Object idOnly = new Tagged(1);
    Object withTags = new Tagged(1, "x", "y");
    Object wrong = new /*@bad*/Tagged("x");
}

//? diag argument-mismatch bad
//? diag exact

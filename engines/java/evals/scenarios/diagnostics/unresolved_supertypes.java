interface Known<T> {}

class Meta {}

class Impl implements /*@iface*/ServerListener <Meta> {}

class Sub extends /*@sup*/BaseThing {}

class Arg implements Known</*@arg*/Nope> {}

class Outer {
    static class Member {}

    class Inner extends /*@inner_sup*/Absent {}

    class UsesOuterMember implements Known<Member> {}
}

class OuterOfUnknown extends /*@outer_sup*/Unknown {
    // `FromUnknown` may be a member type `Unknown` declares: not reported.
    class Inner implements Known<FromUnknown> {}
}
//? diag unresolved-type iface
//? diag unresolved-type sup
//? diag unresolved-type arg
//? diag unresolved-type inner_sup
//? diag unresolved-type outer_sup
//? diag exact

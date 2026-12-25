# Runs inside GDB. It collects all entries of a list as soon as something holding it is shown, which takes minutes
# and gigabytes for a long one, or for a variable that has no value yet. So Rust's own printers stop earlier here.
semadex_limit = [200]


def semadex_cap(c):
    import itertools

    if "children" in vars(c):
        children, count = c.children, getattr(c, "num_children", None)
        c.children = lambda s: itertools.islice(children(s), semadex_limit[0])
        if count:
            c.num_children = lambda s: min(int(count(s)), semadex_limit[0])
        return
    init = c.__init__

    def capped(s, value):
        init(s, value)
        if hasattr(s, "_length"):
            s._length = min(s._length, 10000)

    c.__init__ = capped


try:
    import gdb_providers

    for c in list(vars(gdb_providers).values()):
        if isinstance(c, type) and c.__module__ == "gdb_providers":
            semadex_cap(c)
except ImportError:
    pass

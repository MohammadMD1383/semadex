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


# Steps go around the standard library, which is told by `skip`. A closure that the library calls would be missed with
# it, so all closures of the files at hand stop the step.
semadex_closures = {}
semadex_armed = []


def semadex_library(path):
    return not path or "/library/" in path or path.startswith("/rustc/") or "cargo/registry/" in path


def semadex_disarm():
    for b in semadex_armed:
        if b.is_valid():
            b.delete()
    semadex_armed.clear()


def semadex_find():
    import re

    path = None
    for l in gdb.execute("info functions -q -n {closure", to_string=True).splitlines():
        m = re.match(r"(\d+):\s", l)
        if l.startswith("File "):
            path = l[5:].rstrip(":")
        elif m and not semadex_library(path):
            semadex_closures.setdefault(path, {}).setdefault(int(m.group(1)), None)


def semadex_starts(path, line):
    found = []
    try:
        for s in gdb.decode_line("%s:%d" % (path, line))[1] or ():
            b = gdb.block_for_pc(s.pc) if s.pc else None
            while b is not None and b.function is None:
                b = b.superblock
            if b is not None and "{closure" in b.function.name:
                found.append(s.pc)
    except (gdb.error, RuntimeError):
        pass
    return found


def semadex_arm(thread):
    semadex_disarm()
    if not semadex_closures:
        semadex_closures[""] = {}
        semadex_find()
    f, files = gdb.newest_frame(), set()
    while f is not None and len(files) < 10:
        t = f.find_sal().symtab
        if t is not None and not semadex_library(t.fullname()):
            files.update((t.filename, t.fullname()))
        f = f.older()
    for path in files:
        for line, starts in semadex_closures.get(path, {}).items():
            if starts is None:
                starts = semadex_closures[path][line] = semadex_starts(path, line)
            for pc in starts:
                b = gdb.Breakpoint("*0x%x" % pc, internal=True)
                b.thread = thread
                semadex_armed.append(b)


def semadex_out(thread):
    """A stop at the next place outside of the library."""
    semadex_arm(thread)
    f = gdb.newest_frame()
    while f.older() is not None:
        t = f.older().find_sal().symtab
        if t is not None and not semadex_library(t.fullname()):
            b = gdb.Breakpoint("*0x%x" % f.older().pc(), internal=True)
            b.thread = thread
            semadex_armed.append(b)
            print("armed")
            break
        f = f.older()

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


def semadex_concrete(value, counted=False):
    """What is behind a `dyn Trait`, by the debug information of its table of functions."""
    try:
        gdb.set_convenience_variable("semadex_dyn", value)
        kind = gdb.parse_and_eval("*$semadex_dyn").type
    except gdb.error:
        return None
    start = int(value["pointer"])
    if counted:
        # The two counts of an `Rc` or `Arc` stand before it.
        start += max(16, int(value["vtable"].dereference()[2]))
    return gdb.Value(start).cast(kind.pointer()).dereference()


class SemadexDyn:
    def __init__(self, value):
        self.value = value

    def to_string(self):
        return None

    def children(self):
        inner = semadex_concrete(self.value)
        # Tables of the standard library have no such information.
        yield "value", inner if inner is not None else self.value["pointer"].dereference()


def semadex_dyn(value):
    t = value.type.strip_typedefs()
    if t.code == gdb.TYPE_CODE_STRUCT and "dyn " in (t.name or "") and [f.name for f in t.fields()] == ["pointer", "vtable"]:
        return SemadexDyn(value)


gdb.pretty_printers.append(semadex_dyn)


class SemadexPath:
    """`&Path` and `&OsStr`, which are bytes with a length as `&str` is."""

    def __init__(self, value):
        self.value = value

    def to_string(self):
        start = self.value["data_ptr"].cast(gdb.lookup_type("u8").pointer())
        return start.lazy_string(encoding="utf-8", length=int(self.value["length"]))

    def display_hint(self):
        return "string"


def semadex_path(value):
    import re

    t = value.type.strip_typedefs()
    if t.code == gdb.TYPE_CODE_STRUCT and re.match(r"&(mut )?(std::path::Path|std::ffi::os_str::OsStr|camino::Utf8Path)$", t.name or ""):
        return SemadexPath(value)


gdb.pretty_printers.append(semadex_path)


def semadex_counted(c):
    init = c.__init__

    def wrapped(s, value, *more, **named):
        init(s, value, *more, **named)
        pointer = value["ptr"]["pointer"]
        name = pointer.type.name or ""
        if name.endswith("Inner<str>") or "Inner<[" in name:
            data = s._ptr["data" if s._is_atomic else "value"]
            of = data.type.target() if data.type.code == gdb.TYPE_CODE_ARRAY else data.type
            count = int(pointer["length"])
            s._value = data.address.cast(of.array(count - 1).pointer()).dereference() if count else data
        if "Inner<dyn " in name:
            inner = semadex_concrete(pointer, True)
            if inner is not None:
                s._value = inner

    c.__init__ = wrapped


try:
    import gdb_providers

    for c in list(vars(gdb_providers).values()):
        if isinstance(c, type) and c.__module__ == "gdb_providers":
            semadex_cap(c)
    semadex_counted(gdb_providers.StdRcProvider)
except (ImportError, AttributeError):
    pass


# Steps go around the standard library, which is told by `skip`. A closure that the library calls would be missed with
# it, so all closures of the files at hand stop the step.
semadex_closures = {}
semadex_armed = []


def semadex_library(path):
    norm = (path or "").replace("\\", "/")
    return not norm or "/library/" in norm or norm.startswith("/rustc/") or "cargo/registry/" in norm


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


# Programs that the debugged one starts, such as the program that a test of it runs. They are held only when a breakpoint
# is in no file of the program itself, since that takes time. GDB then stops everything whenever one of them starts or
# ends; that is hidden here, and what was under way goes on.
semadex_kids = {"on": False, "step": None, "back": None, "cut": False}
SEMADEX_SHELLS = ("sh", "bash", "dash", "zsh", "env", "cargo", "timeout", "nice", "sudo", "xvfb-run")


def semadex_in_files():
    return [b for b in gdb.breakpoints() or () if b.is_valid() and "-source" in (b.location or "")]


def semadex_follow():
    if semadex_kids["on"] or not any(b.pending for b in semadex_in_files()):
        return
    from gdb.dap import bt, events, next

    def stopped(event):
        if semadex_side.busy:
            return
        reason = event.details.get("reason") if hasattr(event, "details") else None
        back = semadex_kids["back"]
        if reason == "exec":
            gdb.post_event(lambda: semadex_quietly(semadex_started))
        elif back is not None and isinstance(event, gdb.BreakpointEvent) and list(event.breakpoints) == [back]:
            gdb.post_event(lambda: semadex_quietly(semadex_step_on))
        elif semadex_kids["cut"] and reason == "end-stepping-range" and semadex_place() == semadex_kids["step"][2:]:
            # It was cut in the middle of the line where it began.
            gdb.post_event(lambda: semadex_quietly(semadex_step_on))
        else:
            semadex_forget()
            events._on_stop(event)

    def ended(event):
        if event.inferior.num == 1:
            events._on_exit(event)
        else:
            gdb.post_event(lambda: semadex_quietly(semadex_go_on))

    # GDB's own takes the number for one of the current program.
    def set_thread(number):
        for i in gdb.inferiors():
            for t in i.threads():
                if t.global_num == number:
                    return t.switch()

    bt.set_thread = next.set_thread = set_thread
    gdb.events.stop.disconnect(events._on_stop)
    gdb.events.exited.disconnect(events._on_exit)
    gdb.events.stop.connect(stopped)
    gdb.events.exited.connect(ended)
    for c in ("set detach-on-fork off", "set schedule-multiple on", "set follow-fork-mode parent", "catch exec"):
        gdb.execute(c, to_string=True)
    semadex_kids["on"] = True


def semadex_quietly(what):
    from gdb.dap import startup

    try:
        what()
    except Exception as e:
        startup.log("semadex: %r" % e)


def semadex_forget():
    back = semadex_kids["back"]
    if back is not None and back.is_valid():
        back.delete()
    semadex_kids.update(back=None, step=None, cut=False)


def semadex_depth():
    f, n = gdb.newest_frame(), 0
    while f is not None and n < 2000:
        f, n = f.older(), n + 1
    return n


def semadex_place():
    return semadex_depth(), gdb.newest_frame().find_sal().line


def semadex_stepping(command):
    """Remembers the step that begins."""
    semadex_forget()
    if semadex_kids["on"] and gdb.selected_thread() is not None:
        semadex_kids["step"] = (command, gdb.selected_thread()) + semadex_place()


def semadex_started():
    child = gdb.selected_inferior()
    name = (child.progspace.filename or "").rsplit("/", 1)[-1]
    here = lambda b: any(child.num in (l.thread_groups or ()) for l in b.locations)
    if child.num != 1 and name not in SEMADEX_SHELLS and not any(here(b) for b in semadex_in_files()):
        gdb.execute("detach inferiors %d" % child.num, to_string=True)
    semadex_go_on()


def semadex_resume(command):
    from gdb.dap import events

    events._suppress_cont = True
    try:
        gdb.execute(command, to_string=True)
    except gdb.error:
        main = gdb.inferiors()[0]
        state = open("/proc/%d/stat" % main.pid).read().rsplit(")", 1)[-1].split()[0] if main.pid else "Z"
        if state != "Z":
            raise
        gdb.execute("continue -a", to_string=True)


def semadex_go_on():
    step = semadex_kids["step"]
    if step is not None and step[1].is_valid():
        _, thread, depth, _ = step
        semadex_kids["cut"] = True
        thread.switch()
        deeper = semadex_depth() - depth
        if deeper <= 0:
            return semadex_step_on()
        if semadex_kids["back"] is None:
            f = gdb.newest_frame()
            for _ in range(deeper):
                f = f.older()
            semadex_kids["back"] = gdb.Breakpoint("*0x%x" % f.pc(), internal=True)
            semadex_kids["back"].thread = thread.global_num
    else:
        semadex_forget()
        try:
            gdb.execute("inferior 1", to_string=True)
        except gdb.error:
            pass  # It ended in the meantime, which GDB tells when all go on.
    for i in gdb.inferiors():
        if i.num != 1 and i.pid == 0 and i != gdb.selected_inferior():
            gdb.execute("remove-inferiors %d" % i.num, to_string=True)
    semadex_resume("continue")


def semadex_step_on():
    from gdb.dap import events

    command, thread = semadex_kids["step"][:2]
    back, semadex_kids["back"] = semadex_kids["back"], None
    if back is not None and back.is_valid():
        back.delete()
    thread.switch()
    events.expect_stop("step")
    semadex_resume({"next": "next", "stepIn": "step", "stepOut": "finish"}[command])

# Runs inside GDB: what `calls.py` needs from it.
import struct as semadex_struct
import sys as semadex_sys
from itertools import islice as semadex_first


class SemadexGdb:
    def __init__(self):
        self.results = 0
        self.known = {}
        self.busy = False
        # Memory of the program that is ours: where it starts, and how much is left.
        self.room = (0, 0)
        gdb.events.new_objfile.connect(lambda _: self.forget())

    def forget(self):
        self.known.clear()
        self.room = (0, 0)

    def name(self, t):
        # To GDB `usize` is another word for `u64`.
        own = t if t.name in ("usize", "isize") else t.strip_typedefs()
        return str(own).replace("*const ", "*mut ")

    def size(self, t):
        return 0 if t.code == gdb.TYPE_CODE_VOID else t.sizeof

    def pointee(self, t):
        t = t.strip_typedefs()
        return t.target() if t.code == gdb.TYPE_CODE_PTR else None

    def shape(self, t):
        t = t.strip_typedefs()
        if t.code == gdb.TYPE_CODE_INT:
            return "scalar", "s" if (t.name or "").startswith("i") else "i"
        if t.code in (gdb.TYPE_CODE_BOOL, gdb.TYPE_CODE_CHAR, gdb.TYPE_CODE_RANGE, gdb.TYPE_CODE_ENUM):
            return "scalar", "i"
        if t.code in (gdb.TYPE_CODE_PTR, gdb.TYPE_CODE_FUNC):
            return "scalar", "p"
        if t.code == gdb.TYPE_CODE_FLT:
            return "scalar", "f"
        if t.code not in (gdb.TYPE_CODE_STRUCT, gdb.TYPE_CODE_UNION):
            return None
        fields = [f for f in t.fields() if hasattr(f, "bitpos")]
        name = self.name(t) + "::"
        variants = [f for f in fields if f.type.code == gdb.TYPE_CODE_STRUCT and self.name(f.type).startswith(name)]
        placed = lambda all_, start=0: [(start + f.bitpos // 8, f.type) for f in all_ if hasattr(f, "bitpos")]
        if variants:
            tag = [(f.bitpos // 8, f.type.sizeof) for f in fields if f.name is None]
            return "enum", tag[0] if tag else None, [placed(f.type.fields(), f.bitpos // 8) for f in variants]
        return "union" if t.code == gdb.TYPE_CODE_UNION else "struct", placed(fields)

    def type(self, v):
        return v.type

    def data(self, v):
        t = v.type.strip_typedefs()
        if hasattr(v, "bytes"):
            return bytes(v.bytes)
        # An array that is not in memory would be put there to have an address.
        if t.code != gdb.TYPE_CODE_ARRAY and v.address is not None:
            return bytes(gdb.selected_inferior().read_memory(int(v.address), t.sizeof))
        if t.code == gdb.TYPE_CODE_FLT:
            return semadex_struct.pack("<f" if t.sizeof == 4 else "<d", float(v))
        if t.code == gdb.TYPE_CODE_ARRAY:
            low, high = t.range()
            return b"".join(self.data(v[i]) for i in range(low, high + 1))
        if t.code in (gdb.TYPE_CODE_STRUCT, gdb.TYPE_CODE_UNION):
            out = bytearray(t.sizeof)
            for f in t.fields():
                if hasattr(f, "bitpos") and f.type.sizeof:
                    out[f.bitpos // 8 : f.bitpos // 8 + f.type.sizeof] = self.data(v[f])
            return bytes(out)
        if t.sizeof > 8 and hasattr(v, "bytes"):
            return bytes(v.bytes)
        return (int(v) % (1 << 8 * t.sizeof)).to_bytes(t.sizeof, "little")

    def number(self, v):
        t = v.type.strip_typedefs()
        if t.code == gdb.TYPE_CODE_FLT:
            return float(v)
        if t.sizeof > 8:
            return int.from_bytes(self.data(v), "little", signed=(t.name or "").startswith("i"))
        return int(v)

    def is_x86(self):
        return "x86-64" in gdb.selected_frame().architecture().name()

    def address(self, v):
        """Where a value is. One that a function returned gets a place that is never freed."""
        at = self.alone(lambda: v.address) if v.type.strip_typedefs().code == gdb.TYPE_CODE_ARRAY else v.address
        return int(at) if at is not None else self.place(self.data(v))

    def place(self, data):
        size = max(len(data), 1) + 15 & ~15
        at, left = self.room
        if size > left:
            left = max(size, 1 << 16)
            try:
                malloc = int(semadex_re.search(r"0x[0-9a-f]+", gdb.execute("info address malloc", to_string=True)).group(), 16)
            except (gdb.error, AttributeError):
                raise SemadexRefused("the result of a call has no address here; keep it in a variable") from None
            at = int.from_bytes(self.call(malloc, [("i", 8, left)], [(0, 8, "i")], None)[0], "little")
        self.room = (at + size, left - size)
        if data:
            gdb.selected_inferior().write_memory(at, data)
        return at

    def pointer(self, address, t, v=None):
        return gdb.Value(address).cast(t if t is not None else v.type.pointer())

    def value(self, data, t):
        if self.has_variants(t):
            # Only in memory GDB looks which variant it is.
            return gdb.Value(self.place(data)).cast(t.pointer()).dereference()
        return gdb.Value(data, t)

    def has_variants(self, t):
        t = t.strip_typedefs()
        if t.code == gdb.TYPE_CODE_ARRAY:
            return self.has_variants(t.target())
        shape = self.shape(t)
        return shape is not None and (shape[0] == "enum" or shape[0] != "scalar" and any(self.has_variants(of) for _, of in shape[1]))

    def call(self, address, scalars, returned, t):
        kinds = [k if k in "fm" else "i" for _, _, k in returned]
        if not returned:
            gives = "()"
        elif kinds == ["m"]:
            gives = "[u64; %d]" % max(3, (returned[0][1] + 7) // 8)
        elif len(returned) == 1:
            gives = "f%d" % (8 * returned[0][1]) if kinds == ["f"] else "u64"
        elif "f" not in kinds or set(kinds) == {"f"}:
            gives = "[f64; 2]" if "f" in kinds else "[u64; 2]"
        elif returned[0][:2] == (0, 8) and returned[1][0] == 8:
            # C does the same with these.
            gives = self.name(t)
        else:
            raise SemadexRefused("a `%s` that it returns can't be read" % self.name(t))
        takes, given = [], []
        for kind, size, number in scalars:
            takes.append("f%d" % (8 * size) if kind == "f" else "u64")
            text = format(number, ".17g") if kind == "f" else str(number % (1 << 64))
            given.append(text if kind != "f" or semadex_re.search(r"[.e]", text) else text + ".0")
        code = "(%d as fn(%s) -> %s)(%s)" % (address, ", ".join(takes), gives, ", ".join(given))
        got = self.alone(lambda: gdb.parse_and_eval(code))
        if not returned:
            return []
        data = self.data(got)
        return [data] if len(returned) == 1 else [data[:8], data[8:]]

    def alone(self, run):
        """Runs a function of the program while nothing else happens in it."""
        # A stop inside of it would leave the program there.
        on = [b for b in gdb.breakpoints() if b.enabled]
        heard = self.listeners()
        wanted = {"unwind-on-signal": "on", "schedule-multiple": "off"}
        if self.has("direct-call-timeout") and self.has("unwind-on-timeout"):
            # The others stand still. What waits for one of them is given up.
            wanted.update({"direct-call-timeout": "10", "unwind-on-timeout": "on", "scheduler-locking": "on"})
        shown = lambda v: {True: "on", False: "off", None: "unlimited"}.get(v, v)
        before = {k: shown(gdb.parameter(k)) for k in wanted}
        gone = []
        self.busy = True
        try:
            for registry, f in heard:
                registry.disconnect(f)
                gone.append((registry, f))
            for b in on:
                b.enabled = False
            for k, v in wanted.items():
                gdb.execute("set %s %s" % (k, v), to_string=True)
            return run()
        except gdb.error as e:
            said = str(e)
            if "imeout" in said or "timed out" in said:
                said = "the function took longer than 10 seconds and was given up; perhaps it waits for another thread, and all others stand still"
            elif "signal" in said or "exited" in said:
                said = "the function panicked or crashed; the program is back where it stopped"
            raise SemadexRefused(said) from None
        finally:
            for k, v in before.items():
                gdb.execute("set %s %s" % (k, v), to_string=True)
            for b in on:
                b.enabled = True
            for registry, f in gone:
                registry.connect(f)
            self.busy = False

    def has(self, parameter):
        try:
            gdb.parameter(parameter)
            return True
        except RuntimeError:
            return False

    def listeners(self):
        """What GDB's side of the protocol does when a program runs on: it forgets all frames and values, and tells the
        client. With several threads it does so for a call too."""
        out = []
        e = gdb.events
        for module, registry, name in (
            ("frames", e.cont, "_clear_frame_ids"),
            ("scopes", e.cont, "clear_scopes"),
            ("varref", e.cont, "clear_vars"),
            ("events", e.cont, "_cont"),
            ("events", e.stop, "_on_stop"),
            ("events", e.inferior_call, "_on_inferior_call"),
        ):
            f = getattr(semadex_sys.modules.get("gdb.dap." + module), name, None)
            # That one has another in its place while programs that this one starts are followed.
            if f is not None and not (name == "_on_stop" and semadex_kids["on"]):
                out.append((registry, f))
        return out

    def functions(self, name):
        """The functions of the program that end so."""
        if name in self.known:
            return self.known[name]
        out, seen = [], set()
        for l in gdb.execute("info functions -q -n ::%s\\($\\|<\\)" % name, to_string=True).splitlines():
            m = semadex_re.match(r"\d+:\s+(?:static )?fn (.*);$", l)
            text = m.group(1) if m else ""
            for end in (i for i, c in enumerate(text) if c == "("):
                full = text[:end]
                if full in seen or not semadex_re.search(r"(^|::)%s(<|$)" % semadex_re.escape(name), full):
                    continue
                found = gdb.lookup_static_symbol(full) or gdb.lookup_global_symbol(full)
                if found is not None and found.type.code == gdb.TYPE_CODE_FUNC:
                    seen.add(full)
                    out.append(self.function(full, found.value()))
                    break
        self.known[name] = out
        return out

    def function(self, name, v):
        t = v.type.target() if v.type.code == gdb.TYPE_CODE_PTR else v.type
        address = int(v if v.type.code == gdb.TYPE_CODE_PTR else v.address)
        return SemadexFunction(name, address, [f.type for f in t.fields()], t.target())

    def named(self, path):
        try:
            v = gdb.parse_and_eval(path)
        except gdb.error:
            return None
        t = v.type.target() if v.type.code == gdb.TYPE_CODE_PTR else v.type
        return self.function(path, v) if t.code == gdb.TYPE_CODE_FUNC else None

    def keep(self, v):
        self.results += 1
        gdb.set_convenience_variable("semadex%d" % self.results, v)
        return "$semadex%d" % self.results

    def inner(self, v):
        """One step into a pointer, box, lock or the only variant with data."""
        t = v.type.strip_typedefs()
        if t.code == gdb.TYPE_CODE_PTR:
            return v.dereference() if int(v) and t.target().sizeof else None
        if t.code == gdb.TYPE_CODE_STRUCT:
            # Of an enum GDB shows only the variant that it is.
            name = self.name(t) + "::"
            chosen = [f for f in t.fields() if f.name and self.name(f.type).startswith(name)]
            if len(chosen) == 1:
                return v[chosen[0].name]
        p = gdb.default_visualizer(v)
        if p is None or not hasattr(p, "children") or getattr(p, "display_hint", lambda: None)() in ("array", "map", "string"):
            return None
        all_ = list(semadex_first(p.children(), 3))
        for n, c in all_:
            if len(all_) == 1 or n in ("value", "data", "pointer") or n == "lock" and "Guard<" in self.name(t):
                return c if isinstance(c, gdb.Value) else None
        return None

    def word(self, address):
        return int.from_bytes(bytes(gdb.selected_inferior().read_memory(address, 8)), "little")

    def captured(self, v):
        return [(f.name or "", f.type) for f in v.type.strip_typedefs().fields()]

    def field(self, v, name):
        # An entry of a map or set.
        way = semadex_re.match(r"semadex_(key|value)(\d+)$", name)
        for _ in range(16):
            if v is None:
                return None
            p = gdb.default_visualizer(v) if way else None
            if p is not None and hasattr(p, "children") and semadex_re.search(r"(Map|Set)(<|$)", self.name(v.type)):
                i = int(way.group(2))
                if getattr(p, "display_hint", lambda: None)() == "map":
                    i = 2 * i + (way.group(1) == "value")
                return next((c for _, c in semadex_first(p.children(), i, i + 1)), None)
            t = v.type.strip_typedefs()
            if t.code in (gdb.TYPE_CODE_STRUCT, gdb.TYPE_CODE_UNION):
                names = [f.name for f in t.fields()]
                for n in (name, "__" + name):
                    if n in names:
                        return v[n]
            v = self.inner(v)
        return None

    def entry(self, v, index):
        for _ in range(16):
            if v is None:
                return None
            t = v.type.strip_typedefs()
            if t.code == gdb.TYPE_CODE_ARRAY:
                low, high = t.range()
                return v[index] if low <= index <= high else None
            p = gdb.default_visualizer(v)
            if p is not None and hasattr(p, "children") and getattr(p, "display_hint", lambda: None)() == "array":
                return next((c for _, c in semadex_first(p.children(), index, index + 1)), None)
            v = self.inner(v)
        return None

    def read(self, way):
        """The value that a way into a variable leads to."""
        if way.startswith('"') and SEMADEX_QUOTED.fullmatch(way):
            # GDB would have the program make room for it while other threads run on.
            data = semadex_json.loads(way).encode()
            words = self.place(data).to_bytes(8, "little") + len(data).to_bytes(8, "little")
            try:
                return gdb.Value(words, gdb.lookup_type("&str"))
            except gdb.error:
                raise SemadexRefused("this program has no strings") from None
        try:
            return gdb.parse_and_eval(way)
        except gdb.error as e:
            why = str(e)
        m = SEMADEX_WORD.match(way)
        try:
            v = gdb.parse_and_eval(m.group()) if m else None
        except gdb.error as e:
            raise SemadexRefused(str(e)) from None
        i = m.end() if m else 0
        while v is not None and i < len(way):
            m = semadex_re.compile(r"\.(\w+)(\(\))?|\[\s*(\d+)\s*\]").match(way, i)
            if not m:
                v = None
            elif m.group(3):
                v = self.entry(v, int(m.group(3)))
            elif m.group(2) and m.group(1) == "unwrap":
                v = v if way[:i].endswith(("lock()", "read()", "write()")) else self.field(v, "0")
            elif m.group(2):
                v = v if m.group(1) in SEMADEX_PASSED else None
            else:
                v = self.field(v, m.group(1))
            i = m.end() if m else i
        if v is None:
            raise SemadexRefused(why)
        return v

    def slice(self, v):
        """Start, length and type of the entries of a `Vec` or `String`, whose methods are mostly those of slices."""
        name = self.name(v.type)
        if name == "alloc::string::String":
            return self.slice(v["vec"])[:2] + ("str",)
        if name in ("std::path::PathBuf", "std::ffi::os_str::OsString"):
            while self.name(v.type) != "alloc::vec::Vec<u8, alloc::alloc::Global>":
                v = v[v.type.fields()[0]]
            return self.slice(v)[:2] + (name.replace("Buf", "").replace("OsString", "OsStr"),)
        m = semadex_re.match(r"alloc::vec::Vec<(.*), alloc::alloc::Global>$", name)
        if not m:
            return None
        pointer = v["buf"]["inner"]["ptr"]["pointer"]
        while pointer.type.strip_typedefs().code == gdb.TYPE_CODE_STRUCT:
            pointer = pointer["pointer"]
        return int(pointer), int(v["len"]), "[%s]" % m.group(1)


semadex_side = SemadexGdb()


def semadex_say(code):
    try:
        said = semadex_made(code)
    except gdb.error as e:
        said = {"error": str(e)}
    print("semadex:" + semadex_json.dumps(said))

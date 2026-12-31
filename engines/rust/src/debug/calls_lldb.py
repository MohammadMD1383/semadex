# Runs inside LLDB, behind `lldb_rust.py` and `calls.py`: what the latter needs of it.


class SemadexLldb:
    def __init__(self):
        self.frame = None
        self.kept = {}
        self.known = (None, {})
        # Memory of the program that is ours: where it starts, and how much is left.
        self.room = (0, 0, 0)

    def target(self):
        return self.frame.GetThread().GetProcess().GetTarget()

    def name(self, t):
        t = t.GetUnqualifiedType()
        if t.IsPointerType():
            return "*mut " + self.name(t.GetPointeeType())
        if t.GetBasicType() in (lldb.eBasicTypeChar, lldb.eBasicTypeSignedChar):
            return "i8"
        return rust_name(t.GetName())

    def size(self, t):
        return 0 if t.GetBasicType() == lldb.eBasicTypeVoid else t.GetByteSize()

    def pointee(self, t):
        return t.GetPointeeType() if t.IsPointerType() else None

    def shape(self, t):
        t = t.GetUnqualifiedType()
        t = t.GetTypedefedType() if t.IsTypedefType() else t
        if t.IsPointerType() or t.IsFunctionType():
            return "scalar", "p"
        name = self.name(t)
        if t.GetTypeClass() == lldb.eTypeClassEnumeration or name in ("bool", "char"):
            return "scalar", "i"
        if semadex_re.match(r"[iuf]\d+$", name):
            return "scalar", {"i": "s", "u": "i", "f": "f"}[name[0]]
        if t.IsArrayType():
            return None
        fields = self.fields(t)
        if fields and fields[0][0] == "$variants$":
            tag, variants = None, []
            for _, offset, of in self.fields(fields[0][2]):
                for n, o, inner in self.fields(of):
                    if n == "$discr$":
                        tag = (fields[0][1] + offset + o, inner.GetByteSize())
                    elif n == "value":
                        # LLDB says that a variant starts behind the tag, but places in it count from the start of the whole.
                        variants.append([(fields[0][1] + p, x) for _, p, x in self.fields(inner)])
            return "enum", tag, variants
        return "union" if t.GetTypeClass() == lldb.eTypeClassUnion else "struct", [(o, of) for _, o, of in fields]

    def fields(self, t):
        all_ = [t.GetFieldAtIndex(i) for i in range(t.GetNumberOfFields())]
        return [(f.GetName(), f.GetOffsetInBytes(), f.GetType()) for f in all_]

    def field(self, v, name):
        return step(v, name, "", None)

    def is_x86(self):
        return self.target().GetTriple().startswith("x86_64")

    def is_apple_arm64(self):
        triple = self.target().GetTriple()
        return triple.startswith(("arm64-", "aarch64-")) and "-apple-" in triple

    def word(self, address):
        e = lldb.SBError()
        n = self.frame.GetThread().GetProcess().ReadUnsignedFromMemory(address, 8, e)
        if e.Fail():
            raise SemadexRefused("the memory can't be read")
        return n

    def captured(self, v):
        return [(n or "", t) for n, _, t in self.fields(v.GetType())]

    def type(self, v):
        return v.GetType()

    def data(self, v):
        size = self.size(v.GetType())
        data, e = v.GetData(), lldb.SBError()
        out = data.ReadRawData(e, 0, size) if size else b""
        if e.Fail() or out is None:
            raise SemadexRefused("`%s` can't be read" % (v.GetName() or "a value"))
        return bytes(out)

    def number(self, v):
        name = self.name(v.GetType())
        if name in ("f32", "f64"):
            return struct.unpack("<f" if name == "f32" else "<d", self.data(v))[0]
        return int.from_bytes(self.data(v), "little", signed=self.shape(v.GetType()) == ("scalar", "s"))

    def address(self, v):
        """Where a value is. One that a function returned gets a place that is never freed."""
        at = v.GetLoadAddress()
        return at if at != lldb.LLDB_INVALID_ADDRESS else self.place(self.data(v))

    def place(self, data):
        size = max(len(data), 1) + 15 & ~15
        process = self.frame.GetThread().GetProcess()
        of, at, left = self.room
        if size > left or of != process.GetProcessID():
            left = max(size, 1 << 16)
            e = lldb.SBError()
            # When another thread stopped at the same moment, LLDB may give the number of the system call for an address.
            for _ in range(6):
                at = process.AllocateMemory(left, lldb.ePermissionsReadable | lldb.ePermissionsWritable, e)
                if e.Fail() or process.WriteMemory(at, b"\0" * 16, lldb.SBError()) == 16:
                    break
                # It would give the same place again for the same size.
                left *= 2
            else:
                e.SetErrorString("no memory")
            if e.Fail():
                raise SemadexRefused("the result of a call has no address here; keep it in a variable")
        self.room = (process.GetProcessID(), at + size, left - size)
        if data:
            e = lldb.SBError()
            if process.WriteMemory(at, data, e) != len(data):
                raise SemadexRefused("the memory of the program can't be written: %s" % e)
        return at

    def value(self, data, t):
        return self.target().CreateValueFromAddress("x", lldb.SBAddress(self.place(data), self.target()), t)

    def pointer(self, address, t, v=None):
        return self.value(address.to_bytes(8, "little"), t if t is not None else v.GetType().GetPointerType())

    def run(self, code):
        options = lldb.SBExpressionOptions()
        options.SetTimeoutInMicroSeconds(10000000)
        options.SetSuppressPersistentResult(True)
        options.SetUnwindOnError(True)
        options.SetIgnoreBreakpoints(True)
        v = self.frame.EvaluateExpression(code, options)
        e = v.GetError()
        # `1` is "no result", which a function without one gives.
        if e.Fail() and e.GetError() != 0x1001:
            raise SemadexRefused(why_not(e))
        return v

    def call(self, address, scalars, returned, t):
        kinds = [k if k in "fm" else "i" for _, _, k in returned]
        of = {"i": "unsigned long long", "f": "double"}
        before, how = "", ""
        if not returned:
            gives = "void"
        elif kinds == ["m"]:
            before = "struct semadex_r { unsigned long long w[%d]; }; " % max(3, (returned[0][1] + 7) // 8)
            gives = "semadex_r"
        elif len(returned) == 1:
            gives = "float" if kinds == ["f"] and returned[0][1] == 4 else of[kinds[0]]
        else:
            before = "struct semadex_r { %s a; %s b; }; " % (of[kinds[0]], of[kinds[1]])
            gives = "semadex_r"
            if kinds[0] != kinds[1]:
                # A number and a float come back in registers of each kind, as in Swift.
                how = " __attribute__((swiftcall))"
        takes, given = [], []
        for kind, size, number_ in scalars:
            takes.append(("float" if size == 4 else "double") if kind == "f" else "unsigned long long")
            given.append("(%s)%s" % (takes[-1], repr(float(number_)) if kind == "f" else "%dULL" % (number_ % (1 << 64))))
        try:
            got = self.run("%s((%s%s (*)(%s))%dULL)(%s)" % (before, gives, how, ", ".join(takes), address, ", ".join(given)))
        except SemadexRefused as e:
            if "interrupted" in str(e) or "signal" in str(e) or "crashed" in str(e):
                raise SemadexRefused("the function panicked or crashed; the program is back where it stopped") from None
            raise
        if not returned:
            return []
        data = self.data(got)
        return [data] if len(returned) == 1 else [data[:8], data[8:]]

    def functions(self, name):
        """The functions of the program that end so."""
        target = self.target()
        count = target.GetNumModules()
        if self.known[0] != count:
            self.known = (count, {})
        if name in self.known[1]:
            return self.known[1][name]
        out, seen = [], set()
        found = list(target.FindGlobalFunctions("::%s(::<.*>)?(::h[0-9a-f]{16})?$" % semadex_re.escape(name), 1000, lldb.eMatchTypeRegex))
        found += list(target.FindFunctions(name, lldb.eFunctionNameTypeBase))
        for c in found:
            symbol = c.GetSymbol()
            f = c.GetFunction()
            if not f.IsValid():
                f = symbol.GetStartAddress().GetFunction()
            address = f.GetStartAddress().GetLoadAddress(target) if f.IsValid() else lldb.LLDB_INVALID_ADDRESS
            if address == lldb.LLDB_INVALID_ADDRESS or address in seen:
                continue
            seen.add(address)
            t = f.GetType()
            takes, gives = t.GetFunctionArgumentTypes(), t.GetFunctionReturnType()
            called = readable((symbol.GetName() if symbol.IsValid() else None) or f.GetName() or name)
            takes = [takes.GetTypeAtIndex(i) for i in range(takes.GetSize())]
            out.append(SemadexFunction(called, address, takes, gives if gives.IsValid() else None))
        self.known[1][name] = out
        return out

    def named(self, path):
        return None

    def keep(self, v):
        name = "$semadex%d" % (len(self.kept) + 1)
        self.kept[name] = v
        return name

    def read(self, way):
        way = way.strip()
        if way.startswith('"') and SEMADEX_QUOTED.fullmatch(way):
            t = self.target().FindFirstType("&str")
            data = json.loads(way).encode()
            if t.IsValid():
                return self.value(self.place(data).to_bytes(8, "little") + len(data).to_bytes(8, "little"), t)
        v = follow(self.frame, way)
        if isinstance(v, Plain):
            way, v = v.text, None
        if v is None:
            v = self.run(way)
        if not v.IsValid() or v.GetError().Fail():
            raise SemadexRefused("`%s` can't be read" % way)
        return v

    def inner(self, v):
        try:
            v = through(v)
        except (AttributeError, IndexError):
            return None
        return v if v is not None and v.IsValid() else None

    def slice(self, v):
        """Start, length and type of the entries of a `Vec` or `String`, whose methods are mostly those of slices."""
        name = self.name(v.GetType())
        if name == "alloc::string::String":
            part = self.slice(child(v, "vec"))
            return part and part[:2] + ("str",)
        if name in ("std::path::PathBuf", "std::ffi::os_str::OsString"):
            while v.GetNumChildren() and self.name(v.GetType()) != "alloc::vec::Vec<u8, alloc::alloc::Global>":
                v = v.GetNonSyntheticValue().GetChildAtIndex(0)
            part = self.slice(v)
            return part and part[:2] + (name.replace("Buf", "").replace("OsString", "OsStr"),)
        m = semadex_re.match(r"alloc::vec::Vec<(.*), alloc::alloc::Global>$", name)
        pointer = pointer_in(child(v, "buf")) if m else None
        return (number(pointer), number(child(v, "len")), "[%s]" % m.group(1)) if pointer is not None else None


semadex_side = SemadexLldb()


def semadex_say(debugger, command, context, result, _):
    """The expression comes as a JSON string."""
    semadex_side.frame, code = frame_of(debugger, command)
    result.AppendMessage(json.dumps(semadex_made(json.loads(code))))

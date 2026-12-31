# Runs inside LLDB. It writes values the way Rust does and follows paths such as `cart.items[1].price`, which
# LLDB, a debugger for C++, can't. Rust's own formatters for LLDB are not used: they read a list to its end, and
# with LLDB 18 they never come back from a Vec. The adapter asks with two commands that answer in JSON.

import json
import re
import struct

import lldb

DEEP = 4
MANY = 20
LONG = 1000
# So many nodes and buckets are gone through for one value.
FAR = 100000

NUMBERS = {
    "unsigned char": "u8",
    "signed char": "i8",
    "unsigned short": "u16",
    "short": "i16",
    "unsigned int": "u32",
    "int": "i32",
    "unsigned long": "u64",
    "unsigned long long": "u64",
    "long": "i64",
    "long long": "i64",
    "unsigned __int128": "u128",
    "__int128": "i128",
    "float": "f32",
    "double": "f64",
    "char32_t": "char",
    "char8_t": "u8",
}
CPP = re.compile(
    r"\b(unsigned char|signed char|unsigned short|unsigned int|unsigned long long|unsigned long|unsigned __int128"
    r"|long long|__int128|short|int|long|float|double|char32_t|char8_t)\b"
)
LIBRARY = re.compile(r"^(alloc|core|std|hashbrown)::")


def rust_name(name):
    """`Vec<unsigned char, Global> >` is `Vec<u8, Global>>`."""
    return CPP.sub(lambda m: NUMBERS[m.group(1)], name or "").replace("> >", ">>")


def readable(name):
    """`<shop::Cart as Sum>::sum` for the way older versions of Rust wrote names of functions."""
    name = re.sub(r"::h[0-9a-f]{16}$", "", name or "")
    if "$" not in name:
        return name
    for sign, meant in (("SP", "@"), ("BP", "*"), ("RF", "&"), ("LT", "<"), ("GT", ">"), ("LP", "("), ("RP", ")"), ("C", ",")):
        name = name.replace("$%s$" % sign, meant)
    name = re.sub(r"\$u([0-9a-f]+)\$", lambda m: chr(int(m.group(1), 16)), name)
    return re.sub(r"(^|::)_(?=[<{&*(\[])", r"\1", name.replace("..", "::"))


def bare(name):
    """`Vec` for `alloc::vec::Vec<u8>`."""
    depth, start, end = 0, 0, len(name)
    for i, c in enumerate(name):
        if c == "<":
            if depth == 0:
                end = i
            depth += 1
        elif c == ">" and not name[:i].endswith("-"):
            depth -= 1
        elif c == ":" and depth == 0:
            start, end = i + 1, len(name)
    return name[start : max(start, end)]


def quote(data, cut=False):
    text = data.decode("utf-8", "replace")
    out = ['"']
    for c in text:
        out.append({'"': '\\"', "\\": "\\\\", "\n": "\\n", "\r": "\\r", "\t": "\\t", "\0": "\\0"}.get(c) or (c if c.isprintable() else "\\u{%x}" % ord(c)))
    return "".join(out) + ('…"' if cut else '"')


def kind(v):
    t = v.GetType().GetUnqualifiedType()
    # Only here `char` is C's, which is `i8`.
    if t.GetBasicType() in (lldb.eBasicTypeChar, lldb.eBasicTypeSignedChar):
        return "i8"
    if t.GetBasicType() == lldb.eBasicTypeVoid:
        return "()"
    if t.IsArrayType():
        of = rust_name(t.GetArrayElementType().GetName())
        size = t.GetArrayElementType().GetByteSize()
        return "[%s; %d]" % (of, t.GetByteSize() // size) if size else "[%s]" % of
    name = rust_name(t.GetName())
    return "&" + name[:-2] if name.endswith(" *") else name


def child(v, *path):
    for name in path:
        v = v.GetChildMemberWithName(name)
    return v


def number(v):
    return v.GetValueAsUnsigned(0)


def memory(v, address, size):
    if size <= 0:
        return b""
    e = lldb.SBError()
    data = v.GetProcess().ReadMemory(address, size, e)
    return data if e.Success() else b""


def at(v, address, t, name="x"):
    return v.CreateValueFromAddress(name, address, t)


def pointer_in(v):
    """The address in `Unique`, `NonNull`, `Box` and what else is wrapped around a pointer."""
    for _ in range(12):
        if v.GetType().IsPointerType():
            return v
        if v.GetNumChildren() == 0:
            break
        inner = child(v, "pointer")
        v = inner if inner.IsValid() else v.GetChildAtIndex(0)
    return None


def templates(v, i=0):
    t = v.GetType().GetUnqualifiedType().GetTemplateArgumentType(i)
    if not t.IsValid():
        return None
    return t.GetTypedefedType() if t.IsTypedefType() else t


class Items:
    """A list of the standard library: how long it is, and its entries one at a time."""

    def __init__(self, count, get, pairs=False, is_set=False, walk=None):
        self.count, self.get, self.pairs, self.is_set, self.walk = count, get, pairs, is_set, walk

    def first(self, n):
        if self.walk:
            out = []
            for x in self.walk():
                if len(out) >= n:
                    break
                out.append(x)
            return out
        return [self.get(i) for i in range(min(n, self.count))]


def raw_items(v, address, t, count, name="[%d]"):
    size = t.GetByteSize()
    return Items(count, lambda i: at(v, address + i * size, t, name % i))


def buffer_of(v, buf):
    """Address and type of the entries behind a `RawVec`."""
    p = pointer_in(child(buf, "inner", "ptr")) if child(buf, "inner").IsValid() else pointer_in(child(buf, "ptr"))
    return (number(p) if p else 0), templates(v)


def hash_items(v, table, pairs):
    inner = child(table, "table")
    entry = templates(table)
    if entry is None:
        return None
    ctrl = pointer_in(child(inner, "ctrl"))
    base, buckets, size = number(ctrl), number(child(inner, "bucket_mask")) + 1, entry.GetByteSize()

    def walk():
        seen = 0
        for start in range(0, min(buckets, FAR), 1024):
            for i, b in enumerate(memory(v, base + start, min(1024, buckets - start))):
                if b & 128 == 0:
                    # Entries lie before the control bytes, the first one last.
                    e = at(v, base - (start + i + 1) * size, entry)
                    yield (e.GetChildAtIndex(0), e.GetChildAtIndex(1)) if pairs else e.GetChildAtIndex(0)
                    seen += 1
                    if seen == number(child(inner, "items")):
                        return

    return Items(number(child(inner, "items")), None, pairs, not pairs, walk)


def tree_items(v, tree, pairs):
    count = number(child(tree, "length"))

    def walk():
        root = child(tree, "root")
        root = payload(root) or root
        # `Some(root)`
        while root.GetNumChildren() == 1 and not child(root, "node").IsValid():
            root = root.GetChildAtIndex(0)
        node = pointer_in(child(root, "node"))
        if node is None:
            return
        leaf = node.GetType().GetPointeeType()
        # `InternalNode` is a leaf with edges behind it.
        edges = leaf.GetByteSize()
        word = v.GetTarget().GetAddressByteSize()

        def slot(cells, i):
            e = cells.GetChildAtIndex(i)
            t = e.GetType()
            # MaybeUninit<K>, whose only named type is K.
            k = t.GetTemplateArgumentType(0)
            return at(v, e.GetLoadAddress(), k if k.IsValid() else t)

        def nodes(address, height):
            n = at(v, address, leaf)
            keys, values = child(n, "keys"), child(n, "vals")
            for i in range(number(child(n, "len")) + 1):
                if height > 0:
                    down = int.from_bytes(memory(v, address + edges + i * word, word), "little")
                    yield from nodes(down, height - 1)
                if i < number(child(n, "len")):
                    k = slot(keys, i)
                    yield (k, slot(values, i)) if pairs else k

        yield from nodes(number(node), number(child(root, "height")))

    return Items(count, None, pairs, not pairs, walk)


def items_of(v, k):
    """The entries of a list, map or set. `None` for anything else."""
    if k.startswith("&") and child(v, "data_ptr").IsValid():
        p = child(v, "data_ptr")
        return raw_items(v, number(p), p.GetType().GetPointeeType(), number(child(v, "length")))
    if v.GetType().IsArrayType():
        t = v.GetType().GetArrayElementType()
        size = t.GetByteSize()
        n = v.GetType().GetByteSize() // size if size else v.GetNumChildren()
        address = v.GetLoadAddress()
        if address == lldb.LLDB_INVALID_ADDRESS:
            return Items(n, v.GetChildAtIndex)
        return raw_items(v, address, t, n)
    if not LIBRARY.match(k):
        return None
    name = bare(k)
    if name == "Vec":
        address, t = buffer_of(v, child(v, "buf"))
        return raw_items(v, address, t, number(child(v, "len"))) if t else None
    if name == "VecDeque":
        address, t = buffer_of(v, child(v, "buf"))
        if t is None:
            return None
        head = child(v, "head")
        head = number(pointer_free(head))
        room = child(v, "buf", "inner", "cap")
        room, size = number(pointer_free(room)), t.GetByteSize()
        return Items(number(child(v, "len")), lambda i: at(v, address + (head + i) % max(room, 1) * size, t, "[%d]" % i))
    if name == "HashMap":
        base = child(v, "base")
        return hash_items(v, child(base if base.IsValid() else v, "table"), True)
    if name == "HashSet":
        inner = child(v, "base")
        inner = child(inner, "map") if inner.IsValid() else child(v, "map")
        base = child(inner, "base")
        return hash_items(v, child(base if base.IsValid() else inner, "table"), False)
    if name == "BTreeMap":
        return tree_items(v, v, True)
    if name == "BTreeSet":
        return tree_items(v, child(v, "map"), False)
    return None


def pointer_free(v):
    """The number in wrappers such as `UsizeNoHighBit` or `WrappedIndex`."""
    while v.GetNumChildren() > 0:
        v = v.GetChildAtIndex(0)
    return v


def text_of(v, k):
    """Content of what is a string, and whether it was cut."""
    name = bare(k)

    def read(address, length):
        return memory(v, address, min(length, LONG)), length > LONG

    if name == "str" or re.match(r"^&(mut )?(str|std::path::Path|std::ffi::os_str::OsStr|core::ffi::c_str::CStr)$", k) or k.startswith("alloc::boxed::Box<str"):
        if child(v, "data_ptr").IsValid():
            return read(number(child(v, "data_ptr")), number(child(v, "length")))
        return None
    if not LIBRARY.match(k) or name not in ("String", "OsString", "PathBuf"):
        return None
    inner = v
    while not child(inner, "len").IsValid():
        if inner.GetNumChildren() == 0:
            return None
        inner = inner.GetChildAtIndex(0)
    address, _ = buffer_of(inner, child(inner, "buf"))
    return read(address, number(child(inner, "len")))


def variant(v):
    """Name and content of the chosen variant of an enum that LLDB shows as a union."""
    if v.GetNumChildren() == 0:
        return None
    all_ = v.GetChildAtIndex(0)
    if all_.GetName() != "$variants$":
        return None
    default, chosen = None, None
    for i in range(all_.GetNumChildren()):
        c = all_.GetChildAtIndex(i)
        d = child(c, "$discr$")
        if not d.IsValid():
            default = c
            continue
        tag, said = number(d), c.GetName()[len("$variant$") :]
        # LLDB keeps 32 bits for the name. Larger tags are numbers that a length can't be.
        if said.isdigit() and (int(said) == tag or tag >= 1 << 63 and int(said) == tag & 0xFFFFFFFF):
            chosen = c
    chosen = chosen or default
    if chosen is None:
        return None
    value = child(chosen, "value")
    return bare(kind(value)), value


def payload(v):
    found = variant(v)
    return found and found[1]


def fields(v):
    out = []
    for i in range(v.GetNumChildren()):
        c = v.GetChildAtIndex(i)
        if "PhantomData" not in kind(c) and c.GetName() and not c.GetName().startswith("$"):
            out.append(c)
    return out


def is_place(name):
    return re.match(r"^(__)?\d+$", name or "") is not None


def shared(v, name):
    """What `Box`, `Rc` and `Arc` point to."""
    p = pointer_in(v)
    if p is None or number(p) == 0:
        return None
    to = p.Dereference()
    if name in ("Rc", "Arc"):
        value = child(to, "value")
        return value if value.IsValid() else child(to, "data")
    return to


def real(v, k):
    """What is behind a `dyn Trait`, found by its table of methods."""
    table = child(v, "vtable")
    if not table.IsValid():
        return None
    target = v.GetTarget()
    t = None
    # Its first entry drops the value, and from the fourth on come the methods. Both have the type in their name.
    for i in (0, 3, 4, 5):
        word = target.GetAddressByteSize()
        code = int.from_bytes(memory(v, number(table) + i * word, word), "little")
        name = readable(target.ResolveLoadAddress(code).GetFunction().GetName()) if code else ""
        m = re.match(r"^core::ptr::drop_(?:in_place|glue)(?:::)?<(.+)>$|^<(.+) as .+>::\w+$", name)
        if m:
            t = target.FindFirstType(m.group(1) or m.group(2))
            break
    data = child(v, "pointer")
    data = data if data.IsValid() else child(v, "data_ptr")
    return at(v, number(data), t) if t is not None and t.IsValid() else None


WRAPPERS = {
    "Cell": ("value",),
    "RefCell": ("value",),
    "UnsafeCell": ("value",),
    "ManuallyDrop": ("value",),
    "MaybeDangling": ("__0",),
    "Mutex": ("data",),
    "RwLock": ("data",),
    "Ref": ("value",),
    "RefMut": ("value",),
    "Wrapping": ("__0",),
    "MutexGuard": ("lock",),
    "RwLockWriteGuard": ("lock",),
    "RwLockReadGuard": ("data",),
    "Pin": ("__pointer", "pointer"),
}
SILENT = ("UnsafeCell", "MaybeDangling", "ManuallyDrop")


def scalar(v, k):
    if k == "char":
        n = number(v)
        c = chr(n) if n < 0x110000 else "\ufffd"
        special = {"'": "\\'", "\\": "\\\\", "\n": "\\n", "\r": "\\r", "\t": "\\t", "\0": "\\0"}
        return "'%s'" % (special.get(c) or (c if c.isprintable() else "\\u{%x}" % n))
    if k == "u8":
        return str(number(v))
    if k == "i8":
        return str(v.GetValueAsSigned())
    if k == "bool":
        return "true" if number(v) else "false"
    text = v.GetValue()
    if text is None:
        return None
    if k in ("f32", "f64"):
        return text + ".0" if re.match(r"^-?\d+$", text) else text
    # An enum without data: `High`, or its whole path.
    return text.rsplit("::", 1)[-1] if v.GetType().GetTypeClass() == lldb.eTypeClassEnumeration else text


def render(v, deep=None):
    deep = DEEP if deep is None else deep
    if not v.IsValid():
        return "?"
    e = v.GetError()
    if v.GetType().GetBasicType() == lldb.eBasicTypeVoid:
        return "()"
    if e.Fail():
        return "<%s>" % (e.GetCString() or "no value")
    k = kind(v)
    name = bare(k)
    text = text_of(v, k)
    if text is not None:
        return quote(*text) if k.startswith("&") or name in ("String", "OsString", "PathBuf") else "%s(%s)" % (name, quote(*text))
    t = v.GetType()
    if k == "()":
        return "()"
    if t.IsPointerType():
        to = t.GetPointeeType()
        if to.IsFunctionType() or k.startswith("fn(") or "(*)" in k:
            where = v.GetTarget().ResolveLoadAddress(number(v))
            return where.GetFunction().GetName() or where.GetSymbol().GetName() or v.GetValue()
        if number(v) == 0 or k.startswith("*") or bare(rust_name(to.GetName())) == "()":
            return "0x%x" % number(v)
        inner = v.Dereference()
        return "&" + render(inner, deep) if inner.GetError().Success() else "0x%x" % number(v)
    items = items_of(v, k)
    if items is not None:
        opening, closing = ("{", "}") if items.pairs or items.is_set else ("[", "]")
        front = "&" if k.startswith("&") else ""
        if deep == 0:
            return front + ("%s(%d entries)" % (name, items.count) if items.count and not front else opening + ("…" if items.count else "") + closing)
        shown = items.first(MANY)
        if items.pairs:
            parts = ["%s: %s" % (render(a, deep - 1), render(b, deep - 1)) for a, b in shown]
        else:
            parts = [render(i, deep - 1) for i in shown]
        more = ", … %d more" % (items.count - len(shown)) if items.count > len(shown) else ""
        return front + opening + ", ".join(parts) + more + closing
    if v.GetNumChildren() == 0:
        text = scalar(v, k)
        return text if text is not None else name or "()"
    if child(v, "vtable").IsValid():
        inner = real(v, k)
        shown = render(inner, deep) if inner is not None else re.sub(r"^.*?(dyn .*?)(, alloc::alloc::Global)?>?$", r"\1", k)
        return "&" + shown if k.startswith("&") else "%s(%s)" % (name, shown)
    found = variant(v)
    if found is not None:
        name, v = found
    elif k.startswith("serde_json::map::Map<") and child(v, "map").IsValid():
        return render(child(v, "map"), deep)
    elif k == "serde_json::number::Number" and child(v, "n").IsValid():
        shown = render(child(v, "n"), 1)
        plain = re.match(r"(?:PosInt|NegInt|Float)\((.*)\)$", shown)
        return plain.group(1) if plain else shown.strip('"')
    elif LIBRARY.match(k):
        if name in ("Box", "Rc", "Arc"):
            if fat_of(v) is not None:
                return unsized(v, name, deep)
            inner = shared(v, name)
            return "%s(%s)" % (name, render(inner, deep)) if inner is not None else name
        if name.startswith("Atomic"):
            return scalar(pointer_free(v), kind(pointer_free(v))) or name
        if name == "NonZero":
            return "NonZero(%s)" % scalar(pointer_free(v), kind(pointer_free(v)))
        if name in ("NonNull", "Unique") and pointer_in(v) is not None:
            return render(pointer_in(v), deep)
        if name in WRAPPERS:
            inner = next((c for c in (child(v, n) for n in WRAPPERS[name]) if c.IsValid()), None)
            if name in ("Ref", "RefMut") and inner is not None:
                inner = (pointer_in(inner) or inner).Dereference()
            if inner is not None:
                shown = render(inner, deep)
                if name.endswith("Guard"):
                    shown = re.sub(r"^&?(?:(?:Mutex|RwLock)\((.*)\)|(.*))$", lambda m: m.group(1) or m.group(2), shown, flags=re.S)
                return shown if name in SILENT else "%s(%s)" % (name, shown)
    all_ = fields(v)
    if not all_:
        return name
    if deep == 0:
        return "…" if k.startswith("(") else name + " {…}"
    shown, cut = all_[:MANY], ", …" if len(all_) > MANY else ""
    if all(is_place(c.GetName()) for c in all_):
        inner = ", ".join(render(c, deep - 1) for c in shown)
        if k.startswith("(") and found is None:
            return "(%s%s)" % (inner + ("," if len(all_) == 1 else ""), cut)
        return "%s(%s%s)" % (name, inner, cut)
    return "%s { %s%s }" % (name, ", ".join("%s: %s" % (c.GetName(), render(c, deep - 1)) for c in shown), cut)


def fat_of(v):
    while v.GetNumChildren():
        if child(v, "data_ptr").IsValid():
            return v
        v = v.GetChildAtIndex(0)
    return None


def unsized(v, name, deep):
    """`Rc<str>`, `Box<[T]>`: a pointer with a length."""
    fat = fat_of(v)
    p, count = child(fat, "data_ptr"), number(child(fat, "length"))
    address, t = number(p), p.GetType().GetPointeeType()
    if name != "Box":
        # Behind two counters.
        value = child(p.Dereference(), "value")
        value = value if value.IsValid() else child(p.Dereference(), "data")
        address, t = value.GetLoadAddress(), value.GetType()
        t = t.GetArrayElementType() if t.IsArrayType() else t
    # LLDB calls a `str` an array of `u8`.
    if t.GetByteSize() == 1 and rust_name(t.GetName()) == "u8" and ("<str" in kind(v) or "<u8[]" in kind(v)):
        data = memory(v, address, min(count, LONG))
        try:
            if "<str" in kind(v) or all(c.isprintable() or c in "\n\r\t\x1b" for c in data.decode()):
                return "%s(%s)" % (name, quote(data, count > LONG))
        except UnicodeDecodeError:
            pass
    if t.GetByteSize() == 0:
        return "%s([%d entries])" % (name, count)
    shown = [render(i, deep - 1) for i in raw_items(v, address, t, count).first(MANY)] if deep else ["…"]
    more = ", … %d more" % (count - len(shown)) if deep and count > len(shown) else ""
    return "%s([%s%s])" % (name, ", ".join(shown), more)


STEP = re.compile(r"\s*(?:\.(\w+)(\(\))?|\[\s*(\d+)\s*\])")
PASSED = ("unwrap", "borrow", "borrow_mut", "as_ref", "as_mut", "as_str", "as_slice", "iter", "clone", "lock", "read", "write", "deref", "get_mut", "expect")


class Plain:
    """A result that is no variable: a length."""

    def __init__(self, text, name):
        self.text, self.name = text, name


def through(v):
    """One step into a pointer, box, lock or the only variant with data. `None` at the end."""
    k = kind(v)
    if v.GetType().IsPointerType():
        return v.Dereference() if number(v) else None
    if child(v, "vtable").IsValid():
        return real(v, k)
    found = variant(v)
    if found is not None:
        return found[1]
    if not LIBRARY.match(k):
        return None
    name = bare(k)
    if name in ("Box", "Rc", "Arc"):
        return shared(v, name)
    if name in ("NonNull", "Unique"):
        return pointer_in(v)
    if name in ("Ref", "RefMut"):
        return (pointer_in(child(v, "value")) or v).Dereference()
    for n in WRAPPERS.get(name, ()):
        if child(v, n).IsValid():
            return child(v, n)
    # `Some`, `Ok` and the like.
    return v.GetChildAtIndex(0) if name in ("Some", "Ok", "Err") else None


def step(v, field, call, index):
    for _ in range(16):
        if v is None or not v.IsValid():
            return None
        k = kind(v)
        if call:
            if field in ("len", "is_empty"):
                text = text_of(v, k)
                items = items_of(v, k) if text is None else None
                count = None
                if text is not None:
                    count = number(child(v, "length")) if child(v, "length").IsValid() else number(length_of(v))
                elif items is not None:
                    count = items.count
                if count is not None:
                    return Plain(str(count), "usize") if field == "len" else Plain("true" if count == 0 else "false", "bool")
            elif field in ("is_some", "is_none", "is_ok", "is_err"):
                found = variant(v)
                if found is not None:
                    return Plain("true" if found[0].lower() == field[3:] else "false", "bool")
            elif field == "unwrap" and variant(v) is not None:
                name, inner = variant(v)
                return inner.GetChildAtIndex(0) if name in ("Some", "Ok") else None
            elif field in PASSED:
                return v
            elif field not in ("unwrap",):
                return None
            else:
                return v
        elif index is not None:
            items = items_of(v, k)
            if items is not None:
                if index >= items.count or items.pairs or items.is_set:
                    return None
                return items.get(index)
        else:
            way = re.match(r"semadex_(key|value)(\d+)$", field)
            items = items_of(v, k) if way else None
            if items is not None:
                i = int(way.group(2))
                found = items.first(i + 1)[i] if i < items.count else None
                return found[way.group(1) == "value"] if items.pairs and found else found
            for n in (field, "__" + field):
                c = child(v, n)
                if c.IsValid():
                    return c
        v = through(v)
    return None


def length_of(v):
    while not child(v, "len").IsValid():
        v = v.GetChildAtIndex(0)
    return child(v, "len")


def variable(frame, name):
    if name in semadex_side.kept:
        return semadex_side.kept[name]
    # The innermost of several with one name comes last.
    all_ = [v for v in frame.GetVariables(True, True, False, True) if v.GetName() == name]
    if all_:
        return all_[-1]
    v = frame.GetThread().GetProcess().GetTarget().FindFirstGlobalVariable(name)
    return v if v.IsValid() else None


def follow(frame, code):
    """The value of a path from a variable on. `None` if it is something else or leads nowhere."""
    code = code.strip()
    stars = len(code) - len(code.lstrip("*&"))
    m = re.match(r"\$?[^\W\d]\w*", code[stars:])
    if not m:
        return None
    v = variable(frame, m.group(0))
    i = stars + m.end()
    while v is not None and i < len(code):
        s = STEP.match(code, i)
        if not s or isinstance(v, Plain):
            return None
        v = step(v, s.group(1), s.group(2), int(s.group(3)) if s.group(3) else None)
        i = s.end()
    for c in reversed(code[:stars]):
        if c == "*" and v is not None and not isinstance(v, Plain):
            v = through(v) or v
    return v


def said(v, name=None):
    if isinstance(v, Plain):
        return {"value": v.text, "type": v.name, "variablesReference": 0}
    text = render(v)
    if len(text) > LONG:
        text = text[:LONG] + "…"
    simple = v.GetNumChildren() == 0 or text.startswith('"')
    out = {"value": text, "type": kind(v), "variablesReference": 0 if simple else 1}
    if name:
        out["name"] = name
    return out


def hidden(v):
    n = v.GetName() or ""
    return n.startswith("__") or n in ("_task_context", "") or n == "iter" and "::iter::" in kind(v)


def frame_of(debugger, command):
    """The commands start with the number of a thread and that of a frame in it. Returns the rest as well."""
    thread, frame, rest = (command + " ").split(" ", 2)
    process = debugger.GetSelectedTarget().GetProcess()
    return process.GetThreadByID(int(thread)).GetFrameAtIndex(int(frame)), rest.strip()


def semadex_locals(debugger, command, context, result, _):
    frame, _rest = frame_of(debugger, command)
    found = {}
    for v in frame.GetVariables(True, True, False, True):
        if not hidden(v):
            found.pop(v.GetName(), None)
            found[v.GetName()] = v
    out = []
    for n, v in list(found.items())[:200]:
        try:
            out.append(said(v, n))
        except Exception as e:
            out.append({"name": n, "value": "<%s>" % e, "type": kind(v), "variablesReference": 0})
    result.AppendMessage(json.dumps({"variables": out}))


def why_not(e):
    lines = [l for l in (e.GetCString() or "").splitlines() if "error:" in l]
    why = lines[0].split("error:", 1)[1].strip() if lines else (e.GetCString() or "it can't be evaluated")
    return re.sub(r"^<user expression \d+>:\d+:\d+: ", "", why)


def semadex_eval(debugger, command, context, result, _):
    """The expression comes as a JSON string, or with the number of entries to show in a list."""
    global DEEP, MANY, LONG
    frame, code = frame_of(debugger, command)
    code = json.loads(code)
    before = DEEP, MANY, LONG
    if isinstance(code, list):
        code, MANY = code
        DEEP, LONG = 3 * DEEP, 1000000
    try:
        v = follow(frame, code)
        if v is not None:
            answer = said(v)
        else:
            options = lldb.SBExpressionOptions()
            options.SetTimeoutInMicroSeconds(2000000)
            options.SetSuppressPersistentResult(True)
            v = frame.EvaluateExpression(code, options)
            e = v.GetError()
            if e.Fail():
                answer = {"error": why_not(e)}
            else:
                answer = said(v)
    except Exception as e:
        answer = {"error": str(e)}
    finally:
        DEEP, MANY, LONG = before
    result.AppendMessage(json.dumps(answer))


# LLDB steps around the standard library. A closure that the library calls would be missed with it, so all closures
# of the files at hand stop the step.
CLOSURES = {}
ARMED = []


def in_library(spec):
    path = ("%s/%s" % (spec.GetDirectory() or "", spec.GetFilename() or "")).replace("\\", "/")
    return not spec.IsValid() or "/library/" in path or path.startswith("/rustc/") or "cargo/registry/" in path


def closures_of(target):
    if target.GetProcess().GetUniqueID() not in CLOSURES:
        found = {}
        for c in target.FindGlobalFunctions("[{]closure", 100000, lldb.eMatchTypeRegex):
            f = c.GetFunction()
            start = f.GetStartAddress()
            start.OffsetAddress(f.GetPrologueByteSize())
            spec = f.GetStartAddress().GetLineEntry().GetFileSpec()
            if f.IsValid() and not in_library(spec):
                found.setdefault(str(spec), []).append(start)
        CLOSURES[target.GetProcess().GetUniqueID()] = found
    return CLOSURES[target.GetProcess().GetUniqueID()]


def disarm(target):
    for n in ARMED:
        target.BreakpointDelete(n)
    del ARMED[:]


def arm(target, thread, address):
    b = target.BreakpointCreateBySBAddress(address)
    b.SetThreadID(thread.GetThreadID())
    ARMED.append(b.GetID())


def semadex_disarm(debugger, command, context, result, _):
    disarm(debugger.GetSelectedTarget())
    result.AppendMessage("{}")


def semadex_arm(debugger, command, context, result, _):
    target = debugger.GetSelectedTarget()
    disarm(target)
    thread = frame_of(debugger, command)[0].GetThread()
    files = [f.GetLineEntry().GetFileSpec() for f in thread]
    for name in {str(f) for f in [f for f in files if not in_library(f)][:10]}:
        for address in closures_of(target).get(name, ()):
            arm(target, thread, address)
    result.AppendMessage(json.dumps({"ids": ARMED}))


def semadex_out(debugger, command, context, result, _):
    """A stop at the next place outside of the library."""
    semadex_arm(debugger, command, context, lldb.SBCommandReturnObject(), _)
    thread = frame_of(debugger, command)[0].GetThread()
    for f in list(thread)[1:]:
        if not in_library(f.GetLineEntry().GetFileSpec()):
            arm(debugger.GetSelectedTarget(), thread, f.GetPCAddress())
            break
    else:
        disarm(debugger.GetSelectedTarget())
    result.AppendMessage(json.dumps({"ids": ARMED}))


def __lldb_init_module(debugger, _):
    for name in ("semadex_locals", "semadex_eval", "semadex_arm", "semadex_out", "semadex_disarm", "semadex_say"):
        debugger.HandleCommand("command script add -f %s.%s %s" % (__name__, name, name.replace("_", "-")))

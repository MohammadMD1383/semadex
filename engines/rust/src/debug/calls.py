# Calls in expressions, for GDB and LLDB. GDB finds only the methods of the type itself, and passes and returns values as C
# does: `Some(4)` of an `Option<u32>` comes back as `Some(0)`. LLDB takes Rust for C++. So calls are made here, with each
# value taken apart into what stands in one register, and the rest of the expression gets the results. What is not the same
# in both is in `semadex_side`, an object with these methods:
#   name(type), size(type), pointee(type), shape(type)
#   type(value), data(value), number(value), address(value), read(way), inner(value), slice(value)
#   value(bytes, type), pointer(address, type), call(address, scalars, returned, type), functions(name), named(path), keep(value)
import json as semadex_json
import re as semadex_re

SEMADEX_ASKED = {"len", "is_empty", "is_some", "is_none", "is_ok", "is_err"}
SEMADEX_PASSED = {"unwrap", "borrow", "borrow_mut", "as_ref", "as_mut", "as_str", "as_slice", "iter", "clone", "lock", "read", "write", "deref", "get_mut"}
# With another type than the standard library's these can be anything.
SEMADEX_LOCKS = {"lock", "read", "write", "borrow", "borrow_mut", "get_mut", "unwrap"}
SEMADEX_LOCK = semadex_re.compile(r"(Mutex|RwLock|Lock|Cell|Guard)[^:]*$")
SEMADEX_LIBRARY = semadex_re.compile(r"(&|\[|\(|\*|(alloc|core|std|hashbrown)::)")
SEMADEX_WORD = semadex_re.compile(r"\$?[^\W\d]\w*")
SEMADEX_QUOTED = semadex_re.compile(r"\"(\\.|[^\"\\])*\"|'(\\.[^']*|[^'\\])'")
SEMADEX_LEFT_OUT = "Generic functions, and those that nothing calls, are left out of it"
semadex_side = None


class SemadexRefused(Exception):
    pass


class SemadexFunction:
    def __init__(self, name, address, takes, gives):
        self.name, self.address, self.takes, self.gives = name, address, takes, gives


def semadex_parts(t, fields=None):
    """The scalars a type is made of as `(offset, size, kind)`, where kind is `i`, `s` (signed), `p` or `f`. Rust passes
    one or two of them in registers of their own. `None` for anything else. `fields` are those of a variant, which is as
    large as the whole."""
    variant = fields is not None
    if not variant:
        if semadex_side.size(t) == 0:
            return []
        shape = semadex_side.shape(t)
        if shape is None:
            return None
        if shape[0] == "scalar":
            return [(0, semadex_side.size(t), shape[1])]
        if shape[0] == "enum":
            return semadex_enum_parts(shape[1], [semadex_parts(t, f) for f in shape[2]])
        fields = shape[1]
    all_ = []
    for offset, of in fields:
        if semadex_side.size(of):
            inner = semadex_parts(of)
            if inner is None:
                return None
            all_.append((of, [(offset + o, s, k) for o, s, k in inner]))
    if not variant and shape[0] == "union":
        return all_[0][1] if all_ and all(p == all_[0][1] for _, p in all_) else None
    if not all_:
        return [] if variant else None
    if len(all_) == 1:
        of, p = all_[0]
        return p if variant or semadex_side.size(of) == semadex_side.size(t) else None
    if len(all_) == 2 and all(len(p) == 1 for _, p in all_):
        return sorted(all_[0][1] + all_[1][1])
    return None


def semadex_enum_parts(tag, variants):
    if None in variants:
        return None
    full = [v for v in variants if v]
    tag = [(tag[0], tag[1], "i")] if tag else []
    if not full:
        return tag or None
    if not tag or any(o <= tag[0][0] < o + s for v in full for o, s, _ in v):
        # The tag is a value that the only variant with data can't have.
        return full[0] if len(full) == 1 else None
    first = full[0]
    same = all(len(v) == 1 and v[0][:2] == first[0][:2] and (v[0][2] == "f") == (first[0][2] == "f") for v in full)
    return sorted(tag + first) if same else None


def semadex_owns(t, deep=0):
    """Whether a value of this type is used up by the function that gets it."""
    name = semadex_side.name(t)
    if name.startswith("alloc::boxed::Box<"):
        return True
    if name.startswith(("&", "core::option::Option<&")) or deep > 8:
        return False
    shape = semadex_side.shape(t)
    if shape is None:
        return False
    if shape[0] == "scalar":
        return shape[1] == "p" and deep > 0
    fields = [f for v in shape[2] for f in v] if shape[0] == "enum" else shape[1]
    return any(semadex_owns(of, deep + 1) for _, of in fields)


def semadex_scalars(v, t):
    """How Rust passes a value: `(kind, size, number)` for each register. The type is that of the parameter, since GDB
    knows only the variant that it is of the type of an enum in memory."""
    import struct

    size, data, parts = semadex_side.size(t), semadex_side.data(v), semadex_parts(t)
    if parts is None:
        if size > 8:
            return [("p", 8, semadex_side.address(v))]
        parts = [(0, size, "i")]
    out = []
    for offset, size, kind in parts:
        part = data[offset : offset + size]
        if kind == "f" and size in (4, 8):
            out.append((kind, size, struct.unpack("<f" if size == 4 else "<d", part)[0]))
        elif size > 8:
            out += [("w", 8, int.from_bytes(part[:8], "little")), ("i", 8, int.from_bytes(part[8:], "little"))]
        else:
            out.append((kind, size, int.from_bytes(part, "little", signed=kind == "s")))
    return out


def semadex_coerced(v, wanted):
    """`&String` where a `&str` is wanted, and `&Vec<T>` for `&[T]`."""
    side = semadex_side
    if side.pointee(wanted) is not None and side.name(side.pointee(wanted)) == side.name(side.type(v)):
        # What a closure goes over are references, which the debugger looks through.
        return side.pointer(side.address(v), wanted)
    if not side.name(wanted).startswith("&") or side.pointee(side.type(v)) is None:
        return v
    to = side.inner(v)
    for _ in range(5):
        # A `Cow` leads to what it borrows or owns.
        if to is None:
            break
        name = side.name(side.type(to))
        if name.startswith("alloc::borrow::Cow<"):
            to = side.field(to, "0")
            continue
        if name == side.name(wanted):
            return to
        part, array = side.slice(to), semadex_re.match(r"\[(.*); (\d+)\]$|([^&].*)\[(\d+)\]$", name)
        if array:
            part = side.address(to), int(array.group(2) or array.group(4)), "[%s]" % (array.group(1) or array.group(3))
        if part and side.name(wanted) in ("&" + part[2], "&mut " + part[2]):
            return side.value(part[0].to_bytes(8, "little") + part[1].to_bytes(8, "little"), wanted)
        to = side.inner(to)
    return v


def semadex_placed(scalars, taken):
    """The arguments in an order in which each gets the register or place on the stack that Rust means: two halves of 16
    bytes (`w` and what follows) are never torn apart. `taken` is how many registers are in use for the result."""
    if not any(k == "w" for k, _, _ in scalars):
        return scalars
    if getattr(semadex_side, "is_apple_arm64", lambda: False)():
        # Darwin ARM64 uses x8 for an indirect result, not an argument register,
        # and permits a 16-byte integer to begin in an odd-numbered x register.
        # Keep the halves together in the register-only case. Do not guess at
        # Darwin's differently packed stack arguments for wide values.
        if sum(k != "f" for k, _, _ in scalars) > 8 or sum(k == "f" for k, _, _ in scalars) > 8:
            raise SemadexRefused("a value of 16 bytes can't be passed on the stack on this processor")
        return scalars
    out, stack, ints, floats, i = [], [], taken, 0, 0
    x86 = semadex_side.is_x86()
    while i < len(scalars):
        one = scalars[i]
        i += 1
        if one[0] == "f":
            (out if floats < 8 else stack).append(one)
            floats += 1
        elif one[0] != "w":
            (out if ints < 6 or not x86 else stack).append(one)
            ints += 1
        else:
            both = [one, scalars[i]]
            i += 1
            if not x86:
                if ints % 2 or ints > 6:
                    raise SemadexRefused("a value of 16 bytes can't be passed at this place on this processor")
                out += both
                ints += 2
            elif ints <= 4:
                out += both
                ints += 2
            else:
                stack += [("i", 8, 0)] * (len(stack) % 2) + both
    if stack:
        out += [("i", 8, 0)] * max(0, 6 - ints)
    return out + stack


class SemadexOption:
    """`Some(..)` or `None` as it is written, which gets its type from the parameter."""

    def __init__(self, held):
        self.held = held

    def made(self, wanted):
        side = semadex_side
        name, shape = side.name(wanted), side.shape(wanted)
        if not name.startswith("core::option::Option<") or not shape or shape[0] != "enum":
            raise SemadexRefused("it takes a `%s`, which is no `Option`" % name.replace("*mut ", "&"))
        held = [v[0] for v in shape[2] if v]
        out = bytearray(side.size(wanted))
        if not held or shape[1] is None:
            raise SemadexRefused("a `%s` can't be made here" % name)
        (at, of), (tag, size) = held[0], shape[1]
        apart = tag + size <= at or at + side.size(of) <= tag
        if self.held is not None:
            v = semadex_coerced(self.held, of)
            own, inner = side.shape(side.type(v)), side.shape(of)
            if own and inner and own[0] == inner[0] == "scalar" and own[1] in ("i", "s") and inner[1] in ("i", "s"):
                data = (int(side.number(v)) % (1 << 8 * side.size(of))).to_bytes(side.size(of), "little")
            elif side.name(side.type(v)) == side.name(of):
                data = side.data(v)
            else:
                raise SemadexRefused("it takes a `%s`, not one of `%s`" % (name.replace("*mut ", "&"), side.name(side.type(v)).replace("*mut ", "&")))
            if apart:
                out[tag] = 1
            out[at : at + len(data)] = data
        elif not apart and side.pointee(of) is None and not side.name(of).startswith("&"):
            # Which of the values that it never has says so isn't known.
            raise SemadexRefused("the `None` of a `%s` can't be made here" % name)
        return side.value(bytes(out), wanted)


def semadex_invoke(f, given, unwritten=0):
    """Calls a function of the program with values as they are, the first `unwritten` of which nobody wrote."""
    side = semadex_side
    if len(f.takes) != len(given):
        wants, has = len(f.takes) - unwritten, len(given) - unwritten
        raise SemadexRefused("it takes %d argument%s, and %d %s given" % (wants, "s" * (wants != 1), has, "is" if has == 1 else "are"))
    scalars = []
    for i, (v, w) in enumerate(zip(given, f.takes)):
        if semadex_owns(w):
            raise SemadexRefused("it takes `%s` by value and would use it up, so it is not called" % side.name(w))
        v = v.made(w) if isinstance(v, SemadexOption) else semadex_coerced(v, w)
        own, wanted = side.shape(side.type(v)), side.shape(w)
        if own and wanted and own[0] == wanted[0] == "scalar" and "p" not in (own[1], wanted[1]) and not (own[1] == "f" and wanted[1] != "f"):
            number = side.number(v)
            size = side.size(w)
            if wanted[1] == "f":
                scalars.append(("f", size, float(number)))
            elif size > 8:
                scalars += [("w", 8, int(number) % (1 << 64)), ("i", 8, (int(number) >> 64) % (1 << 64))]
            else:
                number = int(number) % (1 << 8 * size)
                scalars.append((wanted[1], size, number - (1 << 8 * size) if wanted[1] == "s" and number >> 8 * size - 1 else number))
        elif side.name(side.type(v)) != side.name(w):
            # Debuggers call every reference a pointer.
            named = [side.name(t).replace("*mut ", "&") for t in (side.type(v), w)]
            raise SemadexRefused("argument %d is a `%s`, and it takes a `%s`" % (i + 1 - unwritten, *named))
        else:
            scalars += semadex_scalars(v, w)
    if any(k == "f" and (n != n or n in (float("inf"), float("-inf"))) for k, _, n in scalars):
        raise SemadexRefused("infinite numbers and NaN can't be passed here")
    size = side.size(f.gives) if f.gives is not None else 0
    if size == 0:
        side.call(f.address, semadex_placed(scalars, 0), [], f.gives)
        return None
    parts = semadex_parts(f.gives)
    if parts is None:
        # In memory that the caller provides, from 9 bytes on.
        parts = [(0, size, "i" if size <= 8 else "m")]
    elif len(parts) == 1 and parts[0][1] > 8:
        o, _, k = parts[0]
        if k == "f":
            raise SemadexRefused("a `%s` that it returns can't be read" % side.name(f.gives))
        parts = [(o, 8, "i"), (o + 8, 8, "i")]
    data = bytearray(size)
    scalars = semadex_placed(scalars, int(parts[0][2] == "m"))
    for (o, s, _), got in zip(parts, side.call(f.address, scalars, parts, f.gives)):
        data[o : o + s] = got[:s]
    return side.value(bytes(data), f.gives)


def semadex_method(v, name, given, quiet=False):
    """Calls a method the way Rust looks for it: on the value, then on what it leads to."""
    side, first, found, foreign = semadex_side, v, None, False
    for _ in range(12):
        if v is None:
            break
        t = side.name(side.type(v))
        # Such as `Metadata`; what has entries needs no call for their number.
        asked = quiet and name in ("len", "is_empty") and semadex_re.match(r"std::(fs|os|process|net|time)::", t)
        if quiet and not asked and (SEMADEX_LIBRARY.match(t) or name in SEMADEX_LOCKS and SEMADEX_LOCK.search(semadex_re.sub(r"<.*", "", t))):
            v = side.inner(v)
            continue
        foreign = not SEMADEX_LIBRARY.match(t)
        if found is None:
            found = [f for f in side.functions(name) if f.takes]
        fits = []
        for f in found:
            to = side.pointee(f.takes[0])
            if to is not None and side.name(to) == t and not side.name(f.takes[0]).startswith("alloc::boxed"):
                fits.append((f, True))
            elif side.name(f.takes[0]) == t:
                fits.append((f, False))
        if not fits:
            part = side.slice(v)
            for f in found if part else ():
                if side.name(f.takes[0]) in ("&" + part[2], "&mut " + part[2]):
                    data = part[0].to_bytes(8, "little") + part[1].to_bytes(8, "little")
                    return semadex_invoke(f, [side.value(data, f.takes[0])] + given, 1)
        if len(fits) > 1:
            # Those of the type itself go before those of traits.
            base = semadex_re.sub(r"<.*", "", t)
            own = semadex_re.compile(r"<?%s(<.*>)?>?::\w+(<.*)?$" % semadex_re.escape(base))
            fits = [x for x in fits if own.match(x[0].name) and " as " not in x[0].name] or fits
        if len(fits) > 1:
            raise SemadexRefused("several traits give `%s` a method `%s`: %s" % (t, name, ", ".join(x[0].name for x in fits[:5])))
        if fits:
            f, by_pointer = fits[0]
            return semadex_invoke(f, [side.pointer(side.address(v), f.takes[0]) if by_pointer else v] + given, 1)
        v = side.inner(v)
    if quiet and not (foreign and name in ("as_str", "as_slice", "iter", "len", "is_empty", "read", "write", "get_mut")):
        return NotImplemented
    raise SemadexRefused("`%s` has no method `%s` in this program. %s" % (side.name(side.type(first)), name, SEMADEX_LEFT_OUT))


def semadex_function(path):
    """A function by its path; `None` for a struct or variant that is written like a call."""
    f = semadex_side.named(path)
    if f is not None:
        return f
    if path.split("::")[-1][:1].isupper():
        return None
    plain = semadex_re.sub(r"::<.*", "", "::".join(p for p in path.split("::") if p not in ("crate", "self", "super")))
    found = []
    for f in semadex_side.functions(plain.split("::")[-1]):
        # `<shop::Cart>::new` and `shop::Cart::new` are one.
        name = semadex_re.sub(r"^<([^<> ]*)[^ ]*>::", r"\1::", f.name)
        if ("::" + semadex_re.sub(r"<.*", "", name)).endswith("::" + plain):
            found.append(f)
    if "::" not in plain:
        # Methods have a type in front.
        found = [f for f in found if not f.name.startswith("<") and "{impl#" not in f.name] or found
    if len(found) == 1:
        return found[0]
    if found:
        raise SemadexRefused("`%s` can be %s" % (path, " or ".join(f.name for f in found[:5])))
    raise SemadexRefused("no function `%s` is in this program. %s" % (path, SEMADEX_LEFT_OUT))


def semadex_closure(way):
    """The code of a closure that a variable holds, and the variable."""
    try:
        v = semadex_side.read(way)
    except SemadexRefused:
        return None
    for _ in range(4):
        m = v is not None and semadex_re.match(r"(.*::)\{closure_env#(\d+)\}", semadex_side.name(semadex_side.type(v)))
        if m or v is None:
            break
        v = semadex_side.inner(v)
    if not m:
        return None
    side, kind = semadex_side, semadex_side.name(semadex_side.type(v))

    def plain(n):
        """Without what stands in `<..>`, except the type of an `impl`; `async` functions and blocks are closures too."""
        n = semadex_re.sub(r"\{(async_fn|async_block|async_closure|gen_block|closure)(_env)?#", "{closure#", n)
        while semadex_re.search(r"(?<!^)<[^<>]*>", n):
            n = semadex_re.sub(r"(?<!^)<[^<>]*>", "", n)
        return n

    whole = plain(m.group(1)) + "{closure#%s}" % m.group(2)
    # The symbol of a method has its type where the type of the closure only has a number.
    end = "::" + semadex_re.sub(r".*\{impl#\d+\}::", "", whole)
    found = [f for f in side.functions("{closure#%s}" % m.group(2)) if ("::" + plain(f.name)).endswith(end)]
    found = [f for f in found if plain(f.name) == whole] or found
    if len(found) != 1:
        why = "is in this program more than once" if found else "is not in this program"
        raise SemadexRefused("the code of the closure `%s` %s" % (way, why))
    f = found[0]
    if f.takes and (side.pointee(f.takes[0]) is not None and side.name(side.pointee(f.takes[0])) == kind):
        return f, side.pointer(side.address(v), f.takes[0])
    # The code of one that keeps something is said to take only its other parameters.
    for name, t in side.captured(v):
        of = side.name(t)
        if semadex_owns(t) or not name.startswith("_ref__") and (of.startswith("&mut ") or side.pointee(t) is not None and of[:1] != "&"):
            raise SemadexRefused("the closure `%s` owns `%s` and may use it up, so it is not called" % (way, name.removeprefix("_ref__")))
    itself = side.pointer(side.address(v), None, v)
    return SemadexFunction(f.name, f.address, [side.type(itself)] + list(f.takes), f.gives), itself


def semadex_count(given, which):
    """How many point to what an `Rc` or `Arc` holds: two numbers in front of it."""
    v = given[0] if len(given) == 1 else None
    for _ in range(3):
        if v is None or semadex_re.match(r"alloc::[\w:]*::(Rc|Arc)<", semadex_side.name(semadex_side.type(v))):
            break
        v = semadex_side.inner(v)
    else:
        v = None
    if v is None:
        raise SemadexRefused("`%s_count` wants an `Rc` or `Arc`" % which)
    at = int.from_bytes(semadex_side.data(v)[:8], "little")
    # All strong ones together hold one weak one.
    return semadex_side.word(at) if which == "strong" else semadex_side.word(at + 8) - 1


def semadex_until(code, i):
    """Where the bracket at `i` closes."""
    depth = 0
    while i < len(code):
        c = code[i]
        quoted = SEMADEX_QUOTED.match(code, i)
        if quoted:
            i = quoted.end() - 1
        elif c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
            if depth == 0:
                return i
        i += 1
    raise SemadexRefused("a bracket is not closed")


def semadex_arguments(code):
    out, start, i = [], 0, 0
    while i < len(code):
        m = SEMADEX_QUOTED.match(code, i)
        if m or code[i] in "([{":
            i = m.end() if m else semadex_until(code, i) + 1
            continue
        if code[i] == ",":
            out.append(code[start:i])
            start = i + 1
        i += 1
    out.append(code[start:])
    values = []
    for a in (a.strip() for a in out if a.strip()):
        option = semadex_re.fullmatch(r"None|Some\((.*)\)", a, semadex_re.S)
        if option:
            values.append(SemadexOption(semadex_arguments(option.group(1))[0] if option.group(1) else None))
            continue
        a = semadex_calls(a)
        inner = semadex_re.match(r"&(?:mut )?(?:\*(?=\w+$))?([^&].*)", a, semadex_re.S)
        try:
            v = semadex_side.read(inner.group(1)) if inner else None
        except SemadexRefused:
            v = None
        values.append(semadex_side.read(a) if v is None else semadex_side.pointer(semadex_side.address(v), None, v))
    return values


def semadex_calls(code):
    """The expression with every call made and its result in the place of it."""
    out, i = "", 0
    while i < len(code):
        c = code[i]
        text = SEMADEX_QUOTED.match(code, i)
        way = None
        if text and c == '"' and code.startswith(".", text.end()):
            way, i = semadex_side.keep(semadex_side.read(text.group())), text.end()
            text = None
        text = text or way is None and semadex_re.compile(r"\d[\w.]*").match(code, i)
        if text:
            out += text.group()
            i = text.end()
            continue
        m = SEMADEX_WORD.match(code, i)
        if way is not None:
            pass
        elif m:
            way = m.group()
            i = m.end()
            while code.startswith("::", i):
                if code.startswith("::<", i):
                    depth, j = 0, i + 2
                    while j < len(code):
                        depth += {"<": 1, ">": -1}.get(code[j], 0)
                        j += 1
                        if depth == 0:
                            break
                    way += code[i:j]
                    i = j
                    continue
                m = SEMADEX_WORD.match(code, i + 2)
                if not m:
                    break
                way += "::" + m.group()
                i = m.end()
            count = semadex_re.search(r"\b(?:Rc|Arc)(?:::<.*>)?::(strong|weak)_count$", way)
            if count and code.startswith("(", i):
                end = semadex_until(code, i)
                way, i = str(semadex_count(semadex_arguments(code[i + 1 : end]), count.group(1))), end + 1
            elif code.startswith("(", i):
                end = semadex_until(code, i)
                closure = None if "::" in way else semadex_closure(way)
                f = None if closure else semadex_function(way)
                if closure:
                    r = semadex_invoke(closure[0], [closure[1]] + semadex_arguments(code[i + 1 : end]), 1)
                    way = "()" if r is None else semadex_side.keep(r)
                elif f is None:
                    way += "(" + semadex_calls(code[i + 1 : end]) + ")"
                else:
                    r = semadex_invoke(f, semadex_arguments(code[i + 1 : end]))
                    way = "()" if r is None else semadex_side.keep(r)
                i = end + 1
        elif c == "(":
            end = semadex_until(code, i)
            way = "(" + semadex_calls(code[i + 1 : end]) + ")"
            i = end + 1
        else:
            out += c
            i += 1
            continue
        while i < len(code):
            if code[i] == "[":
                end = semadex_until(code, i)
                way += "[" + semadex_calls(code[i + 1 : end]) + "]"
                i = end + 1
                continue
            m = semadex_re.compile(r"\.\s*(\w+)").match(code, i)
            if not m:
                break
            name, i = m.group(1), m.end()
            if not code.startswith("(", i):
                way += "." + name
                continue
            end = semadex_until(code, i)
            inside = code[i + 1 : end].strip()
            i = end + 1
            known = not inside and (name in SEMADEX_ASKED or name in SEMADEX_PASSED)
            r = semadex_method(semadex_side.read(way), name, semadex_arguments(inside), known)
            if r is NotImplemented:
                way += ".%s()" % name
            else:
                way = "()" if r is None else semadex_side.keep(r)
        out += way
    return out


def semadex_made(code):
    try:
        return {"code": semadex_calls(code)}
    except Exception as e:
        return {"error": str(e)}

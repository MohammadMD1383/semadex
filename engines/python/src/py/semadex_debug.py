"""Puts debugpy into a Python that `semadex debug` has started, and waits until it knows the breakpoints.

It is a plugin of pytest too. PYTEST_DONT_REWRITE"""

import json
import os
import sys


def start(port):
    folder = os.environ["SEMADEX_DEBUGPY"]
    # The copy that comes with semadex needs 3.10. An older Python uses its own, where it has one.
    ours = sys.version_info >= (3, 10)
    if ours:
        sys.path.insert(0, folder)
    # It warns of every module that is frozen into Python, where breakpoints don't work.
    os.environ.setdefault("PYDEVD_DISABLE_FILE_VALIDATION", "1")
    try:
        import debugpy.server.api
    except ImportError:
        version = "%d.%d" % sys.version_info[:2]
        sys.stderr.write("semadex: Python %s can't be debugged without debugpy; `pip install debugpy` adds it\n" % version)
        return
    finally:
        if ours:
            # Later, and behind what the program has: debugpy still loads parts of itself.
            sys.path.remove(folder)
            sys.path.append(folder)
    install()
    _watch_tests()
    # Programs that this one starts come here on their own.
    debugpy.configure(subProcess=False)
    debugpy.connect(("127.0.0.1", port), access_token=os.environ["SEMADEX_DEBUG_TOKEN"])
    debugpy.wait_for_client()
    _watch_the_end()


def _watch_the_end():
    """Before 3.12 debugpy misses exceptions that leave the main thread, unless it has started it itself."""
    from _pydevd_bundle.pydevd_constants import PYDEVD_USE_SYS_MONITORING

    if PYDEVD_USE_SYS_MONITORING:
        return
    show = sys.excepthook

    def showing(kind, error, trace):
        if not issubclass(kind, (SystemExit, KeyboardInterrupt)):
            _failed((kind, error, trace))
        show(kind, error, trace)

    sys.excepthook = showing


def attach(folder, port, token):
    """The same in a program that runs already. This file was run there, not imported."""
    module = type(sys)("semadex_debug")
    module.__dict__.update(globals())
    sys.modules["semadex_debug"] = module
    os.environ.setdefault("PYDEVD_DISABLE_FILE_VALIDATION", "1")
    place = os.path.join(folder, "debugpy", "server")
    # debugpy logs the kind of processor, for which Python starts `uname`. LLDB gives up when the program starts another meanwhile.
    import platform

    processor = getattr(platform, "_Processor", None)
    get = processor and processor.get
    if processor:
        processor.get = staticmethod(lambda: "")
    try:
        sys.path.insert(0, folder)
        try:
            import debugpy.server.api
        finally:
            if folder in sys.path:
                sys.path.remove(folder)
            if folder not in sys.path:
                sys.path.append(folder)
        install()
        sys.path.insert(0, place)
        try:
            import attach_pid_injected

            attach_pid_injected.attach({"mode": "connect", "address": ["127.0.0.1", port], "adapter_access_token": token, "wait_for_client": False, "log_to": None})
        finally:
            if place in sys.path:
                sys.path.remove(place)
    finally:
        if processor:
            processor.get = get
            # So that the program itself still learns it.
            platform._uname_cache = None


def install():
    """What we add to debugpy."""
    _show_fields()
    _follow_forks()
    # At the end its threads wait for each other in vain, half a second long.
    import pydevd

    pydevd.PyDB.dispose_and_kill_all_pydevd_threads.__defaults__ = (True, 0.1)


def said(message, names, own):
    """What a breakpoint logs: texts and code by turns. debugpy would leave out why code fails."""
    from _pydevd_bundle.pydevd_safe_repr import SafeRepr

    number, parts = json.loads(bytes.fromhex(message).decode())
    out = "\x01semadex:%d\x01" % number
    for text, code in parts:
        out += text
        if code:
            try:
                out += SafeRepr()(eval(code, names, own))
            except Exception as e:
                out += "<%s: %s>" % (type(e).__name__, e)
    return out


def holds(message, names, own):
    """Whether the condition of a breakpoint is fulfilled. debugpy would keep it to itself that it can't tell."""
    number, code = json.loads(bytes.fromhex(message).decode())
    try:
        try:
            return eval(code, names, own)
        except NameError:
            # The code of a comprehension or lambda sees only global names.
            return eval(code, {**names, **own})
    except Exception as e:
        why = "%s: %s" % (type(e).__name__, e)
        if _told.get(number) != why:
            _told[number] = why
            import pydevd

            from _pydevd_bundle.pydevd_comm import NetCommand
            from _pydevd_bundle.pydevd_comm_constants import CMD_WRITE_TO_CONSOLE

            debugger = pydevd.get_global_debugger()
            debugger.writer.add_command(debugger.cmd_factory.make_io_message("\x02semadex:%d\x01%s" % (number, why), 1))
        return False


_told = {}


def _watch_tests():
    """Test runners catch everything, so a failed test is shown when its runner hears of it."""
    plugins = os.environ.get("PYTEST_PLUGINS", "")
    if "semadex_debug" not in plugins:
        os.environ["PYTEST_PLUGINS"] = plugins + "," * bool(plugins) + "semadex_debug"
    if "unittest" not in sys.modules:
        sys.meta_path.insert(0, _Unittest)


def pytest_exception_interact(call):
    _failed(call.excinfo._excinfo)


def _failed(error):
    import debugpy

    try:
        debugpy.trigger_exception_handler(error)
    except Exception:
        # Then it is only a failed test.
        pass


class _Unittest:
    """Waits until `unittest.result` is imported, which most programs never do."""

    @classmethod
    def find_spec(cls, name, path=None, target=None):
        if name != "unittest.result":
            return None
        from importlib.util import find_spec

        sys.meta_path.remove(cls)
        spec = find_spec(name)
        load = spec.loader.exec_module

        def exec_module(module):
            load(module)
            for how in ("addError", "addFailure"):
                setattr(module.TestResult, how, cls.telling(getattr(module.TestResult, how)))

        spec.loader.exec_module = exec_module
        return spec

    @staticmethod
    def telling(add):
        def adding(self, test, error):
            _failed(error)
            return add(self, test, error)

        return adding


def _follow_forks():
    """A fork has the state of the debugger, but not its threads."""
    if hasattr(os, "_semadex_forks"):
        return
    os._semadex_forks = True
    from _pydev_bundle import pydev_monkey

    for name in ("fork", "forkpty"):
        if hasattr(os, name):
            setattr(os, name, _forking(getattr(os, name), pydev_monkey))


def _forking(fork, monkey):
    def forking():
        child = fork()
        if (child[0] if isinstance(child, tuple) else child) == 0 and _is_debugged():
            monkey._on_forked_process(setup_tracing=True)
            import debugpy

            debugpy.wait_for_client()
        return child

    return forking


def _is_debugged():
    from _pydevd_bundle.pydevd_constants import get_global_debugger

    return get_global_debugger() is not None


def _show_fields():
    """`Cart(items=[…])` in place of `<shop.Cart object at 0x7f…>`, at any depth."""
    from _pydevd_bundle.pydevd_safe_repr import SafeRepr

    if SafeRepr._repr_other.__name__ == "fields":
        return
    other = SafeRepr._repr_other

    def fields(self, value, level):
        kind = type(value)
        if kind.__repr__ is not object.__repr__ or kind.__str__ is not object.__str__:
            return other(self, value, level)
        found = dict(getattr(value, "__dict__", None) or {})
        for c in kind.__mro__:
            slots = c.__dict__.get("__slots__", ())
            for name in (slots,) if isinstance(slots, str) else slots:
                member = c.__dict__.get(name)
                if type(member).__name__ == "member_descriptor":
                    try:
                        found[name] = member.__get__(value, kind)
                    except AttributeError:
                        pass
        return parts(self, kind.__name__, value, found, level)

    def parts(self, name, value, found, level):
        yield name + "("
        # `maxcollection` has one number for each level.
        if found and level >= len(self.maxcollection):
            yield "..."
        else:
            for n, (k, v) in enumerate(found.items()):
                if n:
                    yield ", "
                if n >= self.maxcollection[level]:
                    yield "..."
                    break
                yield "%s=" % (k,)
                for p in self._repr(v, 100 if v is value else level + 1):
                    yield p
        yield ")"

    SafeRepr._repr_other = fields
    # Three levels: an order, its items, their fields.
    SafeRepr.maxcollection = (60, 20, 10)

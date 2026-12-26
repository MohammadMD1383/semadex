"""Looks a few hundred times a second at what every thread does, for `semadex run profile`."""

import json
import os
import sys
import threading
import time

_state = {}


def _look():
    """The threads' stacks, each entry once with the time that it stands for."""
    own = threading.get_ident()
    stop = os.path.join(_state["out"], "stop")
    stacks, last, checked = _state["stacks"], time.perf_counter(), 0.0
    while not _state["over"]:
        time.sleep(_state["every"])
        now = time.perf_counter()
        # A long call into C holds the interpreter; the sample after it stands for all of that time.
        passed, last = now - last, now
        for thread, frame in sys._current_frames().items():
            if thread == own:
                continue
            stack = []
            while frame is not None and len(stack) < 400:
                stack.append((frame.f_code, frame.f_lineno))
                frame = frame.f_back
            key = tuple(stack)
            stacks[key] = stacks.get(key, 0.0) + passed
        del frame
        if now - checked > 0.1:
            checked = now
            if os.path.exists(stop):
                save()
                _state["leave"](130)


def save():
    if _state.get("over"):
        return
    _state["over"] = True
    numbers, codes, out = {}, [], []
    for stack, spent in list(_state["stacks"].items()):
        row = []
        for code, line in stack:
            if code not in numbers:
                numbers[code] = len(codes)
                name = getattr(code, "co_qualname", code.co_name)
                codes.append([os.path.abspath(code.co_filename) if not code.co_filename.startswith("<") else code.co_filename, code.co_firstlineno, name])
            row.append([numbers[code], line or 0])
        out.append([round(spent, 6), row])
    memory = 0
    try:
        import resource

        memory = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss * (1 if sys.platform == "darwin" else 1024)
    except ImportError:
        pass
    data = {"codes": codes, "stacks": out, "wall": time.perf_counter() - _state["began"], "cpu": time.process_time() - _state["cpu"], "memory": memory, "command": sys.argv[:3] if hasattr(sys, "argv") else []}
    with open(os.path.join(_state["out"], "%d.json" % os.getpid()), "w") as f:
        json.dump(data, f)


def _begin():
    _state.update(stacks={}, over=False, began=time.perf_counter(), cpu=time.process_time())
    threading.Thread(target=_look, name="semadex", daemon=True).start()


def start(out):
    from semadex_coverage import at_the_end

    _state.update(out=out, every=0.002, leave=os._exit)
    sys.setswitchinterval(0.0005)
    at_the_end(save)
    if hasattr(os, "register_at_fork"):
        os.register_at_fork(after_in_child=_begin)
    _begin()

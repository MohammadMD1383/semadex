"""Which lines of a project run, for `semadex run coverage`. Needs nothing but Python."""

import json
import os
import sys

_seen = {}
_own = {}
_state = {"saved": 0}


def _is_own(name):
    known = _own.get(name)
    if known is None:
        # Not `abspath`: tests of asynchronous code can forbid it.
        path = os.path.normpath(os.path.join(_state["at"], name)) if name and not name.startswith("<") else ""
        root = _state["root"]
        norm = os.path.normcase(path)
        known = path if norm.startswith(root) and "site-packages" not in norm and os.sep + "." not in norm[len(root) - 1 :] else ""
        _own[name] = known
    return known


def save():
    if _seen:
        _state["saved"] += 1
        name = "%d-%d-%d.json" % (os.getpid(), _state["saved"], id(_seen))
        with open(os.path.join(_state["out"], name), "w", encoding="utf-8") as f:
            json.dump({k: sorted(v) for k, v in list(_seen.items())}, f)


def at_the_end(what):
    """Also where a forked process ends without cleaning up."""
    import atexit

    atexit.register(what)
    leave = os._exit

    def _exit(status=0):
        try:
            what()
        finally:
            leave(status)

    os._exit = _exit


def start(out, root):
    _state["at"] = os.getcwd()
    _state["out"], _state["root"] = out, os.path.normcase(os.path.join(os.path.abspath(root), ""))
    at_the_end(save)
    monitoring = getattr(sys, "monitoring", None)
    if monitoring is not None:
        disable = monitoring.DISABLE

        def line(code, number):
            path = _is_own(code.co_filename)
            if path:
                _seen.setdefault(path, set()).add(number)
            return disable

        for tool in (4, 3, monitoring.PROFILER_ID):
            try:
                monitoring.use_tool_id(tool, "semadex")
            except ValueError:
                continue
            monitoring.register_callback(tool, monitoring.events.LINE, line)
            monitoring.set_events(tool, monitoring.events.LINE)
            return
    import threading

    def local(frame, event, _):
        if event == "line":
            _seen[_own[frame.f_code.co_filename]].add(frame.f_lineno)
        return local

    def trace(frame, _event, _arg):
        path = _is_own(frame.f_code.co_filename)
        if path:
            _seen.setdefault(path, set()).add(frame.f_lineno)
            return local
        return None

    sys.settrace(trace)
    threading.settrace(trace)


def _starts(code):
    import dis

    for _, line in dis.findlinestarts(code):
        if line:
            yield line
    for c in code.co_consts:
        if hasattr(c, "co_code"):
            for line in _starts(c):
                yield line


def _is_for_types(test):
    import ast

    name = test.attr if isinstance(test, ast.Attribute) else getattr(test, "id", "")
    return name == "TYPE_CHECKING"


def _is_empty(body):
    import ast

    return all(isinstance(b, ast.Expr) and (isinstance(b.value, ast.Constant)) for b in body)


def statements(text, name, skipped):
    """First and last line of each statement that Python can run."""
    import ast

    tree = ast.parse(text)
    lines = text.splitlines()
    with_code = set(_starts(compile(text, name, "exec", dont_inherit=True)))
    out = []

    def is_skipped(node, last):
        return any(s.search(lines[n - 1]) for s in skipped for n in range(node.lineno, min(last, len(lines)) + 1))

    def visit(body):
        for b in body:
            inner = [getattr(b, f) for f in ("body", "orelse", "finalbody") if isinstance(getattr(b, f, None), list)]
            inner += [h.body for h in getattr(b, "handlers", [])] + [c.body for c in getattr(b, "cases", [])]
            inner = [i for i in inner if i]
            first = min([b.lineno] + [d.lineno for d in getattr(b, "decorator_list", [])])
            last = max(first, min(i[0].lineno for i in inner) - 1) if inner else b.end_lineno
            if isinstance(b, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)) and b.body:
                last = max(b.lineno, min([b.body[0].lineno] + [d.lineno for d in getattr(b.body[0], "decorator_list", [])]) - 1)
            if is_skipped(b, last):
                continue
            is_text = isinstance(b, ast.Expr) and isinstance(b.value, ast.Constant)
            if not is_text and any(n in with_code for n in range(first, last + 1)):
                out.append((first, last))
            if isinstance(b, ast.If) and _is_for_types(b.test):
                visit(b.orelse)
                continue
            if isinstance(b, (ast.FunctionDef, ast.AsyncFunctionDef)) and _is_empty(b.body):
                continue
            for i in inner:
                visit(i)

    visit(tree.body)
    return out


def report():
    """`{out, files, skipped}` on stdin: what ran of these files."""
    import re

    asked = json.load(sys.stdin)
    ran = {}
    for name in os.listdir(asked["out"]):
        if name.endswith(".json"):
            with open(os.path.join(asked["out"], name), encoding="utf-8") as f:
                for path, lines in json.load(f).items():
                    ran.setdefault(os.path.normcase(os.path.normpath(path)), set()).update(lines)
    skipped = [re.compile(s) for s in asked["skipped"]]
    out = []
    for path in asked["files"]:
        try:
            with open(path, "rb") as f:
                data = f.read()
            import io
            import tokenize

            text = data.decode(tokenize.detect_encoding(io.BytesIO(data).readline)[0]).replace("\r\n", "\n")
            all_of_it = statements(text, path, skipped)
        except (SyntaxError, ValueError, OSError):
            continue
        key = os.path.normcase(os.path.normpath(path))
        lines = ran.get(key, set())
        out.append({"file": path, "loaded": key in ran, "statements": [[a, b, any(n in lines for n in range(a, b + 1))] for a, b in all_of_it]})
    json.dump(out, sys.stdout)


if __name__ == "__main__":
    report()

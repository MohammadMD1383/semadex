"""Puts debugpy into a program that runs already: `semadex_attach.py PID FOLDER PORT`, with the token on stdin."""

import os
import subprocess
import sys
import tempfile


def with_lldb(pid, code):
    """Runs a line of Python in the program. A thread that waits runs it at once, one that runs Python does so when it can."""
    text = "".join("\\%03o" % b for b in code.encode())
    default = -2 if sys.platform == "darwin" else 0
    run = (
        '{ char *c = (char *)strdup("%s");'
        " if ((int)PyGILState_Check()) (int)Py_AddPendingCall((void *)dlsym((void *)%d, \"PyRun_SimpleString\"), c);"
        " else { int s = (int)PyGILState_Ensure(); (int)PyRun_SimpleString(c); (void)PyGILState_Release(s); } }"
    ) % (text, default)
    lldb = ["lldb", "--batch", "--no-lldbinit", "-p", str(pid)]
    # It counts no failed command as a failure, so what it prints is all there is to go by.
    done = subprocess.run(lldb + ["-o", "expression -l c++ -t 10000000 -- " + run, "-o", "detach"], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    said = done.stdout.decode(errors="replace")
    if "attach failed" in said or "unable to attach" in said:
        sys.exit("Could not attach: " + said)
    print(said)


def main():
    pid, folder, port = int(sys.argv[1]), sys.argv[2], int(sys.argv[3])
    token = sys.stdin.readline().strip()
    ours = os.path.join(os.path.dirname(os.path.abspath(__file__)), "semadex_debug.py")
    call = "attach(%r, %d, %r)" % (folder, port, token)
    # The file is closed to others, as the token has to be.
    handle, path = tempfile.mkstemp(suffix=".py")
    with os.fdopen(handle, "w") as f:
        f.write("import os, runpy\nos.remove(%r)\nrunpy.run_path(%r)[%r]%s\n" % (path, ours, "attach", call[6:]))
    if hasattr(sys, "remote_exec"):
        try:
            sys.remote_exec(pid, path)
            return
        except PermissionError:
            # macOS allows that only to root, but trusts its own debugger.
            if sys.platform != "darwin":
                raise
    if os.environ.get("SEMADEX_ATTACH") == "lldb":
        with_lldb(pid, "exec(open(%r).read(), {})" % path)
        return
    sys.path.append(os.path.join(folder, "debugpy", "_vendored", "pydevd", "pydevd_attach_to_process"))
    sys.path.append(os.path.join(folder, "debugpy", "_vendored", "pydevd"))
    import add_code_to_python_process

    # It takes no quotes.
    name = "bytes(%s).decode()" % (list(path.encode()),)
    code = "exec(compile(open(%s).read(),%s,bytes([101,120,101,99]).decode()),dict())" % (name, name)
    add_code_to_python_process.run_python_code(pid, code, connect_debugger_tracing=True, show_debug_info=0)


main()

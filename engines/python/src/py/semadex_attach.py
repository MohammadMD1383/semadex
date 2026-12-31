"""Puts debugpy into a program that runs already: `semadex_attach.py PID FOLDER PORT`, with the token on stdin."""

import os
import subprocess
import sys
import tempfile
import time

# What makes the main thread look for code that `sys.remote_exec` left, unless it is in code that isn't Python and holds the lock.
WAKE = "{ if (!(int)PyGILState_Check()) { int s = (int)PyGILState_Ensure(); (int)PyErr_CheckSignals(); (void)PyGILState_Release(s); } }"
WAKE_GDB = "print (int)PyGILState_Check() ? 0 : ($s = (int)PyGILState_Ensure(), (int)PyErr_CheckSignals(), (void)PyGILState_Release($s), 1)"


def with_lldb(pid, code):
    """Runs a line of Python in the program. A thread that waits runs it at once, one that runs Python does so when it can."""
    text = "".join("\\%03o" % b for b in code.encode())
    default = -2 if sys.platform == "darwin" else 0
    run = (
        '{ char *c = (char *)strdup("%s");'
        " if ((int)PyGILState_Check()) (int)Py_AddPendingCall((void *)dlsym((void *)%d, \"PyRun_SimpleString\"), c);"
        " else { int s = (int)PyGILState_Ensure(); (int)PyRun_SimpleString(c); (void)PyGILState_Release(s); } }"
    ) % (text, default)
    lldb_runs(pid, run)


def lldb_runs(pid, run):
    # When the time is over, LLDB drops the call wherever it is, with Python's lock held: that would stop the program for good.
    lldb = ["lldb", "--batch", "--no-lldbinit", "-p", str(pid)]
    # It counts no failed command as a failure, so what it prints is all there is to go by.
    done = subprocess.run(lldb + ["-o", "thread select 1", "-o", "expression -l c++ -t 60000000 -- " + run, "-o", "detach"], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    said = done.stdout.decode(errors="replace")
    if "attach failed" in said or "unable to attach" in said:
        sys.exit("Could not attach: " + said)
    print(said)


def wake(pid, path):
    """Python runs the file when the main thread goes on. In a server that may be at the next request, so that a debugger has to help."""

    def is_taken(seconds):
        end = time.monotonic() + seconds
        while os.path.exists(path) and time.monotonic() < end:
            time.sleep(0.02)
        return not os.path.exists(path)

    if is_taken(1):
        return
    by = os.environ.get("SEMADEX_ATTACH")
    if by == "lldb":
        lldb_runs(pid, WAKE)
    elif by == "gdb":
        gdb = ["gdb", "-nx", "-batch", "-iex", "set debuginfod enabled off", "-p", str(pid), "-ex", "thread 1", "-ex", WAKE_GDB]
        subprocess.run(gdb, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if is_taken(30 if by else 4):
        return
    # It still comes to the file later, when nobody listens.
    with open(path, "w", encoding="utf-8") as f:
        f.write("import os\nos.remove(%r)\n" % path)
    if by:
        sys.exit("the main thread of the program is busy in code that isn't Python, and doesn't come back from it")
    sys.exit("the main thread of the program waits, such as for a request, and joining needs it to run; where GDB or LLDB is installed, semadex wakes it")


def main():
    pid, folder, port = int(sys.argv[1]), sys.argv[2], int(sys.argv[3])
    token = sys.stdin.readline().strip()
    ours = os.path.join(os.path.dirname(os.path.abspath(__file__)), "semadex_debug.py")
    call = "attach(%r, %d, %r)" % (folder, port, token)
    # The file is closed to others, as the token has to be.
    handle, path = tempfile.mkstemp(suffix=".py")
    with os.fdopen(handle, "w", encoding="utf-8") as f:
        f.write("import os, runpy\nos.remove(%r)\nrunpy.run_path(%r)[%r]%s\n" % (path, ours, "attach", call[6:]))
    if hasattr(sys, "remote_exec"):
        try:
            sys.remote_exec(pid, path)
        except PermissionError:
            # macOS allows that only to root, but trusts its own debugger.
            if sys.platform != "darwin":
                raise
        else:
            wake(pid, path)
            return
    if os.environ.get("SEMADEX_ATTACH") == "lldb":
        with_lldb(pid, "exec(open(%r, encoding='utf-8').read(), {})" % path)
        return
    sys.path.append(os.path.join(folder, "debugpy", "_vendored", "pydevd", "pydevd_attach_to_process"))
    sys.path.append(os.path.join(folder, "debugpy", "_vendored", "pydevd"))
    import add_code_to_python_process

    # It takes no quotes.
    name = "bytes(%s).decode()" % (list(path.encode()),)
    utf8 = "bytes([117,116,102,45,56]).decode()"
    code = "exec(compile(open(%s,encoding=%s).read(),%s,bytes([101,120,101,99]).decode()),dict())" % (name, utf8, name)
    add_code_to_python_process.run_python_code(pid, code, connect_debugger_tracing=True, show_debug_info=0)


main()

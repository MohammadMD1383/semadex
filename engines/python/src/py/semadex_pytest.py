"""Tells failed tests one by one, in a form that a program can read. Loaded by `semadex run test`."""

import os

import pytest

_failed = []


def _is_own(path):
    return path.startswith(os.getcwd() + os.sep) and "site-packages" not in path


@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_makereport(item, call):
    # Reports carry no lines of their own when tracebacks are turned off.
    outcome = yield
    if call.excinfo is not None:
        for entry in reversed(call.excinfo.traceback):
            path = os.path.abspath(str(entry.path))
            if _is_own(path):
                outcome.get_result().semadex_place = [os.path.relpath(path), entry.lineno + 1]
                break


def _place(report):
    """The last line of the project's own code that the traceback goes through."""
    known = getattr(report, "semadex_place", None)
    if known:
        return tuple(known)
    longrepr = report.longrepr
    entries = []
    for chain in getattr(longrepr, "chain", None) or []:
        entries = getattr(chain[0], "reprentries", [])
    if not entries:
        entries = getattr(getattr(longrepr, "reprtraceback", None), "reprentries", [])
    for entry in reversed(entries):
        at = getattr(entry, "reprfileloc", None)
        if at is None:
            continue
        path = os.path.abspath(at.path)
        if _is_own(path):
            return os.path.relpath(path), at.lineno
    path, line, _ = report.location if getattr(report, "location", None) else (report.nodeid, 0, "")
    return path, (line or 0) + 1


def _message(report):
    crash = getattr(report.longrepr, "reprcrash", None)
    text = crash.message if crash is not None else str(report.longrepr)
    return text.strip() or "failed"


def pytest_runtest_logreport(report):
    if report.failed:
        when = "" if report.when == "call" else " (%s)" % report.when
        _failed.append((_place(report), report.nodeid + when, _message(report)))


def pytest_collectreport(report):
    if report.failed:
        text = str(report.longrepr)
        lines = [line[1:].strip() for line in text.splitlines() if line.startswith("E ")]
        _failed.append((_place(report), "collecting " + report.nodeid, "\n".join(lines) or text))


def pytest_unconfigure(config):
    if hasattr(config, "workerinput"):
        return
    for (path, line), name, message in _failed:
        first, _, rest = message.partition("\n")
        print("\n@%s:%s: error: %s: %s" % (path, line, name, first))
        for text in rest.splitlines()[:12]:
            if text.strip():
                print("  " + text)

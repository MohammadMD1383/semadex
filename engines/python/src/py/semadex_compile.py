"""Compiles every file that is given on standard input, one per line, without writing anything."""

import sys
import warnings

bad = 0
for name in sys.stdin.read().split("\0"):
    if not name:
        continue
    try:
        with open(name, "rb") as f:
            source = f.read()
        with warnings.catch_warnings(record=True) as found:
            warnings.simplefilter("always")
            compile(source, name, "exec", dont_inherit=True)
        for w in found:
            print("@%s:%s: warning: %s" % (name, w.lineno, w.message))
    except SyntaxError as e:
        bad += 1
        print("@%s:%s: error: %s" % (name, e.lineno or 1, e.msg))
    except ValueError as e:
        bad += 1
        print("@%s:1: error: %s" % (name, e))
    except OSError:
        pass
sys.exit(1 if bad else 0)

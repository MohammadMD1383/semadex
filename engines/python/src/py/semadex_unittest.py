"""Runs the tests of `unittest` and tells failed ones in a form that a program can read."""

import os
import sys
import traceback
import unittest


def _own(path):
    path = os.path.abspath(path)
    return path.startswith(os.getcwd() + os.sep) and "site-packages" not in path


class Result(unittest.TextTestResult):
    def _tell(self, test, err):
        kind, value, tb = err
        at = [f for f in traceback.extract_tb(tb) if _own(f.filename)]
        path, line = (os.path.relpath(at[-1].filename), at[-1].lineno) if at else (test.id(), 1)
        lines = "".join(traceback.format_exception_only(kind, value)).strip().splitlines()
        self.told = getattr(self, "told", [])
        self.told.append(("\n@%s:%s: error: %s: %s" % (path, line, test.id(), lines[0] if lines else kind.__name__), lines[1:13]))

    def addFailure(self, test, err):
        super().addFailure(test, err)
        self._tell(test, err)

    def addError(self, test, err):
        super().addError(test, err)
        self._tell(test, err)

    def addSubTest(self, test, subtest, err):
        super().addSubTest(test, subtest, err)
        if err is not None:
            self._tell(subtest, err)


class Runner(unittest.TextTestRunner):
    resultclass = Result

    def run(self, test):
        result = super().run(test)
        for first, rest in getattr(result, "told", []):
            print(first)
            for text in rest:
                if text.strip():
                    print("  " + text)
        return result


if __name__ == "__main__":
    sys.path.insert(0, os.getcwd())
    unittest.main(module=None, testRunner=Runner)

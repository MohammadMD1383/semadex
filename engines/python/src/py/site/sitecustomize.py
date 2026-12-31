"""Starts what coverage, profiles and debugging need, in every Python that a run starts."""

import os
import sys


def _start():
    here = os.path.normcase(os.path.dirname(os.path.abspath(__file__)))
    sys.path[:] = [p for p in sys.path if os.path.normcase(os.path.abspath(p or ".")) != here]
    # The project or its environment can have one of its own.
    own = sys.modules.pop("sitecustomize")
    try:
        import sitecustomize  # noqa: F401
    except ImportError:
        sys.modules["sitecustomize"] = own
    sys.path.append(os.path.dirname(here))
    try:
        if os.environ.get("SEMADEX_COVERAGE"):
            import semadex_coverage

            semadex_coverage.start(os.environ["SEMADEX_COVERAGE"], os.environ["SEMADEX_ROOT"])
        if os.environ.get("SEMADEX_DEBUG"):
            import semadex_debug

            semadex_debug.start(int(os.environ["SEMADEX_DEBUG"]))
        if os.environ.get("SEMADEX_PROFILE"):
            import semadex_profile

            semadex_profile.start(os.environ["SEMADEX_PROFILE"])
    finally:
        sys.path.remove(os.path.dirname(here))


_start()

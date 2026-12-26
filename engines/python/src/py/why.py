import re
import sys
from importlib.metadata import distributions


def plain(name):
    return re.sub(r"[-_.]+", "-", name).lower()


wanted = plain(sys.argv[1])
needs = {}
versions = {}
for d in distributions():
    name = plain(d.metadata["Name"] or "")
    versions[name] = d.version
    for r in d.requires or []:
        if "extra ==" in r:
            continue
        found = re.match(r"\s*([A-Za-z0-9._-]+)\s*(?:\[[^\]]*\])?\s*([^;]*)", r)
        if found:
            needs.setdefault(plain(found.group(1)), []).append((name, found.group(2).strip()))
if wanted not in versions:
    print("%s is not installed" % wanted)
    sys.exit(1)


def show(name, depth, above):
    for user, version in sorted(needs.get(name, [])):
        print("%s%s %s needs %s" % ("  " * depth, user, versions.get(user, ""), version or "any version"))
        if user not in above:
            show(user, depth + 1, above | {user})


print("%s %s" % (wanted, versions[wanted]))
show(wanted, 1, {wanted})
if not needs.get(wanted):
    print("  no installed package needs it, so the project itself does or nothing")

#!/usr/bin/env python3
"""Compares `semadex check` with the compiler of the language on code with random mistakes in it.

    scripts/compare-check.py java
    scripts/compare-check.py kotlin --seed 2 --per-file 5

Takes a fixed version of a well-known project, plants mistakes in it, such as a wrong type, a missing argument or
a deleted line, and lets both look at it. Prints how many of the lines with an error in the compiler's eyes
`check` reports, which lines only `check` reports, and what is missed, by kind. The same seed plants the same
mistakes. Needs semadex with its plugin for Java and Kotlin, a JDK, git and curl. Everything goes to
~/.cache/semadex-compare.
"""

import argparse
import collections
import json
import os
import random
import re
import shutil
import subprocess
import sys
from pathlib import Path

HOME = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "semadex-compare"
MAVEN = "https://repo1.maven.org/maven2"
KOTLIN = "2.4.20"

KOTLIN_COMPILER = [
    f"org.jetbrains.kotlin:kotlin-compiler-embeddable:{KOTLIN}",
    f"org.jetbrains.kotlin:kotlin-stdlib:{KOTLIN}",
    f"org.jetbrains.kotlin:kotlin-script-runtime:{KOTLIN}",
    f"org.jetbrains.kotlin:kotlin-reflect:{KOTLIN}",
    f"org.jetbrains.kotlin:kotlin-daemon-embeddable:{KOTLIN}",
    "org.jetbrains.kotlinx:kotlinx-coroutines-core-jvm:1.10.2",
    "org.jetbrains:annotations:23.0.0",
]
EXPOSED_LIBRARIES = [
    f"org.jetbrains.kotlin:kotlin-stdlib:{KOTLIN}",
    f"org.jetbrains.kotlin:kotlin-reflect:{KOTLIN}",
    "org.jetbrains.kotlinx:kotlinx-coroutines-core-jvm:1.10.2",
    "org.jetbrains.kotlinx:kotlinx-datetime-jvm:0.7.1",
    "org.slf4j:slf4j-api:2.0.17",
    "org.jetbrains:annotations:23.0.0",
]


def run(*command, **options):
    return subprocess.run(command, text=True, capture_output=True, **options)


def must(*command, **options):
    r = run(*command, **options)
    if r.returncode != 0:
        sys.exit(f"{command[0]} failed:\n{r.stderr[-2000:]}")
    return r.stdout


def jar(coordinates):
    group, name, version = coordinates.split(":")
    file = HOME / "jars" / f"{name}-{version}.jar"
    if not file.exists():
        file.parent.mkdir(parents=True, exist_ok=True)
        part = file.with_suffix(".part")
        must("curl", "-fsSL", "--retry", "6", "-o", str(part), f"{MAVEN}/{group.replace('.', '/')}/{name}/{version}/{file.name}")
        part.rename(file)
    return str(file)


class Java:
    ending = ".java"
    repository, tag = "https://github.com/apache/commons-lang", "rel/commons-lang-3.20.0"
    sources = "src/main/java"
    skipped = ("module-info.java", "package-info.java")
    # Of these the parser alone decides, and what follows in the file is worth nothing.
    syntax = r"expected$|expected but|illegal start|reached end|not a statement|without '|orphaned|class, interface"

    def prepare(self, checkout, project):
        shutil.copytree(checkout / self.sources, project / self.sources)
        (project / self.sources / "module-info.java").unlink(missing_ok=True)
        shutil.copy(checkout / "pom.xml", project)

    def compile(self, project, files):
        # The flow policy makes javac look for all kinds of errors in spite of the first ones.
        flags = ["-proc:none", "-XDshould-stop.ifError=FLOW", "-Xmaxerrs", "100000", "-d", str(HOME / "classes")]
        r = run("javac", *flags, *map(str, files))
        return re.findall(r"^(\S+?\.java):(\d+): error: (.*)$", r.stderr, re.M)


class Kotlin:
    ending = ".kt"
    repository, tag = "https://github.com/JetBrains/Exposed", "1.0.0"
    sources = "exposed-core/src/main/kotlin"
    skipped = ()
    syntax = r"syntax error"

    def prepare(self, checkout, project):
        shutil.copytree(checkout / self.sources, project / self.sources)
        libraries = [{"coordinates": c, "jar": jar(c), "sources": None} for c in EXPOSED_LIBRARIES]
        java = re.search(r"java\.home = (.*)", run("java", "-XshowSettings:properties", "-version").stderr)[1].strip()
        main = {
            "name": "main",
            "sourceDirectories": [str(project / self.sources)],
            "moduleDependencies": [],
            "libraries": libraries,
        }
        module = {"path": ":", "directory": str(project), "buildDirectory": str(project / "build"), "sourceSets": [main]}
        model = {"version": 1, "jdk": {"home": java, "release": None}, "modules": [module]}
        (project / ".kotlin-analyzer").mkdir()
        (project / ".kotlin-analyzer/project.json").write_text(json.dumps(model))

    def compile(self, project, files):
        path = os.pathsep.join(map(jar, EXPOSED_LIBRARIES))
        opt_in = ["-opt-in=kotlin.time.ExperimentalTime", "-opt-in=kotlin.uuid.ExperimentalUuidApi"]
        flags = ["-no-stdlib", "-no-reflect", "-nowarn", *opt_in, "-d", str(HOME / "classes"), "-cp", path]
        compiler = ["java", "-Xmx2g", "-cp", os.pathsep.join(map(jar, KOTLIN_COMPILER)), "org.jetbrains.kotlin.cli.jvm.K2JVMCompiler"]
        r = run(*compiler, *flags, *map(str, files), cwd=project)
        found = re.findall(r"^(\S+?\.kt):(\d+):\d+: error: (.*)$", r.stderr, re.M)
        return [(str(project / f), line, text) for f, line, text in found]


# The mistakes. Each takes a line and gives another one, or None if it has nothing to change there.


def is_text(line):
    return line.lstrip().startswith(("*", "//", "/*", "import ", "package "))


def replace(pattern, by, but=r"$^"):
    """One match of the pattern, outside of strings."""

    def change(line):
        if is_text(line) or re.search(but, line):
            return None
        found = [m for m in re.finditer(pattern, line) if line[: m.start()].count('"') % 2 == 0]
        if not found:
            return None
        m = random.choice(found)
        return line[: m.start()] + m.expand(by) + line[m.end() :]

    return change


def value(new):
    """Another value for an argument, or for what is assigned."""
    declares = r"^\s*(public|private|protected|static|@)|\b(fun|class|for|when)\b|->|\bval \(|[{:]$"
    return replace(r"(?<=[(,] )[\w.]+(?=[,)])|(?<=\()[\w.]+(?=[,)])|(?<= = )[\w.]+(?=;?$)", new, declares)


def drop_argument(line):
    if is_text(line) or re.search(r"^\s*(public|private|protected|static|@)|\b(fun|class|for)\b|^\s*[\w.]+,?$", line):
        return None
    found = [m for m in re.finditer(r"(?<=[(,]) ?[\w.]+(, )?(?=[\w.]*[),])", line) if "(" in line[: m.start() + 1]]
    if not found:
        return None
    m = random.choice(found)
    return line[: m.start()] + line[m.end() :]


def delete_line(line):
    whole = r"\s+(final )?[\w<>\[\], ?.]+ = .*;$|\s+(val|var) \w+ = .*[\w)]$|\s+(return|throw|break)\b.*;$|import .*"
    even = all(line.count(a) == line.count(b) for a, b in ("()", "{}"))
    return "" if re.match(whole, line) and even else None


def other_member(names):
    def change(line):
        found = [] if is_text(line) or '"' in line else list(re.finditer(r"(?<=\.)[a-z]\w+", line))
        if not found:
            return None
        m = random.choice(found)
        return line[: m.start()] + random.choice(names) + line[m.end() :]

    return change


BOTH = {
    "an argument less": drop_argument,
    "a string for a value": value('"zz"'),
    "a number for a value": value("7"),
    "null for a value": value("null"),
    "arguments swapped": replace(r"\((\w+), (\w+)\)", r"(\2, \1)"),
    "a line less": delete_line,
}
TYPE = r"(String|int|boolean|long|char|double|Object|Class<\?>|T|CharSequence)(\[\])?"
MISTAKES = {
    "java": {
        "another result type": replace(rf"(?<= ){TYPE}(?= \w+\(.*\{{$)", "byte"),
        "no result": replace(rf"(?<= ){TYPE}(?= \w+\(.*\{{$)", "void"),
        "another type of a variable": replace(rf"\b{TYPE}(?= \w+( =|,|\)|;))", "float"),
        "another type argument": replace(r"<(\w+)>(?= \w+ =)", "<Byte>"),
        "a cast less": replace(r"\((\w+|T\[\])\) (?=\w)", ""),
        "a final variable": replace(r"^(\s+)(?=(int|String|boolean|long|char) \w+ =)", r"\1final "),
        "static less": replace(r"\bstatic (?=[\w<])", ""),
        "static more": replace(r"^(    (public|private|protected) )(?!static|class|final|abstract|interface|enum)", r"\1static "),
        "private": replace(r"^(    )public (?!class|interface)", r"\1private "),
        "abstract": replace(r"^(    public )(?!static|final|abstract)", r"\1abstract "),
        "throws less": replace(r" throws [\w, ]+(?= \{)", ""),
        "implements less": replace(r" implements [\w<>, ]+(?= \{)", ""),
        "another operator": replace(r" (<|>|<=|>=|\+|-) ", " && "),
        "new less": replace(r"\bnew (?=\w+\()", ""),
    },
    "kotlin": {
        "a call that is not safe": replace(r"\?\.", "."),
        "no value for null": replace(r' \?: [\w."]*$', ""),
        "!! less": replace(r"!!", ""),
        "return less": replace(r"\breturn (?=\w)", ""),
        "another type": replace(r": (String|Int|Boolean|Long)\b(?=\??( =|,|\)))", ": Double"),
        "another result type": replace(r"(?<=\)): \w+(\?)?(?= [={])", ": Byte"),
        "override less": replace(r"\boverride ", ""),
        "val": replace(r"\bvar (?=\w)", "val "),
        "private": replace(r"^(\s+)fun ", r"\1private fun "),
        "else less": replace(r'^\s+else -> .*[\w)"]$', ""),
    },
}


def plant(files, kinds, per_file):
    """Changes `per_file` lines of each file. Gives what was planted, by file and line."""
    planted = {}
    for file in files:
        lines = file.read_text(encoding="utf-8").split("\n")
        # Of a small file nothing would be left.
        for kind in random.sample(sorted(kinds), min(per_file, len(kinds), len(lines) // 20)):
            for i in random.sample(range(len(lines)), len(lines)):
                new = kinds[kind](lines[i])
                if new is not None and new != lines[i] and (str(file), i + 1) not in planted:
                    planted[str(file), i + 1] = kind
                    lines[i] = new
                    break
        file.write_text("\n".join(lines), encoding="utf-8")
    return planted


def checked(project, ending):
    r = run("semadex", "check", "--all", "--limit", "0", cwd=project)
    if r.returncode > 1:
        sys.exit(f"semadex check failed:\n{r.stdout[-1000:]}{r.stderr[-1000:]}")
    found = re.findall(rf"^(\S+?{re.escape(ending)}):(\d+):\d+: error: (.*)$", r.stdout, re.M)
    return [(str(project / f), line, text) for f, line, text in found]


def by_line(errors):
    lines = {}
    for file, line, text in errors:
        lines.setdefault((file, int(line)), text)
    return lines


def statement(file, n):
    """The lines of `return when (x) {` and what is indented below it. The compiler can show an error at the
    first where `check` shows it at the branch."""
    lines = Path(file).read_text(encoding="utf-8").split("\n")
    # An annotation is about the declaration below it.
    if lines[n - 1].lstrip().startswith("@"):
        return range(n, n + 2)
    if not re.search(r"\b(return|if|when|try|switch)\b", lines[n - 1]):
        return range(n, n + 1)
    depth = len(lines[n - 1]) - len(lines[n - 1].lstrip())
    end = n
    while end < len(lines) and (not lines[end].strip() or len(lines[end]) - len(lines[end].lstrip()) > depth or lines[end].lstrip().startswith("}")):
        end += 1
        if lines[end - 1].startswith(" " * depth + "}") and not lines[end - 1].rstrip().endswith("{"):
            break
    return range(n, end + 1)


def main():
    options = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    options.add_argument("language", choices=sorted(MISTAKES))
    options.add_argument("--seed", type=int, default=1)
    options.add_argument("--per-file", type=int, default=5, help="mistakes in each file (default: 5)")
    options.add_argument("--examples", type=int, default=2, help="lines to show for each kind (default: 2)")
    o = options.parse_args()
    random.seed(o.seed)
    language = {"java": Java, "kotlin": Kotlin}[o.language]()

    checkout = HOME / f"{o.language}-{language.tag.replace('/', '-')}"
    if not checkout.exists():
        must("git", "clone", "-q", "--depth", "1", "--branch", language.tag, language.repository, str(checkout))
    project = HOME / f"{o.language}-planted"
    if project.exists():
        run("semadex", "stop", cwd=project)
        shutil.rmtree(project)
    project.mkdir(parents=True)
    language.prepare(checkout, project)
    files = sorted(f for f in project.rglob("*" + language.ending) if f.name not in language.skipped)

    # Without mistakes there must be nothing, or the comparison says little.
    for who, errors in (("the compiler", language.compile(project, files)), ("check", checked(project, language.ending))):
        if errors:
            shown = "\n".join(f"{f}:{n}: {t}" for f, n, t in errors[:5])
            sys.exit(f"{who} finds {len(errors)} errors in {language.tag} as it is:\n{shown}")

    names = [m for f in files for m in re.findall(r"(?<=\.)[a-z]\w+(?=\()", f.read_text(encoding="utf-8"))]
    planted = plant(files, {**BOTH, **MISTAKES[o.language], "another member": other_member(names)}, o.per_file)
    ours, theirs = by_line(checked(project, language.ending)), by_line(language.compile(project, files))
    run("semadex", "stop", cwd=project)

    broken = {file for (file, _), text in theirs.items() if re.search(language.syntax, text)}
    broken |= {file for (file, _), text in ours.items() if "[syntax" in text}
    ours = {k: v for k, v in ours.items() if k[0] not in broken}
    theirs = {k: v for k, v in theirs.items() if k[0] not in broken}
    both = {k for k in theirs if any((k[0], n) in ours for n in statement(*k))}
    where_planted = [k for k in planted if k in theirs]
    seen = [k for k in where_planted if k in both]

    def share(part, whole):
        return f"{part} of {whole} ({100 * part // max(whole, 1)}%)"

    def show(lines, texts):
        for file, n in lines:
            code = Path(file).read_text(encoding="utf-8").split("\n")[n - 1].strip()
            print(f"    {Path(file).relative_to(project / language.sources)}:{n}  {code[:110]}\n      {texts[file, n][:150]}")

    print(f"{language.repository} {language.tag}, seed {o.seed}: {len(planted)} mistakes in {len(files)} files")
    print(f"lines with an error for the compiler that check reports too: {share(len(both), len(theirs))}")
    print(f"the same for the lines with a mistake: {share(len(seen), len(where_planted))}")
    if broken:
        print(f"left out: {len(broken)} files that can't be parsed any more")

    kinds = collections.defaultdict(list)
    for k in sorted(theirs.keys() - both):
        kinds[re.sub(r"'[^']*'|\b[A-Z]\w*(<.*?>)?|\w+\(.*?\)", "_", theirs[k])[:60]].append(k)
    print("\nmissed, by the compiler's message:")
    for kind, lines in sorted(kinds.items(), key=lambda x: -len(x[1])):
        print(f"  {len(lines)}  {kind}")
        show(lines[: o.examples], theirs)
    print("\nonly check reports, nearly always the compiler's error on another line of the same statement:")
    answered = {(k[0], n) for k in both for n in statement(*k)}
    show(sorted(ours.keys() - answered), ours)


if __name__ == "__main__":
    main()

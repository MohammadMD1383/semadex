#!/usr/bin/env python3
"""Builds the website into a folder: site/build.py path/to/semadex OUT

The text of most pages is the README and docs/plugins.md, and the commands come from the program's own help, so
neither has to be written twice. Fails on a link that leads nowhere and on a README heading that is gone.
Needs `pip install markdown-it-py==4.4.0`.
"""
import html
import json
import re
import shutil
import subprocess
import sys
from pathlib import Path

from markdown_it import MarkdownIt

URL = "https://mohammadmd1383.github.io/semadex/"
REPO = "https://github.com/MohammadMD1383/semadex"
# The content of the tags with which search engines check who owns the site. Files they ask for go into site/static.
GOOGLE = "JeZ3iyoZm6JIGL20j2rtHYUq0rA6eSWtGVtq-AqjL-E"
BING = ""

root = Path(__file__).resolve().parent.parent
readme = (root / "README.md").read_text()
version = re.search(r'^version = "(.*)"', (root / "Cargo.toml").read_text(), re.M)[1]
released = "No release has been" not in re.sub(r"\s+", " ", readme)

# path: name, title, description, first paragraph, README headings; for a language also its examples and home page line
LANGUAGES = {
    "java-kotlin": (
        "Java and Kotlin",
        "Java and Kotlin code intelligence for AI agents",
        "Give AI agents Java and Kotlin definitions, usages, compile checks, refactorings, library questions and a debugger, over MCP or the command line.",
        "Java and Kotlin see each other: usages, renames and checks cross from one to the other. Works with Gradle and Maven projects.",
        ["Java and Kotlin libraries", "Known gaps in Java and Kotlin"],
        ["plugin install jvm", "refs 'StringUtils#isBlank'", "check --changed", "debug start -- ./gradlew test --tests CartTest"],
        "Both in one project, questions about any library or jar, and debugging of Gradle and Maven tests",
    ),
    "javascript-typescript": (
        "JavaScript and TypeScript",
        "TypeScript and JavaScript code intelligence for AI agents",
        "Give AI agents TypeScript and JavaScript types, usages, checks, refactorings, unused code, affected tests and a debugger, without a Node.js language server.",
        "A native engine, with no language server on Node.js. Works for Node.js, Deno, Bun and code that runs in the browser.",
        ["JavaScript and TypeScript projects", "Known gaps in JavaScript and TypeScript"],
        ["plugin install js", "check --changed", "run affected-tests", "rename src/cart.ts src/shop/cart.ts --apply"],
        "Unused exports, affected tests, import cycles, and debugging in Node.js, Deno, Bun and Chrome",
    ),
    "php": (
        "PHP",
        "PHP code intelligence for AI agents",
        "Give AI agents PHP definitions, usages, error checks, refactorings, Composer tasks and Xdebug debugging, over MCP or the command line.",
        None,
        ["PHP"],
        ["plugin install php", "check --changed", "run coverage --since main", "rename 'User#key' keyName --apply"],
        "PHP 7.4 to 8.6, moves that keep namespaces right, coverage, profiling and Xdebug",
    ),
    "go": (
        "Go",
        "Go code intelligence for AI agents",
        "Give AI agents Go type checks, usages, refactorings, nil and leak analysis, affected tests and a debugger, over MCP or the command line.",
        None,
        ["Go"],
        ["plugin install go", "check --all", "run affected-tests", "run nil"],
        "Checks across systems and build tags, templates, nil values, unclosed files and connections",
    ),
    "rust": (
        "Rust",
        "Rust code intelligence for AI agents",
        "Give AI agents Rust compiler checks, usages, refactorings, structural search, coverage, profiling and a debugger, over MCP or the command line.",
        None,
        ["Rust"],
        ["plugin install rust", "check --changed", "run find '$a.unwrap()'", "run unused"],
        "<code>cargo check</code> with fixes, <code>Cargo.toml</code> support, search by code shape, profiling and coverage",
    ),
    "python": (
        "Python",
        "Python code intelligence for AI agents",
        "Give AI agents Python definitions, usages, error and type checks, Ruff's rules and fixes, refactorings, affected tests, coverage and a debugger, over MCP or the command line.",
        None,
        ["Python"],
        ["plugin install python", "check --changed", "refs 'Cart#total'", "debug start -- pytest -k total"],
        "Checks that keep certain errors apart from type hints, Ruff inside, and the project's own environment, tests and type checker",
    ),
}
PAGES = {
    "install": (
        "Install",
        "Install semadex and connect it to your agent",
        "Install semadex and connect it to Claude Code, Codex, Cursor, GitHub Copilot, Windsurf and other AI agents as an MCP server with a skill.",
        "Put the program on your machine, add the languages you use, and connect your agent.",
        ["Install", "Build", "MCP", "Skill for agents", "How it works"],
    ),
    "debugging": (
        "Debugging",
        "A debugger for AI agents",
        "How AI agents debug Java, Kotlin, JavaScript, TypeScript, PHP, Go, Rust and Python with semadex: breakpoints, steps and values from the command line or MCP.",
        "An agent can stop in a running program and look at its values instead of adding print statements.",
        ["Debugging"],
    ),
}
COMMANDS = {
    "Find and read": "search outline def typedef impl refs doc body complete signature expand callers callees supers subs",
    "Check": "check verify",
    "Change": "fixes rename format imports",
    "Run and debug": "tasks run debug",
    "Set up": "plugin setup skill mcp status stop",
}
NAV = [("install/", "Install"), ("commands/", "Commands"), ("debugging/", "Debugging"), ("plugins/", "Plugins")]

md = MarkdownIt("commonmark", {"typographer": False}).enable("table")


def section(heading):
    found = re.search(rf"^## {re.escape(heading)}\n(.*?)(?=^## |\Z)", readme, re.M | re.S)
    if not found:
        sys.exit(f"README.md has no heading `{heading}`; correct site/build.py")
    return found[1]


def slug(text):
    return re.sub(r"[^a-z0-9]+", "-", re.sub(r"<[^>]+>|&\w+;", "", text).lower()).strip("-")


# Where a heading of the README is on the site.
places = {slug(h): f"{p}/" if len(page[4]) == 1 else f"{p}/#{slug(h)}"
          for p, page in {**LANGUAGES, **PAGES}.items() for h in page[4]}


def link(match):
    to = match[1]
    if re.match(r"[a-z]+:", to):
        return match[0]
    path, _, anchor = to.partition("#")
    path = path.removeprefix("../")
    if not path and anchor in places:
        to = "../" + places[anchor]
    elif path == "docs/plugins.md":
        to = "../plugins/" + (f"#{anchor}" if anchor else "")
    elif path:
        if not (root / path).exists():
            sys.exit(f"a link leads to {path}, which does not exist")
        to = f"{REPO}/blob/main/{to.removeprefix('../')}"
    return f'href="{to}"'


def render(text):
    out = md.render(text)
    out = re.sub(r'href="([^"]*)"', link, out)
    out = re.sub(r"<(h[23])>(.*?)</\1>", lambda m: f'<{m[1]} id="{slug(m[2])}">{m[2]}</{m[1]}>', out)
    return out.replace("<table>", '<div class="wide"><table>').replace("</table>", "</table></div>")


def nav(up, here=""):
    links = "".join(
        f'<a href="{up}{to}"{" aria-current=page" if to == here else ""}>{name}</a>' for to, name in NAV)
    return (f'<nav aria-label="Main"><a class="name" href="{up or "./"}"><img src="{up}icon.svg" alt="" width="24" height="24">'
            f'semadex</a>{links}<a href="{REPO}">GitHub</a></nav>')


def page(path, title, description, body, data=None):
    up = "../" if path else ""
    e = html.escape
    tags = "".join(f'<meta name="{n}" content="{e(v)}">\n'
                   for n, v in (("google-site-verification", GOOGLE), ("msvalidate.01", BING)) if v)
    if data:
        tags += f'<script type="application/ld+json">{json.dumps(data)}</script>\n'
    languages = "".join(f'<a href="{up}{p}/">{l[0]}</a>' for p, l in LANGUAGES.items())
    text = f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{e(title)}</title>
<meta name="description" content="{e(description)}">
<link rel="canonical" href="{URL}{path}">
<link rel="icon" href="{up}icon.svg" type="image/svg+xml">
<link rel="stylesheet" href="{up}style.css">
<meta property="og:type" content="website">
<meta property="og:site_name" content="semadex">
<meta property="og:title" content="{e(title)}">
<meta property="og:description" content="{e(description)}">
<meta property="og:url" content="{URL}{path}">
<meta property="og:image" content="{URL}card.png">
<meta name="twitter:card" content="summary_large_image">
{tags}</head>
<body>
{body}
<footer><span>semadex {version}, Apache 2.0</span>{languages}<a href="{up}llms.txt">llms.txt</a></footer>
</body>
</html>
"""
    (out / path).mkdir(parents=True, exist_ok=True)
    (out / path / "index.html").write_text(text)
    pages.append((path, title, description))


def doc(path, heading, title, description, lead, content):
    toc = "".join(f'<a href="#{i}">{re.sub(r"<[^>]+>", "", t)}</a>'
                  for i, t in re.findall(r'<h2 id="([^"]+)">(.*?)</h2>', content))
    aside = f'<aside class="toc" aria-label="On this page">{toc}</aside>' if toc else ""
    lead = f'<p class="lead">{lead}</p>' if lead else ""
    page(path, f"{title} | semadex", description,
         f'<header class="inner">{nav("../", path)}</header>\n<div class="band doc"><main>\n<h1>{heading}</h1>\n{lead}\n{content}</main>{aside}</div>')


def sections(headings):
    if len(headings) == 1:
        return render(section(headings[0]))
    return "".join(render(f"## {h}\n{section(h)}") for h in headings)


def helps(*args):
    return subprocess.run([program, *args], check=True, capture_output=True, text=True).stdout


def listed(text, heading):
    """Rows of a part of the short help: the left column and its explanation."""
    part = re.search(rf"^{heading}:\n(.*?)(?:\n\n|\Z)", text, re.M | re.S)
    return re.findall(r"^  +(\S.*?)(?:  +(.*))?$", part[1], re.M) if part else []


def command(name, words):
    short, long = helps(*words, "-h"), helps(*words, "--help")
    e = html.escape
    usage = re.search(r"^Usage: (.*)$", short, re.M)[1].replace(" [OPTIONS]", "")
    about = "".join(f"<p>{e(' '.join(p.split()))}</p>" for p in long.split("Usage:")[0].strip().split("\n\n"))
    about = re.sub(r"`([^`]+)`", r"<code>\1</code>", about)
    options = [(o, t) for o, t in listed(short, "Arguments") + listed(short, "Options") if t and o not in common]
    rows = "".join(f"<dt><code>{e(o)}</code></dt><dd>{e(t)}</dd>" for o, t in options)
    text = f'<h3 id="{slug(name)}"><code>{e(usage)}</code></h3>{about}' + (f"<dl>{rows}</dl>" if rows else "")
    return text + "".join(command(f"{name} {sub}", [*words, sub])
                          for sub, _ in listed(short, "Commands") if sub != "help")


def commands():
    text = helps("-h")
    names = [n for n, _ in listed(text, "Commands") if n != "help"]
    groups = {title: names_.split() for title, names_ in COMMANDS.items()}
    known = sum(groups.values(), [])
    if gone := set(known) - set(names):
        sys.exit(f"semadex has no command {', '.join(gone)}; correct site/build.py")
    if new := [n for n in names if n not in known]:
        groups["More"] = new
    body = "".join(f'<h2 id="{slug(t)}">{t}</h2>' + "".join(command(n, [n]) for n in ns) for t, ns in groups.items())
    rows = "".join(f"<dt><code>{html.escape(o)}</code></dt><dd>{html.escape(t)}</dd>" for o, t in listed(text, "Options"))
    return body + f'<h2 id="for-all-commands">Options of all commands</h2><dl>{rows}</dl>' + render(
        f"## Exit codes\n{section('Exit codes')}")


def check_links():
    ids = {f: set(re.findall(r'\bid="([^"]+)"', f.read_text())) for f in out.rglob("*.html")}
    for file in ids:
        for to in re.findall(r'(?:href|src)="([^"]*)"', file.read_text()):
            if re.match(r"[a-z]+:", to):
                continue
            path, _, anchor = to.partition("#")
            target = (file.parent / path).resolve() if path else file
            if target.is_dir():
                target /= "index.html"
            if not target.is_file() or (anchor and anchor not in ids[target]):
                sys.exit(f"{file.relative_to(out)}: the link {to} leads nowhere")


program, out = str(Path(sys.argv[1]).resolve()), Path(sys.argv[2]).resolve()
if out.exists() and any(out.iterdir()):
    sys.exit(f"{out} is not empty")
shutil.copytree(root / "site/static", out, dirs_exist_ok=True)
pages = []
common = {o for o, _ in listed(helps("-h"), "Options")} - {"-V, --version"}

status = "" if released else (
    '<section class="band soft" style="padding-block:22px"><p style="margin:0"><b>semadex is early.</b> The first version is not '
    'published yet, so for now you <a href="install/#build">build it from source</a>.</p></section>')
rows = "\n".join(f'<tr><td><a href="{p}/">{l[0]}</a></td><td>{l[6]}</td></tr>' for p, l in LANGUAGES.items())
home = (root / "site/home.html").read_text()
for key, value in {"nav": nav(""), "repo": REPO, "status": status, "languages": rows}.items():
    home = home.replace("{" + key + "}", value)
about = ("semadex is an IDE for AI agents: definitions, usages, compile errors, refactorings and debugging for Java, Kotlin, "
         "JavaScript, TypeScript, PHP, Go, Rust and Python, over MCP or CLI.")
page("", "semadex: the IDE for AI agents, over MCP and CLI", about, home, {
    "@context": "https://schema.org", "@type": "SoftwareApplication", "name": "semadex", "description": about, "url": URL,
    "applicationCategory": "DeveloperApplication", "operatingSystem": "Linux, macOS", "softwareVersion": version,
    "license": "https://www.apache.org/licenses/LICENSE-2.0", "sameAs": REPO,
    "offers": {"@type": "Offer", "price": "0", "priceCurrency": "USD"},
})
for path, (name, title, description, lead, headings) in PAGES.items():
    if path == "install" and not released:
        lead += ' <strong>The first version is not published yet, so the download below does not work; <a href="#build">build it</a>.</strong>'
    doc(f"{path}/", title, name if path != "install" else title, description, lead, sections(headings))
for path, (name, title, description, lead, headings, examples, _) in LANGUAGES.items():
    start = "\n".join(f"$ semadex {x}" for x in examples)
    doc(f"{path}/", name, title, description, lead, f"<pre><code>{html.escape(start)}</code></pre>\n" + sections(headings))
doc("commands/", "Commands", "All commands", "Every semadex command with its options: find, read, check, refactor, run and debug code from the command line, with JSON and YAML output.",
    "A place is <code>file:line:name</code>, <code>file:line:column</code>, or a symbol: <code>Type</code>, <code>Type#member</code>, "
    "<code>pkg.Type</code>, <code>file#name</code>. Agents reach the same features through MCP.", commands())
guide = (root / "docs/plugins.md").read_text().split("\n", 1)
doc("plugins/", guide[0].removeprefix("# "), guide[0].removeprefix("# "),
    "How to add a language to semadex: a plugin.toml manifest and a native engine that speaks the Language Server Protocol.", None, render(guide[1]))

items = "".join(f"<url><loc>{URL}{p}</loc></url>\n" for p, _, _ in pages)
(out / "sitemap.xml").write_text(
    f'<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n{items}</urlset>\n')
(out / "llms.txt").write_text(
    f"# semadex\n\n> {about}\n\n" + "".join(f"- [{t}]({URL}{p}): {d}\n" for p, t, d in pages[1:])
    + f"- [Everything in one file]({URL}llms-full.txt)\n- [Source code]({REPO})\n")
(out / "llms-full.txt").write_text(readme + "\n" + "\n".join(guide))
(out / "404.html").write_text(
    f'<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>Not found | semadex</title>'
    f'<meta name="robots" content="noindex"><link rel="stylesheet" href="{URL}style.css"><div class="band"><h1>This page does not exist</h1>'
    f'<p><a href="{URL}">Go to the start page</a></p></div></html>\n')
check_links()
print(f"{len(pages)} pages in {out}")

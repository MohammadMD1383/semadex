//! Talks to the built engine the way the core does.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

struct Engine {
    child: Child,
    to: ChildStdin,
    from: BufReader<ChildStdout>,
    root: PathBuf,
    next: u64,
}

impl Engine {
    /// Starts in a new project with these files.
    fn new(name: &str, files: &[(&str, &str)]) -> Engine {
        Self::with(name, files, &[])
    }

    fn with(name: &str, files: &[(&str, &str)], variables: &[(&str, &str)]) -> Engine {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_dir_all(&root);
        for (path, text) in files {
            let p = root.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_semadex-python"))
            .current_dir(&root)
            .envs(variables.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (to, from) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        let mut e = Engine { child, to, from, root, next: 0 };
        let uri = e.uri("");
        e.ask("initialize", json!({"processId": null, "clientInfo": {"name": "semadex"}, "rootUri": uri, "workspaceFolders": [{"uri": uri, "name": "x"}],
            "capabilities": {"workspace": {"workspaceEdit": {"documentChanges": true, "resourceOperations": ["create", "rename", "delete"]}}, "window": {"workDoneProgress": true}, "textDocument": {"diagnostic": {},
                "codeAction": {"codeActionLiteralSupport": {"codeActionKind": {"valueSet": []}}, "dataSupport": true, "resolveSupport": {"properties": ["edit"]}}, "documentSymbol": {"hierarchicalDocumentSymbolSupport": true}}}}));
        e.send(json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}));
        e
    }

    fn uri(&self, path: &str) -> String {
        let full = if path.is_empty() { self.root.clone() } else { self.root.join(path) };
        url::Url::from_file_path(&full).unwrap().to_string().trim_end_matches('/').to_owned()
    }

    fn send(&mut self, v: Value) {
        let s = v.to_string();
        write!(self.to, "Content-Length: {}\r\n\r\n{s}", s.len()).unwrap();
        self.to.flush().unwrap();
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.try_ask(method, params).unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    fn try_ask(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next += 1;
        let id = self.next;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(self.from.read_line(&mut line).unwrap(), 0, "the engine stopped");
                if line == "\r\n" {
                    break;
                }
                if let Some(n) = line.strip_prefix("Content-Length: ") {
                    length = n.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            self.from.read_exact(&mut body).unwrap();
            let v: Value = serde_json::from_slice(&body).unwrap();
            if v["id"] == json!(id) && v.get("method").is_none() {
                return match v["error"]["message"].as_str() {
                    Some(e) => Err(e.to_owned()),
                    None => Ok(v["result"].clone()),
                };
            }
            // The engine asks for settings and for progress tokens.
            if v.get("method").is_some() && v.get("id").is_some() {
                let n = v["params"]["items"].as_array().map_or(0, Vec::len);
                let result = if v["method"] == "workspace/configuration" { json!(vec![Value::Null; n]) } else { Value::Null };
                self.send(json!({"jsonrpc": "2.0", "id": v["id"], "result": result}));
            }
        }
    }

    fn open(&mut self, path: &str) {
        let text = std::fs::read_to_string(self.root.join(path)).unwrap();
        let uri = self.uri(path);
        self.send(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": uri, "languageId": "python", "version": 1, "text": text}}}));
    }

    /// Changes a file on disk and says so.
    fn change(&mut self, path: &str, text: &str) {
        std::fs::write(self.root.join(path), text).unwrap();
        let uri = self.uri(path);
        self.send(json!({"jsonrpc": "2.0", "method": "workspace/didChangeWatchedFiles", "params": {"changes": [{"uri": uri, "type": 2}]}}));
    }



    /// Problems of these files as `path:line: message`, of one severity.
    fn found(&mut self, files: &[&str], severity: u64) -> Vec<String> {
        let uris: Vec<String> = files.iter().map(|f| self.uri(f)).collect();
        let r = self.ask("workspace/diagnostic", json!({"previousResultIds": [], "files": uris}));
        let root = self.uri("") + "/";
        let mut out: Vec<String> = Vec::new();
        for f in r["items"].as_array().unwrap() {
            let path = f["uri"].as_str().unwrap().trim_start_matches(&root);
            out.extend(lines(&f["items"], severity).iter().map(|l| format!("{path}:{l}")));
        }
        out.sort();
        out
    }

    /// Asks about the place before which `|` stands in `text`, in a file with that text.
    fn at(&mut self, method: &str, path: &str, text: &str) -> Value {
        let before = &text[..text.find('|').expect("a place")];
        let (line, character) = (before.matches('\n').count(), before.rsplit('\n').next().unwrap().len());
        std::fs::write(self.root.join(path), text.replacen('|', "", 1)).unwrap();
        self.open(path);
        let uri = self.uri(path);
        self.ask(method, json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": character}, "context": {"includeDeclaration": true}, "newName": "renamed"}))
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn lines(items: &Value, severity: u64) -> Vec<String> {
    let list = items.as_array().unwrap().iter().filter(|d| d["severity"] == json!(severity));
    list.map(|d| format!("{}: {}", d["range"]["start"]["line"].as_u64().unwrap() + 1, d["message"].as_str().unwrap())).collect()
}

fn text_of(v: &Value) -> String {
    v["contents"]["value"].as_str().unwrap_or("").to_owned()
}

/// Edits of a file, applied to it.
fn applied(e: &Engine, path: &str, edit: &Value) -> String {
    let mut text = std::fs::read_to_string(e.root.join(path)).unwrap();
    let uri = e.uri(path);
    let edits = match &edit["changes"][&uri] {
        Value::Null => {
            let all = edit["documentChanges"].as_array().unwrap();
            all.iter().find(|c| c["textDocument"]["uri"] == json!(uri)).unwrap_or_else(|| panic!("no change in {path}: {edit}"))["edits"].clone()
        }
        e => e.clone(),
    };
    let offset = |text: &str, p: &Value| {
        let start: usize = text.split_inclusive('\n').take(p["line"].as_u64().unwrap() as usize).map(str::len).sum();
        start + p["character"].as_u64().unwrap() as usize
    };
    let mut edits: Vec<Value> = edits.as_array().unwrap().clone();
    edits.sort_by_key(|x| std::cmp::Reverse(offset(&text, &x["range"]["start"])));
    for x in edits {
        let (from, to) = (offset(&text, &x["range"]["start"]), offset(&text, &x["range"]["end"]));
        text.replace_range(from..to, x["newText"].as_str().unwrap());
    }
    text
}

const PROJECT: &str = "[project]\nname = \"shop\"\nversion = \"1\"\nrequires-python = \">=3.11\"\n";
const CART: &str = "class Item:\n    def __init__(self, name: str, price: float = 1.0) -> None:\n        self.name = name\n        self.price = price\n\n
class Cart:\n    \"\"\"What someone buys, by snake_case.\"\"\"\n\n    def __init__(self) -> None:\n        self.items: list[Item] = []\n
    def add(self, item: Item) -> None:\n        self.items.append(item)\n
    def total(self) -> float:\n        return sum(i.price for i in self.items)\n";

#[test]
fn what_fails_in_python_is_an_error() {
    let code = "\
from abc import ABC, abstractmethod
import typing, os
import nowhere
from cart import Cart, Basket
from collections import dictdefault

Cart().add()
Cart().add(1, 2)
Cart().totl()
os.pathh
typing.Anyy
undefined
os.fspath()
Cart(size=1)
class Shape(ABC):
    @abstractmethod
    def area(self): ...
Shape()
Cart().add(1, \"a\")
";
    let mut e = Engine::new("errors", &[("pyproject.toml", PROJECT), ("cart.py", CART), ("a.py", code)]);
    let found = e.found(&["a.py", "cart.py"], 1);
    let lines: Vec<u32> = found.iter().map(|f| f.split(':').nth(1).unwrap().parse().unwrap()).collect();
    let mut sorted = lines.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, [3, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 18, 19], "{found:#?}");
}

/// Values that can't be anything else than what stands there, or what the function that is called gives.
#[test]
fn what_a_value_cant_do_is_an_error() {
    let code = "\
import time
from collections import Counter
from enum import Enum

class Cart:
    def __init__(self, a): ...
    @property
    def size(self): return 1
    async def load(self): return {}
class Color(Enum):
    RED = 1
async def fetch(): return {}
def table(): return {}
def nothing(): print(1)

def wrong(cart):
    fetch()[\"a\"]
    for x in fetch(): pass
    with Cart(1): pass
    Cart(1).size = 2
    table() + 1
    nothing().total
    time()
    Color.BLUE
    \"a\" + 1
    count = len(cart)
    for i in count: pass
    a, b = 1, 2, 3
    \"%s %s\" % (1,)
    \"{} {}\".format(1)
    \",\".join([1, 2])
    \"a\".startswith([\"a\"])
    fetch.total
    cart.load()[\"a\"]
    Cart(1).load()[\"a\"]
    len(1), max(1)
    raise Cart(1)
";
    let mut e = Engine::new("cant", &[("pyproject.toml", PROJECT), ("a.py", code)]);
    let found = e.found(&["a.py"], 1);
    let mut lines: Vec<usize> = found.iter().map(|f| f.split(':').nth(1).unwrap().parse().unwrap()).collect();
    lines.sort_unstable();
    lines.dedup();
    let first = code.lines().position(|l| l.starts_with("def wrong")).unwrap() + 2;
    let missing: Vec<&str> = code.lines().enumerate().skip(first - 1).filter(|(n, _)| !lines.contains(&(n + 1))).map(|(_, l)| l.trim()).collect();
    // What `cart` is, nobody knows.
    assert_eq!(missing, ["count = len(cart)", "cart.load()[\"a\"]"], "{found:#?}");
    assert!(lines[0] >= first, "{found:#?}");
}

#[test]
fn what_only_contradicts_types_is_a_warning() {
    let code = "from __future__ import annotations\n\nfrom cart import Cart\n\nx: int = \"a\"\nCart().add(\"a\")\n\ndef f(a: Undefined) -> int:\n    return \"a\"\n";
    // Nobody checks types there, so what is only guessed is an info.
    let guess = "from cart import Cart\n\ndef f(cart):\n    c = Cart() if cart else None\n    return c.total()\n";
    let mut e = Engine::new("warnings", &[("pyproject.toml", PROJECT), ("cart.py", CART), ("a.py", code), ("b.py", guess)]);
    assert_eq!(e.found(&["a.py"], 1), [""; 0]);
    let found = e.found(&["a.py"], 2);
    assert_eq!(e.found(&["b.py"], 2), [""; 0]);
    assert_eq!(e.found(&["b.py"], 3).len(), 1);
    for line in [5, 6, 8, 9] {
        assert!(found.iter().any(|f| f.starts_with(&format!("a.py:{line}:"))), "{line}: {found:#?}");
    }
}

/// Each of these was called an error once, in the project named.
#[test]
fn what_well_known_projects_write_is_right() {
    let cases: &[(&str, &str)] = &[
        // Flask: an example in a folder without `__init__.py` that has the name of the package it needs.
        ("examples/celery/app.py", "from celery import Celery\nimport celery\n\ncelery.Celery\n"),
        // Home Assistant: an annotation that says something else than what the function returns.
        ("says.py", "def ids(n) -> list[int]:\n    return {n}\n\nids(1).intersection({2})\n"),
        // Flask, Django: a test writes the module first.
        ("written.py", "import sys\n\ndef test_a(tmp_path):\n    (tmp_path / \"made_here.py\").write_text(\"\")\n    sys.path.insert(0, str(tmp_path))\n    import made_here\n"),
        // tornado: the runner sends what was waited for.
        ("runs.py", "def coroutine(f): ...\n"),
        // matplotlib, dask, scikit-learn, rich, tornado, twisted: what is in it, or what only an annotation says.
        ("kinds.py", "\
import itertools

class Old:
    def __getitem__(self, i): return i
class Rows:
    def __iter__(self) -> int: return iter([1])
class Log:
    def __exit__(self, a: int, b: int): ...
    def __enter__(self): ...

list(Old()), zip(Old(), Rows()), list(Rows())
for (a, b), c in sorted({}.items(), key=str): pass
for a, b in enumerate([1]): pass
[Old()].append(1)
with Log(): pass
n = input()
'] ;' % n
print(1, flush=1), 'a'.splitlines(1)
def later(): raise NotImplementedError
later()['a']
def f(x):
    x = 1
    x = x or 'a'
    return x + 1
x = None
def g(): return x['a']
"),
        ("runner.py", "from typing import Awaitable, Iterator\n\nimport runs\n\n@runs.coroutine\ndef f(read) -> Iterator[Awaitable[bytes]]:\n    line = yield read()\n    line.startswith(b'a')\n"),
        // scikit-learn: a decorator with and without options.
        ("options.py", "import functools\n\ndef old(f=None, *, version='1'):\n    def inner(f):\n        @functools.wraps(f)\n        def g(*args, **kw):\n            return f(*args, **kw)\n        return g\n    if f is not None:\n        return inner(f)\n    return inner\n\nclass A:\n    @old\n    def __init__(self, a, *, c=1): ...\n\nA(1, 2)\n"),
        // What these decorators make can do more than a function or a property.
        ("kept.py", "from contextlib import contextmanager\nfrom functools import cache, cached_property, lru_cache\n\n@cache\ndef f(): return 1\n\n@lru_cache(maxsize=1)\ndef g(): return 1\n\nclass A:\n    @cached_property\n    def size(self): return 1\n    @lru_cache\n    def go(self): return 1\n    @contextmanager\n    def open(self): yield self\n\nf.cache_clear(), g.cache_info(), A.go.cache_clear(), f.__wrapped__()\na = A()\na.size = 2\ndel a.size\nwith a.open() as b: b.size\n@a.open()\ndef h(): ...\nh()\ndef two(): yield 1\n@contextmanager\ndef three(): return two()\nwith three(): pass\ndef wraps(f): return lambda: A()\ndef four(): yield 1\nfour = wraps(four)\nfour().adding()\n"),
        // Ansible: a field keeps its value under another name, and names that only a type checker wants.
        ("fields.py", "from typing import TypedDict, Unpack\n\nclass Field:\n    def __set_name__(self, owner, name):\n        self.name = name\n    def __get__(self, obj, of=None):\n        return getattr(obj, f'_{self.name}')\n    def __set__(self, obj, value):\n        setattr(obj, f'_{self.name}', value)\n\nclass Base:\n    size = Field()\n\nb = Base()\nb.size = 1\nprint(b._size)\n\nclass Options(TypedDict):\n    pid: str\n\ndef f(a, **options: Unpack[Options]): ...\n\nf(1)\n"),
        // SymPy: one of two printers, whose `str` is something else.
        ("printers.py", "class Printer:\n    def show(self, e) -> str:\n        return getattr(self, 'show_' + e)(e)\n\nclass A(Printer): ...\nclass B(Printer): ...\n\ndef f(a, e):\n    p = A() if a else B()\n    xml = p.show(e)\n    xml.toprettyxml()\n"),
        // Pygments: a library's class that is there to be extended.
        ("extended.py", "class Formatter:\n    \"\"\"Subclasses write the text.\"\"\"\n    def format(self):\n        return self.format_unencoded()\n"),
        // Twisted: interfaces of zope have no `self`, and tests are made from a class in one of its methods.
        ("zope.py", "class InterfaceClass:\n    def __init__(self, name): ...\n\nInterface = InterfaceClass('Interface')\n"),
        ("calls.py", "from zope import Interface\n\nclass Call(Interface):\n    def cancel(): ...\n\ndef f(a: Call | None):\n    if a:\n        a.cancel()\n\nclass Builder:\n    def test_a(self):\n        self.assertIsNone(None)\n"),
        ("terminal.py", "import tty\n\ntty.tcsetattr(0, tty.TCSANOW, [])\n"),
        ("windows.py", "import errno, msvcrt, os\n\nmsvcrt.setmode(1, os.O_BINARY)\nprint(errno.WSAEDISCON)\n"),
        // Matplotlib: Python's `dict` has no `MutableMapping`, and Tk takes any option.
        ("params.py", "from collections.abc import MutableMapping\nfrom tkinter.filedialog import asksaveasfilename\n\nclass Params(MutableMapping, dict): ...\n\nasksaveasfilename(master=1)\n"),
        // Litestar: a parameter gets another type. Hypothesis: `None` is filled later, and a test adds to `time`.
        ("paths.py", "import time\nfrom pathlib import Path\n\ndef f(out: str, names, monkeypatch):\n    out = Path(out)\n    out.mkdir()\n    data = dict((n, None) for n in names)\n    data[names[0]].tolist()\n    monkeypatch.setattr(time, 'freeze', f, raising=False)\n    time.freeze()\n"),
        // OpenAI: any class.
        ("anything.py", "from typing import cast\n\ndef f(kind: object):\n    kind = cast('type[object]', kind)\n    return kind.__value__\n"),
        // Transformers: what is passed isn't of the enumeration, and a protocol says less than there is.
        ("sizes.py", "from enum import Enum\nfrom typing import Protocol\n\nclass Kind(Enum):\n    A = 'a'\n\ndef f(sizes: Kind | list):\n    if isinstance(sizes, list):\n        return\n    return sizes.unbind(1)\n\nclass Tester(Protocol):\n    def config(self): ...\n\ndef g(t: Tester):\n    t.config(layers=1)\n"),
        // Salt: names that a loader or a decorator gives, functions for one system, linters that are told to be quiet, and mocks.
        ("loader.py", "def device(f):\n    def g(*a):\n        f.__globals__['proxy'] = 1\n        return f(*a)\n    return g\n\ndef is_windows(): ...\n"),
        ("loaded.py", "import logging, tarfile\nfrom loader import device, is_windows\n\nlogging.TRACE = 5\n\ndef perms(name): ...\n\n@device\ndef f():\n    __salt__['cmd.run'](proxy, logging.TRACE)\n    if is_windows():\n        perms(path=1)\n    tarfile.open().method_calls\n    return other  # pylint: disable=undefined-variable\n"),
        ("dropped.py", "import pytest\n\nimport loader\n\nM = pytest.importorskip('not_here')\n\ndef test_a():\n    loader.encrypt()\n"),
        // Home Assistant: an annotation that nobody knows, and exceptions with more than Python's.
        ("typed.py", "from unknown_here import Data  # type: ignore\n\nclass Api:\n    def __init__(self):\n        self.all = {}\n    def get(self, n):\n        return self.all.get(n, {})\n\ndef f(api: Api):\n    data: Data = api.get(1)\n    return data.calls\n\nclass Group(ExceptionGroup):\n    def __init__(self, message, all, domain): ...\n\nGroup('', [ValueError()], domain=1)\n"),
        // Xarray, Pydantic: tests that don't run.
        ("skipped.py", "import pytest\n\ndef f(a): ...\n\n@pytest.mark.skip\ndef test_a():\n    f()\n"),
        ("later.py", "import sys\n\nimport pytest\n\npytestmark = pytest.mark.skipif(sys.version_info < (3, 14), reason='')\n\ndef test_a():\n    class A:\n        a: Later\n"),
        // pytest
        ("raises.py", "import pytest\n\ndef f(a): ...\n\ndef test_a():\n    with pytest.raises(TypeError):\n        f()\n    try:\n        f()\n    except TypeError:\n        pass\n"),
        // Django: folders that Python can't name.
        ("migrations/0001_first.py", "from ..models import Thing\nfrom . import helper\n"),
        ("migrations/helper.py", ""),
        ("models.py", "class Thing: ...\n"),
        // SQLAlchemy: a second definition that type checkers don't see.
        ("twice.py", "from typing import TYPE_CHECKING\n\ndef and_(first, *more): ...\n\nif not TYPE_CHECKING:\n    def and_(*all): ...\n"),
        ("uses_twice.py", "from twice import and_\n\nand_()\n"),
        // SQLAlchemy: `__new__` gives an object of another class.
        ("made.py", "class Base:\n    def __init__(self, for_update=False): ...\n\nclass Default(Base):\n    def __new__(cls, arg, for_update=False):\n        return object.__new__(Other)\n\nclass Other(Default):\n    def __init__(self, arg, for_update=False): ...\n\nDefault(1, for_update=True)\n"),
        // Django: private parts of the standard library, which stubs leave out.
        ("private.py", "import unittest\n\nclass R(unittest.TextTestResult):\n    def show(self):\n        self._restoreStdout()\n"),
        // Django: mixins.
        ("mixin.py", "from somewhere import View\n\nclass Titled:\n    def head(self):\n        return self.get_title()\n\nclass Page(Titled, View): ...\n"),
        // A method given a new meaning below.
        ("static.py", "class A:\n    def f(a): ...\n    f = staticmethod(f)\n\nA().f(1)\n"),
        // sympy, NumPy: names from `globals()`.
        ("globals.py", "for n in (\"a\", \"b\"):\n    globals()[n] = 1\nprint(a, b)\n"),
        // attrs without annotations.
        ("attrs_.py", "import attr\n\n@attr.s(auto_detect=True)\nclass A:\n    x = attr.ib()\n\nA(1)\n"),
        ("optional.py", "try:\n    import tomli\nexcept ImportError:\n    tomli = None\n"),
        // Python 3.14 evaluates them later, and the test runs only there.
        ("later.py", "import unittest\n\nclass T(unittest.TestCase):\n    @unittest.skipUnless(False, \"3.14\")\n    def test_a(self):\n        def f(a: SomeType): ...\n"),
        ("local.py", "def f():\n    x: Later = 1\n    return x\n"),
        ("lazy.py", "import sys\n\ndef __getattr__(name): ...\n"),
        ("uses_lazy.py", "import lazy\nfrom lazy import anything\n\nlazy.something\n"),
        ("set.py", "class A:\n    def __init__(self, **k):\n        for n, v in k.items():\n            setattr(self, n, v)\n\n    def f(self):\n        return self.width\n"),
        ("docs/conf.py", "if tags.has(\"html\"):\n    pass\n"),
        ("doctest_.py", "class M:\n    def __call__(self, *a): ...\n\ndef f(a, b): ...\n\nf = M()\nf(1)\n"),
        // pandas: a stub of compiled code that leaves out some of it.
        ("compiled.pyi", "class Offset:\n    def __init__(self, n: int) -> None: ...\n"),
        ("uses_compiled.py", "from compiled import Offset\n\ndef make(): return Offset(1)\n\nmake().year_end()\n"),
        // Django: what is left of "a `date` or a `datetime`" is a `date`.
        ("dates.py", "import datetime\n\ndef parse(s):\n    if s:\n        return datetime.date.today()\n    return datetime.datetime.now()\n\nd = parse(\"\")\nd.replace(tzinfo=None), d.hour\n"),
        // Django: a class with a decorator that works with and without arguments.
        ("decorated.py", "def plain(*args, path=None):\n    def inner(cls): return cls\n    return inner(*args) if args else inner\n\n@plain(path=\"a\")\nclass A:\n    def f(self): ...\n\n@plain\nclass B(A): ...\n\nA().f(), B().f()\n"),
        // luigi: a metaclass with its own `__call__`, and calls as arguments.
        ("meta.py", "import datetime\n\nclass Register(type):\n    def __call__(cls, *args): return super().__call__()\n\nclass Task(metaclass=Register):\n    def __init__(self): ...\n\nTask(datetime.date(2000, 1, 2))\n"),
        ("inner.py", "class Port:\n    def close(self, *a): ...\n\ndef later(x): ...\n\ndef f(a): ...\n\nf(f(1)), later(Port().close(f(2)))\n"),
        // scrapy: another class's private names.
        ("mangled.py", "class A:\n    def __hidden(self): ...\n\nA()._A__hidden\n"),
        // rich: the annotation says less than the value is.
        ("wide.py", "import io\nfrom typing import IO\n\nclass Console:\n    file: IO[str] = io.StringIO()\n\nConsole().file.getvalue()\n"),
        // sympy: the annotation says something else than the code does, here and in what it replaces.
        ("says.py", "from typing import Iterator\n\nclass Printer:\n    def show(self, expr) -> str:\n        return getattr(self, expr)()\n\n    def all(self) -> Iterator[str]: ...\n\nclass Other(Printer):\n    def all(self, items=()):\n        for i in items:\n            yield i\n\nshown = Printer().show(\"a\")\nshown.nodes, Printer().show(\"b\").nodes\n[x.key for x in Other().all()]\n"),
        // Python doesn't stop at `tzinfo()`, nor at abstract methods without `ABC`.
        ("abstract.py", "from abc import abstractmethod\nfrom datetime import tzinfo\n\nclass Matrix:\n    @abstractmethod\n    def new(self): ...\n\ntzinfo(), Matrix()\n"),
        // celery: names that a module makes, tests that put names into modules, and a folder with
        // the name of a package.
        ("lazily.py", "import sys\n\nclass Lazy: ...\n\nnames = {\"canvas\": [\"Signature\"]}\nLazy.names = names\n"),
        ("uses_lazily.py", "from lazily import Signature\n"),
        ("puts.py", "import sys\n\nsys.exc_clear = lambda: None\n"),
        ("examples/attrs/__init__.py", ""),
        ("examples/attrs/tasks.py", "from attrs import define\n"),
        // pip, distlib: a method below a condition.
        ("method_if.py", "import os\n\nclass Maker:\n    def make(self):\n        return self.launcher()\n\n    if os.name == \"nt\":\n        def launcher(self): ...\n"),
        // pip: comments for type checkers, whichever it is.
        ("told.py", "import sys\n\nsys.pypy_version_info  # type: ignore[attr-defined]\nget_ipython()  # pyright: ignore\n_(\"text\")\n"),
        // pandas, sympy: tests that are known to fail.
        ("xfails.py", "import pytest\n\nunhashable = pytest.mark.xfail(reason=\"Unhashable\")\n\ndef f(a): ...\n\n@unhashable\ndef test_a():\n    f()\n\ndef XFAIL(f): return f\n\n@XFAIL\ndef test_b():\n    f()\n"),
        // scikit-learn, lxml: modules that are not in Python.
        ("fast/__init__.py", ""),
        ("fast/_tree.pyx", ""),
        ("uses_fast.py", "from fast._tree import a\nfrom fast import _tree\nimport fast._tree\n"),
        ("fast/inside.py", "from ._tree import b\n"),
        // sympy: a module that imports from itself.
        ("itself.py", "class A: ...\n\nfrom itself import A\n"),
        // ansible: a module that fills itself.
        ("fills.py", "def put(n, v, into): into[n] = v\n\nput(\"SIZE\", 1, vars())\n"),
        ("uses_fills.py", "import fills\n\nfills.SIZE\n"),
        // A class made to be combined, though nothing here does that.
        ("alone.py", "class FileTestMixin:\n    def test_a(self):\n        self.assertTrue(1)\n"),
    ];
    let mut files = vec![("pyproject.toml", "[project]\nname = \"a\"\nversion = \"1\"\nrequires-python = \">=3.11\"\ndependencies = [\"pytest\", \"attrs\", \"somewhere\"]\n")];
    files.extend(cases);
    let mut e = Engine::new("right", &files);
    let names: Vec<&str> = cases.iter().map(|c| c.0).collect();
    assert_eq!(e.found(&names, 1), [""; 0]);
}

#[test]
fn reads_files_in_older_encodings() {
    let mut e = Engine::new("encoded", &[("pyproject.toml", PROJECT), ("a.py", ""), ("b.py", "")]);
    let text = "# -*- coding: latin-1 -*-\nname = \"Andr\u{e9}\"\nnmae\n";
    std::fs::write(e.root.join("a.py"), text.chars().map(|c| c as u8).collect::<Vec<_>>()).unwrap();
    std::fs::write(e.root.join("b.py"), b"name = \"Andr\xe9\"\n").unwrap();
    // The engine may have read the empty ones already.
    let changes = json!([{"uri": e.uri("a.py"), "type": 2}, {"uri": e.uri("b.py"), "type": 2}]);
    e.send(json!({"jsonrpc": "2.0", "method": "workspace/didChangeWatchedFiles", "params": {"changes": changes}}));
    assert_eq!(e.found(&["a.py"], 1), ["a.py:3: Name `nmae` used when not defined\nDid you mean `name`?"]);
    assert!(e.found(&["b.py"], 1)[0].contains("isn't UTF-8"));
}

#[test]
fn says_why_a_module_is_missing() {
    let project = "[project]\nname = \"a\"\nversion = \"1\"\ndependencies = [\"Missing_One>=2\"]\n[project.optional-dependencies]\nweb = [\"missing-two\"]\n[dependency-groups]\ndocs = [\"missing.three\"]\n";
    let code = "import missing_one\nimport missing_two\nimport missing_three\nimport missing_four\nimport json.nothing\n";
    let mut e = Engine::new("missing", &[("pyproject.toml", project), ("a.py", code)]);
    let mut said = e.found(&["a.py"], 2);
    said.extend(e.found(&["a.py"], 1));
    let said: Vec<&str> = said.iter().filter_map(|l| l.split_once("module ")).map(|l| l.1).collect();
    assert_eq!(said, [
        "`missing_one`: missing-one is in `dependencies` of pyproject.toml, and isn't installed",
        "`missing_two`: missing-two is in the extra `web` of pyproject.toml, and isn't installed",
        "`missing_three`: missing-three is in the group `docs` of pyproject.toml, and isn't installed",
        "`missing_four`: it isn't installed, and this project has no environment here",
        "`json.nothing`: `json` is there, and has no such part",
    ]);
}

#[test]
fn tells_how_an_object_is_made() {
    let mut e = Engine::new("made", &[("pyproject.toml", PROJECT)]);
    let about = text_of(&e.at("textDocument/hover", "a.py", "class Cl|ient:\n    \"\"\"Asks.\"\"\"\n\n    def __init__(self, url, *, tries: int = 3): ...\n"));
    assert_eq!(about, "```python\nclass Client(\n    url,\n    *,\n    tries: int = 3\n)\n```\n---\nAsks.");
}

#[test]
fn a_rule_that_the_project_sets_to_error_is_one() {
    let config = format!("{PROJECT}\n[tool.ty.rules]\ninvalid-assignment = \"error\"\n");
    let mut e = Engine::new("configured", &[("pyproject.toml", &config), ("a.py", "x: int = \"a\"\n")]);
    assert_eq!(e.found(&["a.py"], 1).len(), 1);
}

#[test]
fn changes_on_disk_are_seen_and_the_rest_is_unchanged() {
    let mut e = Engine::new("changes", &[("pyproject.toml", PROJECT), ("cart.py", CART), ("a.py", "from cart import Cart\n\nCart().total()\n"), ("b.py", "")]);
    let uris = [e.uri("a.py"), e.uri("b.py")];
    let all = e.ask("workspace/diagnostic", json!({"previousResultIds": [], "files": uris}));
    let previous: Vec<Value> = all["items"].as_array().unwrap().iter().map(|i| json!({"uri": i["uri"], "value": i["resultId"]})).collect();
    e.change("cart.py", &CART.replace("def total", "def sum"));
    let now = e.ask("workspace/diagnostic", json!({"previousResultIds": previous, "files": uris}));
    let kind = |f: &str| now["items"].as_array().unwrap().iter().find(|i| i["uri"].as_str().unwrap().ends_with(f)).unwrap()["kind"].clone();
    assert_eq!((kind("a.py"), kind("b.py")), (json!("full"), json!("unchanged")));
    assert!(e.found(&["a.py"], 1)[0].contains("no attribute `total`"));
}

#[test]
fn symbols_are_found_by_parts_of_their_name() {
    let mut e = Engine::new("symbols", &[("pyproject.toml", PROJECT), ("cart.py", CART), ("a.py", "class ShoppingCartView: ...\n")]);
    let mut names = |q: &str| {
        let r = e.ask("workspace/symbol", json!({"query": q}));
        r.as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
    };
    assert!(names("Cart").contains(&"Cart".to_owned()));
    assert!(names("CartView").contains(&"ShoppingCartView".to_owned()));
    assert!(names("OrderedDict").contains(&"OrderedDict".to_owned()));
    let uri = e.uri("cart.py");
    let outline = e.ask("textDocument/documentSymbol", json!({"textDocument": {"uri": uri}}));
    let members: Vec<&str> = outline[1]["children"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(members, ["__init__", "items", "add", "total"]);
    assert_eq!(outline[1]["children"][2]["detail"], "(self, item: Item) -> None");
}

#[test]
fn members_documentation_and_implementations() {
    let mut e = Engine::new("asks", &[("pyproject.toml", PROJECT), ("cart.py", CART), ("b.py", "from cart import Cart\n\nclass Big(Cart):\n    def total(self): return 0\n")]);
    let r = e.at("textDocument/completion", "a.py", "from cart import Cart\nc = Cart()\nc.|\n");
    let mut items: Vec<(String, String)> = Vec::new();
    for i in r["items"].as_array().unwrap() {
        items.push((i["label"].as_str().unwrap().into(), i["detail"].as_str().unwrap_or("").into()));
    }
    items.sort();
    let expected = [("add", "(item: Item) -> None"), ("items", "list[Item]"), ("total", "() -> float")];
    assert_eq!(items, expected.map(|(a, b)| (a.to_owned(), b.to_owned())));
    let about = text_of(&e.at("textDocument/hover", "d.py", "from cart import Cart\nCa|rt()\n"));
    assert!(about.contains("by snake_case."), "{about}");
    let sub = e.at("textDocument/implementation", "c.py", "from cart import Ca|rt\n");
    assert_eq!(sub.as_array().unwrap().len(), 1, "{sub}");
    assert!(sub[0]["uri"].as_str().unwrap().ends_with("b.py"));
}

fn renamed(name: &str, files: &[(&str, &str)], to: &str) -> Result<std::collections::BTreeMap<String, String>, String> {
    let (path, marked) = files.iter().find(|(_, t)| t.contains('|')).unwrap();
    let mut plain: Vec<(&str, String)> = files.iter().map(|(p, t)| (*p, if p == path { t.replacen('|', "", 1) } else { t.to_string() })).collect();
    plain.push(("pyproject.toml", PROJECT.to_string()));
    let mut e = Engine::new(name, &plain.iter().map(|(p, t)| (*p, t.as_str())).collect::<Vec<_>>());
    let before = &marked[..marked.find('|').unwrap()];
    let at = json!({"line": before.matches('\n').count(), "character": before.len() - before.rfind('\n').map_or(0, |i| i + 1)});
    let edit = e.try_ask("textDocument/rename", json!({"textDocument": {"uri": e.uri(path)}, "position": at, "newName": to}))?;
    Ok(changed(&e, &edit))
}

#[test]
fn a_rename_follows_overrides_strings_and_docstrings() {
    let a = "class A:\n    \"\"\"Has :meth:`go` and `A.go`.\"\"\"\n    def |go(self, size=1): return size\n\nclass B(A):\n    def go(self, size=2): return super().go(size=size)\n\nclass C(B): ...\n\nclass Mix:\n    def go(self): ...\n\nclass D(Mix, C):\n    go = None\n";
    let b = "from unittest import mock\nfrom a import A, D\n\nD().go, getattr(A(), \"go\"), getattr(3, \"go\")\nmock.patch(\"a.A.go\"), mock.patch.object(A, \"go\")\n";
    let now = renamed("n1", &[("a.py", a), ("b.py", b)], "run").unwrap();
    assert_eq!(now["a.py"], a.replace('|', "").replace("go", "run"));
    assert_eq!(now["b.py"], b.replace("go", "run").replace("getattr(3, \"run\")", "getattr(3, \"go\")"));
    let a = "class A:\n    def go(self, |size=1):\n        \"\"\":param size: the size\"\"\"\n\nclass B(A):\n    def go(self, size=2): return super().go(size=size)\n\nB().go(size=1)\n";
    let now = renamed("n2", &[("a.py", a)], "width").unwrap();
    assert_eq!(now["a.py"], a.replace('|', "").replace("size", "width").replace("the width", "the size"));
    let a = "from typing import overload\n\n@overload\ndef go(*, |size: int) -> int: ...\n@overload\ndef go(*, size: str) -> str: ...\ndef go(*, size): return size\n\ngo(size=1), go(size='')\n";
    let now = renamed("n13", &[("a.py", a)], "width").unwrap();
    assert_eq!(now["a.py"], a.replace('|', "").replace("size", "width"));
    let a = "from functools import partial\n\ndef f(|size): ...\n\ndef g(size): ...\n\npartial(f, size=1), partial(g, size=1)\n";
    let now = renamed("n12", &[("a.py", a)], "width").unwrap();
    assert_eq!(now["a.py"], "from functools import partial\n\ndef f(width): ...\n\ndef g(size): ...\n\npartial(f, width=1), partial(g, size=1)\n");
}

#[test]
fn a_rename_knows_how_fields_are_reached() {
    let a = "from dataclasses import dataclass, replace\n\n@dataclass\nclass P:\n    |x: int\n\nreplace(P(x=1), x=2)\nmatch P(1):\n    case P(x=1): pass\n";
    assert_eq!(renamed("n3", &[("a.py", a)], "left").unwrap()["a.py"], a.replace('|', "").replace("x:", "left:").replace("x=", "left="));
    let a = "import enum\n\nclass E(enum.Enum):\n    |A = 1\n\nE.A, E[\"A\"]\n";
    assert_eq!(renamed("n4", &[("a.py", a)], "B").unwrap()["a.py"], a.replace('|', "").replace('A', "B"));
    let a = "class A:\n    __slots__ = __match_args__ = (\"x\",)\n    def __init__(self): self.|x = 1\n";
    assert_eq!(renamed("n5", &[("a.py", a)], "y").unwrap()["a.py"], a.replace('|', "").replace("\"x\"", "\"y\"").replace(".x", ".y"));
    // Objects that change themselves.
    let a = "import copy\nfrom dataclasses import dataclass, replace\nfrom typing import Optional\n\n@dataclass\nclass P:\n    xx: int\n    def f(self, o: Optional['P']):\n        o and replace(o, xx=1)\n        return replace(self, |xx=2), copy.replace(self, xx=2)\n\nclass Q(P):\n    def g(self): return replace(self, xx=2)\n";
    assert_eq!(renamed("n6", &[("a.py", a)], "left").unwrap()["a.py"], a.replace('|', "").replace("xx", "left"));
    let a = "from typing import NamedTuple\n\nclass N(NamedTuple):\n    xx: int\n    def f(self): return self._replace(|xx=1)\n";
    assert_eq!(renamed("n7", &[("a.py", a)], "left").unwrap()["a.py"], a.replace('|', "").replace("xx", "left"));
    // The keys of a dict with known ones, from where one is used.
    let a = "from typing import TypedDict\n\nclass T(TypedDict):\n    four: int\n\nclass Other(TypedDict):\n    T: T\n    five: int\n\ndef f(t: T) -> T:\n    if 'four' in t: t.get('four')\n    t.update({'four': 1})\n    return {'four': 2}\n\nf({'|four': 1})['four']\nf(T(four=1))\nall: list[T] = [{'four': 1}]\no: Other = {'T': {'four': 1}, 'five': 1}\n";
    assert_eq!(renamed("n8", &[("a.py", &format!("{a}x = {{'four': 1}}\n"))], "to").unwrap()["a.py"], a.replace('|', "").replace("four", "to") + "x = {'four': 1}\n");
    let mut e = Engine::new("n9", &[("pyproject.toml", PROJECT), ("a.py", "")]);
    assert_eq!(e.at("textDocument/references", "a.py", a).as_array().unwrap().len(), a.matches("four").count());
    let defined = e.at("textDocument/definition", "a.py", a);
    assert_eq!(defined.as_array().unwrap_or(&vec![defined.clone()])[0]["range"]["start"]["line"], 3, "{defined}");
}

#[test]
fn what_can_be_read_as_nothing_is_an_error() {
    let code = "\
import asyncio, os, re
from re import compile as made
async def main(): ...

re.compile('(')
re.match('[a', 'b', re.I)
re.sub('(a)', r'\\2', 'x')
re.compile(b'\\\\q')
made('a{2,1}')
{[1]: 2}
{(1, [2])}
hash({})
int('1.5')
float('a')
asyncio.run(main)
os.environ['PORT'] = 8000
";
    let right = "\
import re, sys
import regex

re.compile('( # )\\n)', re.X)
re.compile('(?P<a>b)(?(a)c|d)(?=e)(?<!f)[]a][^]]{2}{a}')
re.sub('(a)', r'\\1\\g<0>', 'x')
re.compile('(?P<n>' + sys.argv[1])
regex.compile('(?|a|b)')
from datetime import datetime
datetime(**{'year': 2020, 'month': 1, 'day': 1, 'tzinfo': None})
int('1_0'), int(' 5 '), int('ff', 16), int('0x1f', 0), float('nan'), float('1e5'), int('٣')
{(1, 2): 3}, {frozenset([1])}
try:
    re.compile('(')
except re.error: pass
try:
    int('a')
except ValueError: pass
";
    let mut e = Engine::new("read", &[("pyproject.toml", PROJECT), ("a.py", code), ("b.py", right)]);
    let found = e.found(&["a.py"], 1);
    let lines: BTreeSet<usize> = found.iter().map(|f| f.split(':').nth(1).unwrap().parse().unwrap()).collect();
    let fine: Vec<&str> = code.lines().enumerate().filter(|(n, l)| *n > 3 && !lines.contains(&(n + 1)) && !l.is_empty()).map(|(_, l)| l).collect();
    assert_eq!(fine, [""; 0], "{found:#?}");
    let found: Vec<String> = e.found(&["b.py"], 1).into_iter().filter(|f| !f.contains("`regex`")).collect();
    assert_eq!(found, [""; 0]);
}

#[test]
fn members_are_found_however_they_are_reached() {
    let code = "\
from __future__ import annotations
from contextlib import contextmanager
from functools import cached_property, lru_cache
from typing import Generic, TypeVar, final

class A:
    red: int = 1
    @cached_property
    def lazy(self): return A()
    @lru_cache
    def kept(self): return A()

class B: ...
class Sub(A): ...

T = TypeVar('T', A, B)

@final
class F(Generic[T]):
    |blue: int = 1

@contextmanager
def opened():
    yield A()

def f(one: T, two: F[A], three: F[T]):
    one.red = 2
    two.blue = 3
    two.blue + three.blue
    A().lazy.red + A().kept().red
    with opened() as a: a.red
    if isinstance(one, Sub): one.red
";
    let mut e = Engine::new("reached", &[("pyproject.toml", PROJECT), ("a.py", "")]);
    assert_eq!(e.at("textDocument/references", "a.py", code).as_array().unwrap().len(), code.matches("blue").count());
    let code = code.replace("|blue", "blue").replacen("red", "|red", 1);
    assert_eq!(e.at("textDocument/references", "a.py", &code).as_array().unwrap().len(), code.matches("red").count());
}

#[test]
fn a_rename_follows_functions_that_are_handed_on() {
    let code = "import asyncio\nfrom concurrent.futures import ThreadPoolExecutor\n\ndef f(|size): return size\ndef other(g, size): return g(size)\ndef later(g, **kw): return g(**kw)\n\nThreadPoolExecutor().submit(f, size=1)\nlater(f, size=1)\nasyncio.to_thread(f, size=1)\n";
    let now = renamed("handed", &[("a.py", &format!("{code}other(f, size=1)\n"))], "to").unwrap();
    assert_eq!(now["a.py"], code.replace('|', "").replace("size", "to").replace("other(g, to): return g(to)", "other(g, size): return g(size)") + "other(f, size=1)\n");
    let code = "from dataclasses import dataclass\n\n@dataclass\nclass A:\n    |size: int = 1\n    def f(self):\n        \"\"\"Gives `self.size`.\"\"\"\n\ndef later(g, **kw): return g(**kw)\nlater(A, size=1)\n";
    assert_eq!(renamed("handed2", &[("a.py", code)], "to").unwrap()["a.py"], code.replace('|', "").replace("size", "to"));
}

#[test]
fn a_rename_of_a_parameter_sees_through_decorators() {
    let code = "import functools\n\ndef logged(fn):\n    @functools.wraps(fn)\n    def wrapper(*args, **kwargs): return fn(*args, **kwargs)\n    return wrapper\n\n@logged\ndef total(|price: int, *, count: int = 1): return price * count\n\nclass Cart:\n    @logged\n    def add(self, price: int): return price\n\ntotal(price=2, count=3)\nCart().add(price=1)\n";
    let now = renamed("wrapped", &[("a.py", code)], "cost").unwrap();
    assert_eq!(now["a.py"], code.replace("|price: int, *", "cost: int, *").replace("price * count", "cost * count").replace("total(price", "total(cost"));
    let code = code.replace('|', "").replace("self, price", "self, |price");
    let now = renamed("wrapped2", &[("a.py", &code)], "cost").unwrap();
    assert_eq!(now["a.py"], code.replace("|price: int): return price", "cost: int): return cost").replace("add(price", "add(cost"));
    let mut e = Engine::new("wrapped3", &[("pyproject.toml", PROJECT), ("a.py", "")]);
    assert_eq!(e.at("textDocument/references", "a.py", &code).as_array().unwrap().len(), 3);
}

#[test]
fn a_rename_reaches_the_examples_in_text() {
    let code = "\
from dataclasses import dataclass

@dataclass
class Item:
    size: int = 1

class Cart:
    \"\"\"Holds things.

    ```python
    cart = Cart()
    cart.add(
        1, count=2)
    Cart(1).add(3)
    other.add(5)
    ```
    \"\"\"
    def __init__(self, n=0): ...
    def add(self, x, count=1):
        \"\"\"Adds it.

        >>> Cart(n=1).add(1, count=1)
        >>> Item(size=2)
        \"\"\"
        return self  # Cart(n=2)

class Big(Cart): ...

def pack(items, fast=False):
    \"\"\"Like `pack(items, fast=True)`, or shop.pack([], fast=True), not json.pack(fast=1).\"\"\"
";
    let guide = "```python\nfrom shop import Big, Item, pack\nbig = Big(n=1)\nbig.add(1, count=2)\npack([Item(size=1)], fast=True)\n```\n";
    let files = |at: &str| [("pyproject.toml", PROJECT.to_string()), ("shop.py", code.replacen(at, &format!("|{at}"), 1)), ("README.md", guide.to_string())];
    let now = |name: &str, at: &str| {
        let files = files(at);
        renamed(name, &files.iter().map(|(p, t)| (*p, t.as_str())).collect::<Vec<_>>(), "to").unwrap()
    };
    let new = now("x1", "count=1):");
    assert_eq!(new["shop.py"], code.replace("count", "to"));
    assert_eq!(new["README.md"], guide.replace("count", "to"));
    let new = now("x2", "size: int");
    assert_eq!((&new["shop.py"], &new["README.md"]), (&code.replace("size", "to"), &guide.replace("size", "to")));
    let new = now("x3", "n=0");
    assert_eq!((&new["shop.py"], &new["README.md"]), (&code.replace("n=", "to="), &guide.replace("n=", "to=")));
    let new = now("x4", "fast=False");
    assert_eq!((&new["shop.py"], &new["README.md"]), (&code.replace("fast", "to").replace("json.pack(to", "json.pack(fast"), &guide.replace("fast", "to")));
    let new = now("x5", "add(self");
    assert_eq!(new["shop.py"], code.replace("add(", "to(").replace("other.to(", "other.add("));
}

#[test]
fn code_that_seems_unreachable_counts() {
    let code = "\
import sys

class Box:
    def |put(self): return 1
    @property
    def is_open(self) -> bool: return True

def win(b: Box):
    if sys.platform == 'win32':
        return b.put()
    if sys.version_info < (3, 8):
        return b.put()
    return b.put()

def later(b: Box):
    raise NotImplementedError
    return b.put()

def test():
    box = Box()
    assert not box.is_open
    box.put()
    assert box.is_open
    return box.put()
";
    let mut e = Engine::new("unreached", &[("pyproject.toml", PROJECT), ("a.py", "")]);
    assert_eq!(e.at("textDocument/references", "a.py", code).as_array().unwrap().len(), 7);
    let items = e.at("textDocument/prepareCallHierarchy", "a.py", code);
    let calls = e.ask("callHierarchy/incomingCalls", json!({"item": items[0]}));
    let calls: Vec<(&str, usize)> = calls.as_array().unwrap().iter().map(|c| (c["from"]["name"].as_str().unwrap(), c["fromRanges"].as_array().unwrap().len())).collect();
    assert_eq!(calls, [("win", 3), ("test", 2), ("later", 1)]);
    let now = e.at("textDocument/rename", "a.py", code);
    assert_eq!(changed(&e, &now)["a.py"], code.replace('|', "").replace("put", "renamed"));
    // Also from there, and what can be written there.
    let code = code.replace("|put", "put").replacen("b.put()", "b.p|ut()", 1);
    let defined = e.at("textDocument/definition", "b.py", &code);
    assert_eq!(defined.as_array().unwrap_or(&vec![defined.clone()])[0]["range"]["start"]["line"], 3, "{defined}");
    let offered = e.at("textDocument/completion", "c.py", &code.replacen("p|ut()", "|", 1));
    assert!(offered.to_string().contains("\"put\""), "{offered}");
    let offered = e.at("textDocument/completion", "d.py", "class A:\n    def go(self): ...\n    @classmethod\n    def make(cls): ...\n\nclass B(A):\n    def go(self):\n        super().|\n    def more(self): ...\n");
    let offered = offered.to_string();
    assert!(offered.contains("\"go\"") && offered.contains("\"make\"") && !offered.contains("\"more\""), "{offered}");
}

#[test]
fn a_rename_follows_fixtures_of_the_plugins_that_the_settings_name() {
    let plugin = "import pytest\n\n@pytest.fixture\ndef clock(): return 1\n";
    let test = "def test_a(|clock): assert clock\n";
    let project = format!("{PROJECT}\n[tool.pytest.ini_options]\naddopts = [\"--strict\", \"-p shop.plugin\"]\n");
    let mut e = Engine::new("plugin", &[("pyproject.toml", &project), ("shop/__init__.py", ""), ("shop/plugin.py", plugin), ("tests/test_b.py", "def test_b(clock): assert clock\n"), ("tests/test_a.py", "")]);
    assert_eq!(e.at("textDocument/references", "tests/test_a.py", test).as_array().unwrap().len(), 5);
    let now = e.at("textDocument/rename", "tests/test_a.py", test);
    assert_eq!(changed(&e, &now).len(), 3);
}

#[test]
fn a_rename_follows_a_method_into_what_is_said_of_it() {
    let a = "class Cart:\n    def |total(self):\n        \"\"\"See help(Cart.total).\"\"\"\n\nclass Big(Cart):\n    \"\"\"`Cart.total(...)` and Bag.total and a.Cart.totals.\"\"\"\n# Cart.total: later\n";
    let now = renamed("said", &[("a.py", a), ("b.py", "class Cart:\n    \"\"\"Cart.total\"\"\"\n")], "sum").unwrap();
    assert_eq!(now["a.py"], a.replace('|', "").replace("def total", "def sum").replace("Cart.total)", "Cart.sum)").replace("Cart.total(", "Cart.sum(").replace("Cart.total:", "Cart.sum:"));
    assert_eq!(now.get("b.py"), None);
}

#[test]
fn a_call_through_a_base_class_counts() {
    let code = "class I:\n    def go(self): ...\n    def all(self): self.go()\n\nclass J(I):\n    def |go(self): ...\n\ndef f(i: I, j: J): i.go(), j.go()\n";
    let mut e = Engine::new("through", &[("pyproject.toml", PROJECT), ("a.py", "")]);
    assert_eq!(e.at("textDocument/references", "a.py", code).as_array().unwrap().len(), 4);
    let items = e.at("textDocument/prepareCallHierarchy", "a.py", code);
    let calls = e.ask("callHierarchy/incomingCalls", json!({"item": items[0]}));
    let calls: Vec<(&str, usize)> = calls.as_array().unwrap().iter().map(|c| (c["from"]["name"].as_str().unwrap(), c["fromRanges"].as_array().unwrap().len())).collect();
    assert_eq!(calls, [("f", 2), ("all", 1)]);
    // What sets a property is a function of its own.
    let code = "class C:\n    @property\n    def |size(self) -> int: return 1\n    @size.setter\n    def size(self, v: int) -> None: ...\n\nc = C()\nc.size = 3\nc.size += c.size\n";
    assert_eq!(e.at("textDocument/references", "b.py", code).as_array().unwrap().len(), 6);
}

#[test]
fn a_rename_follows_fixtures() {
    let c = "import pytest\n\n@pytest.fixture\ndef |client(): return 1\n\n@pytest.fixture\ndef app(client): return client\n";
    let t = "import pytest\n\ndef test_a(client): assert client\n\n@pytest.mark.usefixtures(\"client\")\ndef test_b(request): request.getfixturevalue(\"client\")\n";
    let own = "\n@pytest.mark.parametrize(\"client, n\", [(1, 2)])\ndef test_c(client, n): assert client\n";
    let now = renamed("n6", &[("conftest.py", c), ("test_a.py", &format!("{t}{own}"))], "browser").unwrap();
    assert_eq!(now["conftest.py"], c.replace('|', "").replace("client", "browser"));
    assert_eq!(now["test_a.py"], format!("{}{own}", t.replace("client", "browser")));
    let now = renamed("n7", &[("test_a.py", "import pytest\n\n@pytest.mark.parametrize(\"a, n\", [(1, 2)])\ndef test_c(a, |n): assert n\n")], "m").unwrap();
    assert_eq!(now["test_a.py"], "import pytest\n\n@pytest.mark.parametrize(\"a, m\", [(1, 2)])\ndef test_c(a, m): assert m\n");
}

#[test]
fn a_rename_follows_exports_and_stubs() {
    let files = [("a.py", "def |f(): ...\n"), ("p/__init__.py", "from a import f as f, f as k\n"), ("p/b.py", "from . import f\nimport p\nf(), p.f(), p.k()\n")];
    let now = renamed("n8", &files, "g").unwrap();
    assert_eq!(now["p/__init__.py"], "from a import g as g, g as k\n");
    assert_eq!(now["p/b.py"], "from . import g\nimport p\ng(), p.g(), p.k()\n");
    let a = "def make(x):\n    if x:\n        def |f(): return f.a\n    else:\n        def f(): return 1\n    f = str(f)\n    return f\n";
    assert_eq!(renamed("n10", &[("a.py", a)], "g").unwrap()["a.py"], "def make(x):\n    if x:\n        def g(): return g.a\n    else:\n        def g(): return 1\n    g = str(g)\n    return g\n");
    let said = renamed("n11", &[("a.py", "try:\n    import json\nexcept ImportError:\n    |json = None\n")], "g").unwrap_err();
    assert_eq!(said, "this can't be renamed");
    let now = renamed("n9", &[("a.pyi", "def |f() -> int: ...\n"), ("a.py", "def f(): return 1\n\nf()\n")], "g").unwrap();
    assert_eq!((now["a.pyi"].as_str(), now["a.py"].as_str()), ("def g() -> int: ...\n", "def g(): return 1\n\ng()\n"));
}

#[test]
fn a_rename_is_refused_where_the_name_is_taken() {
    let refused = |n: &str, code: &str, to: &str, why: &str| {
        let said = renamed(n, &[("a.py", code)], to).unwrap_err();
        assert!(said.contains(why), "{said}");
    };
    refused("r1", "|COUNT = 1\n\ndef g():\n    count = 2\n    return COUNT + count\n", "count", "a.py:4: `count` is something else");
    refused("r2", "|COUNT = 1\n\ndef f(): return COUNT + len(\"\")\n", "len", "a.py:3: `len` means something else");
    refused("r3", "class A:\n    def |f(self): ...\n\nclass B(A):\n    g = 1\n", "g", "a.py:5: `B` has a `g` already");
    refused("r4", "import json\n\nclass E(json.JSONEncoder):\n    def |default(self, o): ...\n", "x", "is not part of the project");
    refused("r5", "def |f(): ...\n", "class", "is not a name");
    refused("r6", "def f(|a, **kw): ...\n\nf(a=1, b=2)\n", "b", "a.py:3: `b` is passed there already");
    refused("r7", "class A:\n    def |_f(self): ...\n\nA()._f()\n", "__f", "a.py:4: `__f` can't be reached");
}

#[test]
fn a_rename_changes_every_file() {
    let mut e = Engine::new("rename", &[("pyproject.toml", PROJECT), ("cart.py", CART), ("shop/__init__.py", ""), ("shop/one.py", "import cart\n\ncart.Cart().total()\n")]);
    let edit = e.at("textDocument/rename", "a.py", "from cart import Cart\n\nCart().to|tal()\n");
    assert!(applied(&e, "cart.py", &edit).contains("def renamed(self)"));
    assert!(applied(&e, "shop/one.py", &edit).contains("Cart().renamed()"));
    // A module with another name takes its imports along.
    let files = json!([{"oldUri": e.uri("cart.py"), "newUri": e.uri("basket.py")}]);
    let edit = e.ask("workspace/willRenameFiles", json!({"files": files}));
    assert!(applied(&e, "a.py", &edit).contains("from basket import Cart"), "{edit}");
    assert!(applied(&e, "shop/one.py", &edit).contains("import basket\n\nbasket.Cart()"), "{edit}");
}

#[test]
fn a_move_finds_modules_that_another_file_imports() {
    let mut e = Engine::new("beside", &[("app/__init__.py", ""), ("app/net.py", "def get(): ...\n"), ("app/web/__init__.py", ""), ("main.py", "import app.net\n"), ("use.py", "import app\n\nwith app.net.get():\n    pass\n")]);
    let files = json!([{"oldUri": e.uri("app/net.py"), "newUri": e.uri("app/web/net.py")}]);
    let edit = e.ask("workspace/willRenameFiles", json!({"files": files}));
    assert_eq!(applied(&e, "use.py", &edit), "import app\nimport app.web.net\n\nwith app.web.net.get():\n    pass\n");
}

/// Every file after the first refactoring whose title contains `title`, at the place of `|`.
fn refactored(name: &str, files: &[(&str, &str)], title: &str, new_name: &str) -> Result<std::collections::BTreeMap<String, String>, String> {
    let (path, marked) = files.iter().find(|(_, t)| t.contains('|')).unwrap();
    let plain: Vec<(&str, String)> = files.iter().map(|(p, t)| (*p, if p == path { t.replace('|', "") } else { t.to_string() })).collect();
    let plain: Vec<(&str, &str)> = plain.iter().map(|(p, t)| (*p, t.as_str())).collect();
    let mut e = Engine::new(name, &plain);
    let place = |at: usize| {
        let before = &marked[..at].replace('|', "");
        json!({"line": before.matches('\n').count(), "character": before.len() - before.rfind('\n').map_or(0, |i| i + 1)})
    };
    let (start, end) = (place(marked.find('|').unwrap()), place(marked.rfind('|').unwrap()));
    let uri = e.uri(path);
    let all = e.try_ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": {"start": start, "end": end}, "context": {"diagnostics": []}}))?;
    let mut action = all.as_array().unwrap().iter().find(|a| a["title"].as_str().unwrap().contains(title)).ok_or_else(|| format!("only offered: {all:#}"))?.clone();
    if let Some(why) = action["disabled"]["reason"].as_str() {
        return Err(why.to_string());
    }
    if !new_name.is_empty() {
        action["data"]["newName"] = json!(new_name);
    }
    let edit = e.try_ask("codeAction/resolve", action)?["edit"].clone();
    Ok(changed(&e, &edit))
}

fn changed(e: &Engine, edit: &Value) -> std::collections::BTreeMap<String, String> {
    let root = e.uri("") + "/";
    let mut out = std::collections::BTreeMap::new();
    for c in edit["documentChanges"].as_array().into_iter().flatten() {
        let uri = c["textDocument"]["uri"].as_str().or(c["uri"].as_str()).unwrap();
        let path = uri.trim_start_matches(&root);
        let text = match c["kind"] == "create" {
            true => String::new(),
            // A new file has one edit.
            false if out.contains_key(path) => c["edits"][0]["newText"].as_str().unwrap().to_string(),
            false => applied(e, path, edit),
        };
        out.insert(path.to_owned(), text);
    }
    for uri in edit["changes"].as_object().into_iter().flat_map(|c| c.keys()) {
        let path = uri.trim_start_matches(&root);
        out.insert(path.to_owned(), applied(e, path, edit));
    }
    out
}

fn assert_files(now: &std::collections::BTreeMap<String, String>, expected: &[(&str, &str)]) {
    for (path, text) in expected {
        let found = now.get(*path).map_or("(not changed)", String::as_str);
        assert_eq!(found, *text, "{path} is now:\n{found}\n");
    }
    assert_eq!(now.len(), expected.len(), "{now:#?}");
}

#[test]
fn a_class_moves_to_a_new_module() {
    let files = [
        ("pyproject.toml", PROJECT),
        ("shop/__init__.py", "from .cart import Cart\n"),
        ("shop/tax.py", "RATE = 0.2\n"),
        ("shop/cart.py", "\"\"\"Carts.\"\"\"\n\nfrom __future__ import annotations\n\nimport json\nimport os\nfrom typing import TYPE_CHECKING\n\nfrom .tax import RATE\n\nif TYPE_CHECKING:\n    from decimal import Decimal\n\nLIMIT = 3\n\n\n# Holds things.\nclass |Cart:\n    total: Decimal\n\n    def dump(self) -> str:\n        from . import tax\n        return json.dumps([RATE, LIMIT, tax.RATE])\n\n\ndef where():\n    return os.getcwd()\n"),
        ("use.py", "from shop.cart import LIMIT, Cart\nimport shop.cart\n\nshop.cart.Cart, Cart, LIMIT\n"),
        ("test_it.py", "from unittest import mock\n\n@mock.patch(\"shop.cart.Cart\")\ndef test_a(m): ...\n"),
    ];
    let now = refactored("move_class", &files, "Move `Cart`", "shop/core/basket.py").unwrap();
    assert_files(&now, &[
        ("shop/__init__.py", "from .core.basket import Cart\n"),
        ("shop/cart.py", "\"\"\"Carts.\"\"\"\n\nfrom __future__ import annotations\n\nimport os\nfrom typing import TYPE_CHECKING\n\nif TYPE_CHECKING:\n    pass\n\nLIMIT = 3\n\n\ndef where():\n    return os.getcwd()\n"),
        ("shop/core/__init__.py", ""),
        ("shop/core/basket.py", "from __future__ import annotations\n\nimport json\nfrom typing import TYPE_CHECKING\n\nfrom ..cart import LIMIT\nfrom ..tax import RATE\n\nif TYPE_CHECKING:\n    from decimal import Decimal\n\n\n# Holds things.\nclass Cart:\n    total: Decimal\n\n    def dump(self) -> str:\n        from .. import tax\n        return json.dumps([RATE, LIMIT, tax.RATE])\n"),
        ("test_it.py", "from unittest import mock\n\n@mock.patch(\"shop.core.basket.Cart\")\ndef test_a(m): ...\n"),
        ("use.py", "from shop.cart import LIMIT\nfrom shop.core.basket import Cart\nimport shop.cart\nimport shop.core.basket\n\nshop.core.basket.Cart, Cart, LIMIT\n"),
    ]);
}

#[test]
fn a_function_moves_to_a_module_that_uses_it() {
    let files = [
        ("pyproject.toml", PROJECT),
        ("a.py", "import re\n\n\ndef |clean(s):\n    return re.sub(\" \", \"\", s)\n\n\ndef other():\n    return clean(\"x\")\n"),
        ("b.py", "import a\nfrom a import clean, other\n\nWORDS = [clean(\"a b\")]\n\n\ndef more():\n    return a.clean(\"c\"), other()\n"),
    ];
    let why = refactored("move_into", &files, "Move `clean`", "b.py").unwrap_err();
    assert!(why.contains("circular import"), "{why}");
    let files = [files[0], (files[1].0, &files[1].1.replace("return clean(\"x\")", "return 1")), files[2]];
    let now = refactored("move_into2", &files, "Move `clean`", "b").unwrap();
    assert_files(&now, &[
        ("a.py", "def other():\n    return 1\n"),
        ("b.py", "import re\n\nimport a\nfrom a import other\n\n\ndef clean(s):\n    return re.sub(\" \", \"\", s)\n\n\nWORDS = [clean(\"a b\")]\n\n\ndef more():\n    return clean(\"c\"), other()\n"),
    ]);
}

#[test]
fn a_move_of_code_that_would_change_is_refused() {
    let refused = |name: &str, a: &str, b: &str| refactored(name, &[("pyproject.toml", PROJECT), ("a.py", a), ("b.py", b)], "Move ", "b.py").unwrap_err();
    let why = refused("m1", "n = 0\n\ndef |f():\n    global n\n    n += 1\n", "");
    assert!(why.contains("a.py:4") && why.contains("`n`"), "{why}");
    let why = refused("m2", "def |f(): ...\n", "f = 1\n");
    assert!(why.contains("b.py:1 has a `f` already"), "{why}");
    let why = refused("m3", "import json as j\n\ndef |f(): return j\n", "j = 1\n");
    assert!(why.contains("b.py:1 means something else by `j`"), "{why}");
    let why = refused("m4", "from os import *\n\ndef |f(): return getcwd()\n", "");
    assert!(why.contains("`getcwd` may come from"), "{why}");
}

/// Every file that a move changes, afterwards.
fn moved(name: &str, files: &[(&str, &str)], from: &str, to: &str) -> Result<std::collections::BTreeMap<String, String>, String> {
    let mut e = Engine::new(name, files);
    let pair = json!([{"oldUri": e.uri(from), "newUri": e.uri(to)}]);
    let edit = e.try_ask("workspace/willRenameFiles", json!({"files": pair}))?;
    Ok(changed(&e, &edit))
}

#[test]
fn a_module_moves_to_another_package() {
    let files = [
        ("pyproject.toml", "[project]\nname = \"shop\"\nversion = \"1\"\n[project.scripts]\nshop = \"shop.cart:main\"\n"),
        ("shop/__init__.py", "from .cart import Cart\nfrom . import cart, tax\n"),
        ("shop/tax.py", "RATE = 0.2\n"),
        ("shop/cart.py", "from . import tax\nfrom .tax import RATE\n\nclass Cart: ...\n\ndef main():\n    return tax.RATE\n"),
        ("use.py", "import shop.cart\nimport shop.tax\n\nc = shop.cart.Cart()\nr = shop.tax.RATE\n"),
        ("alias.py", "import shop.cart as k\nfrom shop import cart as c, tax\n\nk.Cart, c.Cart, tax.RATE\n"),
        ("inner.py", "def f():\n    from shop import cart\n    return cart.Cart()\n"),
        ("test_it.py", "from unittest import mock\n\nimport shop\n\n@mock.patch(\"shop.cart.Cart\")\ndef test_a(m):\n    shop.cart.main()\n"),
    ];
    let now = moved("move", &files, "shop/cart.py", "shop/core/basket.py").unwrap();
    let expected = [
        ("alias.py", "import shop.core.basket as k\nfrom shop import tax\nfrom shop.core import basket as c\n\nk.Cart, c.Cart, tax.RATE\n"),
        ("inner.py", "def f():\n    from shop.core import basket\n    return basket.Cart()\n"),
        ("pyproject.toml", "[project]\nname = \"shop\"\nversion = \"1\"\n[project.scripts]\nshop = \"shop.core.basket:main\"\n"),
        ("shop/__init__.py", "from .core.basket import Cart\nfrom . import tax\nfrom .core import basket as cart\n"),
        ("shop/cart.py", "from .. import tax\nfrom ..tax import RATE\n\nclass Cart: ...\n\ndef main():\n    return tax.RATE\n"),
        ("shop/core/__init__.py", ""),
        ("test_it.py", "from unittest import mock\n\nimport shop\nimport shop.core.basket\n\n@mock.patch(\"shop.core.basket.Cart\")\ndef test_a(m):\n    shop.core.basket.main()\n"),
        ("use.py", "import shop.core.basket\nimport shop.tax\n\nc = shop.core.basket.Cart()\nr = shop.tax.RATE\n"),
    ];
    for (path, text) in expected {
        assert_eq!(now.get(path).map(String::as_str), Some(text), "{path}");
    }
    assert_eq!(now.len(), expected.len(), "{now:#?}");
}

#[test]
fn a_folder_moves_and_a_module_becomes_a_package() {
    let files = [
        ("pyproject.toml", PROJECT),
        ("app/__init__.py", ""),
        ("app/net/__init__.py", "from .http import get\n"),
        ("app/net/http.py", "from ..log import say\nfrom . import tls\n\ndef get(): say(tls)\n"),
        ("app/net/tls.py", ""),
        ("app/log.py", "from .net import http\n\ndef say(x): http\n"),
        ("main.py", "import app.net.http\nfrom app.net import get\nfrom app import net\n\napp.net.http.get(), net.http, app.log\n"),
    ];
    let now = moved("folder", &files, "app/net", "lib/web").unwrap();
    assert_eq!(now["app/net/http.py"], "from app.log import say\nfrom . import tls\n\ndef get(): say(tls)\n");
    assert_eq!(now["app/log.py"], "from lib.web import http\n\ndef say(x): http\n");
    assert_eq!(now["main.py"], "import lib.web.http\nfrom lib.web import get\nfrom lib import web\nimport app\n\nlib.web.http.get(), web.http, app.log\n");
    assert_eq!(now["lib/__init__.py"], "");
    let now = moved("package", &files, "app/log.py", "app/log/__init__.py").unwrap();
    assert_eq!(now.len(), 1);
    assert_eq!(now["app/log.py"], "from ..net import http\n\ndef say(x): http\n");
}

#[test]
fn a_move_that_would_break_code_is_refused() {
    let files = [("pyproject.toml", PROJECT), ("a/__init__.py", ""), ("a/b.py", "x = 1\n"), ("use.py", "import a.b\n\ndef f(core):\n    return a.b.x\n")];
    let why = moved("taken", &files, "a/b.py", "core/b.py").unwrap_err();
    assert!(why.contains("use.py:1") && why.contains("`core`"), "{why}");
    let why = moved("unnamed", &files, "a/b.py", "a/0b.py").unwrap_err();
    assert!(why.contains("can't import"), "{why}");
}

/// The one file of a project after its signature changed.
fn signed(name: &str, code: &str, to: &str) -> Result<String, String> {
    refactored(name, &[("pyproject.toml", PROJECT), ("a.py", code)], "signature", to).map(|m| m["a.py"].clone())
}

#[test]
fn a_signature_changes_with_its_calls() {
    let now = signed("s1", "def |f(a, b=2, *, c=3): return a, b, c\n\nf(1)\nf(1, 5)\nf(f(1, 2), b=f(3))\nf(b=1, a=2, c=4)\nf(\n    1,\n    2,\n    c=(yield),\n)\n", "b, a, new: int = 7, *, c=3");
    assert_eq!(now.unwrap(), "def f(b, a, new: int = 7, *, c=3): return a, b, c\n\nf(2, 1)\nf(5, 1)\nf(f(2, 3), f(2, 1))\nf(b=1, a=2, c=4)\nf(\n    2,\n    1,\n    c=(yield),\n)\n".replace("f(f(2, 3), f(2, 1))", "f(a=f(2, 1), b=f(2, 3))"));
    // Python works arguments out from left to right.
    let now = signed("s8", "def |f(a, b, c=0): return a\n\ndef x(): return 1\n\nf(x(), x())\nf(x(), 2)\nf(x, x())\nf(x.a, x(), 3)\nf(1, x(), x())\n", "b, a, c=0");
    assert!(now.unwrap().ends_with("\n\nf(a=x(), b=x())\nf(2, x())\nf(x(), x)\nf(a=x.a, b=x(), c=3)\nf(x(), 1, x())\n"));
    // Added parameter with a call value before existing arguments preserves evaluation order too.
    let now = signed("s10", "def |f(a): return a\n\ndef x(): return 1\ndef y(): return 2\n\nf(x())\nf(x.a)\nf(1)\n", "n=y(), a");
    assert!(now.unwrap().ends_with("\n\nf(a=x(), n=y())\nf(a=x.a, n=y())\nf(y(), 1)\n"));
    let now = signed("s11", "def |f(a, /): return a\n\ndef x(): return 1\ndef y(): return 2\n\nf(x())\n", "n=y(), a, /");
    assert!(now.unwrap_err().contains("another order"));
    let now = signed("s9", "def |f(a, b, *c): return a\n\ndef x(): return 1\n\nf(x(), x(), 1)\n", "b, a, *c");
    assert!(now.unwrap_err().contains("another order"));
    let now = signed("s2", "def |f(a, b): return b\n\nf(1, 2)\nf(*[1], b=2)\n", "n=0, b");
    assert!(now.unwrap_err().contains("a.py:4: `*[1]` gives several"));
    let now = signed("s3", "def |f(a, b, *more, k, **kw): return b, more, kw\n\nf(1, 2, 3, k=1, z=2)\nf(1, 2, *[4], k=1, **{})\n", "n=0, b, *more, k, **kw -> int");
    assert!(now.unwrap().ends_with("\n\nf(0, 2, 3, k=1, z=2)\nf(0, 2, *[4], k=1, **{})\n"));
    let now = signed("s6", "def |f(*a): return a\n\nf(), f(1, 2), f(*[1])\n", "new=None, *a");
    assert!(now.unwrap().ends_with("\n\nf(), f(None, 1, 2), f(None, *[1])\n"));
    let now = signed("s7", "def |f(a, *b): return b\n\nf(*[1, 2])\n", "a, new=None, *b");
    assert!(now.unwrap_err().contains("gives several"));
    let now = signed("s5", "def |f(a, b=1): return b\n\nf(**{})\n", "b=1");
    assert!(now.unwrap_err().contains("`**` may give"));
    let now = signed("s4", "def |f(a, b, *more, k): return b, more\n\nf(1, 2, 3, k=1)\nf((x for x in []), 2, *[4], k=1)\n", "b, a: int, *more, k -> int");
    assert!(now.unwrap().ends_with("\n\nf(2, 1, 3, k=1)\nf(2, (x for x in []), *[4], k=1)\n"));
}

#[test]
fn a_signature_changes_in_overrides_and_constructors() {
    let code = "class A:\n    def |go(self, x, y): return x\n\nclass B(A):\n    def go(self, first, y, z=1): return super().go(first, y)\n\nclass C(A):\n    def go(self, *args): return super().go(*args)\n\ndef use(b: B, c: C, u):\n    b.go(1, 2)\n    c.go(1, y=2)\n    A.go(b, 1, 2)\n    u.go(1, 2)\n";
    let now = signed("o1", code, "y, x").unwrap_err();
    assert!(now.contains("a.py:8: `*args` gives several"), "{now}");
    let code = code.replace("super().go(*args)", "None");
    assert_eq!(signed("o2", &code, "y, x").unwrap(), "class A:\n    def go(self, y, x): return x\n\nclass B(A):\n    def go(self, y, first, z=1): return super().go(y, first)\n\nclass C(A):\n    def go(self, *args): return None\n\ndef use(b: B, c: C, u):\n    b.go(2, 1)\n    c.go(2, 1)\n    A.go(b, 2, 1)\n    u.go(1, 2)\n".replace("c.go(2, 1)", "c.go(x=1, y=2)"));
    let code = "class A:\n    def |__init__(self, x, y=1): self.x = x\n\n    @classmethod\n    def make(cls): return cls(1)\n\nclass B(A): ...\n\nclass C(A):\n    def __init__(self): super().__init__(1, 2)\n\nA(1), B(1, 2), C(), isinstance(1, A)\n";
    assert_eq!(signed("o3", code, "size=0, x").unwrap(), "class A:\n    def __init__(self, size, x): self.x = x\n\n    @classmethod\n    def make(cls): return cls(0, 1)\n\nclass B(A): ...\n\nclass C(A):\n    def __init__(self): super().__init__(0, 1)\n\nA(0, 1), B(0, 1), C(), isinstance(1, A)\n");
}

#[test]
fn an_override_keeps_its_own_types() {
    let files = [
        ("a.py", "import typing as t\n\nclass A:\n    def |go(self, x: t.Any) -> t.Any: return x\n"),
        ("b.py", "from a import A\n\nclass B(A):\n    def go(self, x): return 1\n"),
        ("c.py", "from a import A\n\nclass C(A):\n    def go(self, x: int) -> int: return 1\n"),
    ];
    let now = refactored("o4", &files, "ignature", "self, x: t.Any, y: t.Any = 0 -> t.Any").unwrap();
    assert_eq!(now["a.py"], "import typing as t\n\nclass A:\n    def go(self, x: t.Any, y: t.Any = 0) -> t.Any: return x\n");
    assert_eq!(now["b.py"], "from a import A\n\nclass B(A):\n    def go(self, x, y=0): return 1\n");
    assert_eq!(now["c.py"], "from a import A\nimport typing as t\n\nclass C(A):\n    def go(self, x: int, y: t.Any = 0) -> int: return 1\n");
}

#[test]
fn an_override_that_takes_the_rest_stays() {
    let code = "class A:\n    def |go(self, a: int, b='x', *, c=1): ...\n\nclass B(A):\n    def go(self, a, *args, **kw): ...\n";
    let now = signed("rest1", code, "self, a: int, b='x', d=2, *, c=1, e=3").unwrap();
    assert_eq!(now, code.replace('|', "").replace("b='x', *, c=1", "b='x', d=2, *, c=1, e=3"));
    let why = signed("rest2", code, "self, b='x', a: int = 0, *, c=1").unwrap_err();
    assert!(why.contains("a.py:5: this override takes the rest"), "{why}");
}

#[test]
fn a_signature_that_others_rely_on_is_refused() {
    let refused = |name: &str, code: &str, to: &str| signed(name, code, to).unwrap_err();
    let why = refused("r1", "def |f(a): return a\n\nmap(f, [1])\n", "a, b");
    assert!(why.contains("a.py:3: `f` is not called there but handed on"), "{why}");
    assert!(signed("r2", "def |f(a): return a\n\nmap(f, [1])\n", "a, b=1").is_ok());
    let why = refused("r3", "import json\nclass E(json.JSONEncoder):\n    def |default(self, o): return 1\n", "o, more");
    assert!(why.contains("is not part of the project"), "{why}");
    let why = refused("r4", "def |f(a, b): return a\n", "b");
    assert!(why.contains("a.py:1: `a` is still used"), "{why}");
    let why = refused("r5", "def |f(a): return a\n\nf(1)\n", "a, b");
    assert!(why.contains("what should be passed for `b`"), "{why}");
}

/// The one file after the extraction of what stands between `|` and `|`.
fn extracted(name: &str, title: &str, code: &str, to: &str) -> Result<String, String> {
    refactored(name, &[("pyproject.toml", PROJECT), ("a.py", code)], title, to).map(|m| m["a.py"].clone())
}

#[test]
fn code_becomes_a_function() {
    let f = |n: &str, code: &str| extracted(n, if code.starts_with("class") { "Extract to a method" } else { "Extract to a function" }, code, "part");
    let now = f("e1", "def f(a: int, b):\n    total = 0\n|    for i in range(a):\n        # Adds.\n        total += i * b\n    text = \"\"\"x\n  y\"\"\"\n|    return total, text\n").unwrap();
    assert_eq!(now, "def part(a: int, total, b) -> None:\n    for i in range(a):\n        # Adds.\n        total += i * b\n    text = \"\"\"x\n  y\"\"\"\n    return total, text\n\n\ndef f(a: int, b):\n    total = 0\n    total, text = part(a, total, b)\n    return total, text\n".replace(" -> None", ""));
    let now = f("e2", "class A:\n    def f(self, x):\n        |if x:\n            return self.y\n        raise ValueError(x)|\n\n    def g(self): ...\n").unwrap();
    assert_eq!(now, "class A:\n    def f(self, x):\n        return self.part(x)\n\n    def part(self, x):\n        if x:\n            return self.y\n        raise ValueError(x)\n\n    def g(self): ...\n");
    let now = f("e3", "async def f(xs):\n    return [|await x.get(1)| for x in xs]\n").unwrap();
    assert_eq!(now, "async def part(x):\n    return await x.get(1)\n\n\nasync def f(xs):\n    return [(await part(x)) for x in xs]\n");
    let now = f("e4", "n = 0\n\ndef f():\n    global n\n    |n += 1|\n    return n\n").unwrap();
    assert_eq!(now, "n = 0\n\ndef part():\n    global n\n    n += 1\n\n\ndef f():\n    global n\n    part()\n    return n\n");
    let now = f("e5", "def f(x):\n    if x:\n        y = 1\n        |yield y\n        y = 2|\n    print(y)\n").unwrap();
    assert_eq!(now, "def part(y):\n    yield y\n    y = 2\n    return y\n\n\ndef f(x):\n    if x:\n        y = 1\n        y = yield from part(y)\n    print(y)\n");
    let own = |head: &str| format!("{head}class A:\n    @classmethod\n    def f(cls, x: str) -> None:\n        a = A()\n        |print(a.b, x)|\n");
    let now = extracted("e9", "Extract to a method", &own(""), "part").unwrap();
    assert!(now.contains("def part(a, x: str) -> None:"), "{now}");
    let now = extracted("e10", "Extract to a method", &own("from __future__ import annotations\n"), "part").unwrap();
    assert!(now.contains("def part(a: A, x: str) -> None:"), "{now}");
    let inner = "class A:\n    def f(self, x):\n        class B:\n            def g(self):\n                |return x|\n\n        return B()\n";
    let now = extracted("e11", "Extract to a method", inner, "part").unwrap();
    assert_eq!(now, "class A:\n    def f(self, x):\n        class B:\n            def g(self):\n                return self.part()\n\n            @staticmethod\n            def part():\n                return x\n\n        return B()\n");
    let why = f("e6", "def f(xs):\n    for x in xs:\n        |if x: break|\n").unwrap_err();
    assert!(why.contains("a.py:3: `break` leaves a loop"), "{why}");
    let why = f("e7", "def f(x):\n    |if x: return 1|\n    return 2\n").unwrap_err();
    assert!(why.contains("a.py:2: `return` ends"), "{why}");
    let why = f("e8", "def f(x):\n    |if x: y = 1|\n    return y\n").unwrap_err();
    assert!(why.contains("`y` gets a value only at times"), "{why}");
}

#[test]
fn a_value_gets_a_name() {
    let v = |n: &str, code: &str| extracted(n, "Extract to a variable", code, "v");
    assert_eq!(v("v1", "def f(a):\n    return g(|(a + 1)| * 2)\n").unwrap(), "def f(a):\n    v = a + 1\n    return g(v * 2)\n");
    assert_eq!(v("v2", "def f(a):\n    if a and |a.b|:\n        pass\n").unwrap(), "def f(a):\n    if a and (v := a.b):\n        pass\n");
    assert_eq!(v("v3", "def f(a):\n    |a.b()|\n").unwrap(), "def f(a):\n    v = a.b()\n");
    let why = v("v4", "f = lambda a: |a + 1|\n").unwrap_err();
    assert!(why.contains("when the lambda is called"), "{why}");
    let all = extracted("v5", "for all 2 places", "def f(a):\n    x = |a + 1|\n    if x:\n        return a + 1\n    a = 2\n    return a + 1\n", "v");
    assert!(all.is_err());
    let all = extracted("v6", "for all 2 places", "def f(a):\n    x = |a + 1|\n    if x:\n        return a + 1\n", "v").unwrap();
    assert_eq!(all, "def f(a):\n    v = a + 1\n    x = v\n    if x:\n        return v\n");
    let c = extracted("v7", "constant", "import re\n\n\n# Waits.\ndef f(a):\n    return a * |60|\n", "MINUTE").unwrap();
    assert_eq!(c, "import re\n\n\nMINUTE = 60\n\n\n# Waits.\ndef f(a):\n    return a * MINUTE\n");
    let p = extracted("v8", "parameter", "def f(a, *b) -> int:\n    return a * |60|\n\nf(1, 2)\n", "times").unwrap();
    assert_eq!(p, "def f(a, *b, times=60) -> int:\n    return a * times\n\nf(1, 2)\n");
}

#[test]
fn a_variable_goes_where_it_is_read() {
    let v = |n: &str, code: &str| extracted(n, "Inline the variable", code, "");
    assert_eq!(v("i1", "def f(a):\n    |b = a + 1\n    return b * 2, [b]\n").unwrap(), "def f(a):\n    return (a + 1) * 2, [a + 1]\n");
    assert_eq!(v("i2", "def f(a):\n    b = a.c()\n    if |b:\n        a.d()\n").unwrap(), "def f(a):\n    if a.c():\n        a.d()\n");
    let why = v("i3", "def f(a):\n    |b = a.c\n    a.d()\n    return b\n").unwrap_err();
    assert!(why.contains("a.py:3: what happens there"), "{why}");
    let why = v("i4", "def f(a):\n    |b = a\n    a = 2\n    return b\n").unwrap_err();
    assert!(why.contains("a.py:3: `a` gets another value"), "{why}");
    let why = v("i5", "def f(a):\n    |b = a()\n    return b, b\n").unwrap_err();
    assert!(why.contains("2 times"), "{why}");
    let why = v("i6", "def f(a):\n    |b = \"x\"\n    return f\"{b}\"\n").unwrap_err();
    assert!(why.contains("can't stand in the string"), "{why}");
}

#[test]
fn a_function_goes_where_it_is_called() {
    let files = [
        ("pyproject.toml", PROJECT),
        ("a.py", "import json\n\n\ndef |area(w, h=2):\n    \"\"\"Doc.\"\"\"\n    return w * h + len(json.dumps(w))\n\n\ndef other(x):\n    return -area(x + 1 if x else 2), area(h=x, w=3)\n"),
        ("b.py", "from a import area, other\n\nprint(area(2), other)\n"),
    ];
    let why = refactored("j1", &files, "Inline `area`", "").unwrap_err();
    assert!(why.contains("a.py:10: `x + 1 if x else 2` would be computed 2 times"), "{why}");
    let files = [files[0], (files[1].0, &files[1].1.replace("x + 1 if x else 2", "x")), files[2]];
    let now = refactored("j2", &files, "Inline `area`", "").unwrap();
    assert_files(&now, &[
        ("a.py", "import json\n\n\ndef other(x):\n    return -(x * 2 + len(json.dumps(x))), 3 * x + len(json.dumps(3))\n".replace(", 3 * x + len(json.dumps(3))", ", (3 * x + len(json.dumps(3)))").as_str()),
        ("b.py", "from a import other\nimport json\n\nprint(2 * 2 + len(json.dumps(2)), other)\n"),
    ]);
    let one = |n: &str, code: &str| extracted(n, "Inline `go`", code, "");
    let now = one("j3", "class A:\n    def |go(self, xs, n=1):\n        total = 0\n        for x in xs:\n            # Adds.\n            total += x * self.k\n        n += 1\n        return total + n\n\n    def use(self, total):\n        if total:\n            y = self.go([total])\n            return y\n").unwrap();
    assert_eq!(now, "class A:\n    def use(self, total):\n        if total:\n            xs = [total]\n            n = 1\n            total_2 = 0\n            for x in xs:\n                # Adds.\n                total_2 += x * self.k\n            n += 1\n            y = total_2 + n\n            return y\n");
    let why = one("j4", "def |go(a):\n    print(a)\n    return a\n\nx = go(1) + 1\n").unwrap_err();
    assert!(why.contains("a.py:5: its code is more than one expression"), "{why}");
    let why = one("j5", "def |go(a): return a\n\nmap(go, [])\n").unwrap_err();
    assert!(why.contains("a.py:3: `go` is not called there"), "{why}");
    let now = one("j6", "from json import dumps\n\ndef use(a):\n    x = dumps(a)\n    go(x)\n\ndef |go(a):\n    from json import loads as dumps\n    from json import load\n    print(dumps(a), load)\n").unwrap();
    assert_eq!(now, "from json import dumps\n\ndef use(a):\n    x = dumps(a)\n    from json import loads as dumps_2\n    from json import load\n    print(dumps_2(x), load)\n");
    let now = one("j7", "def use(load):\n    go(load)\n\ndef |go(a):\n    from json import load, dumps\n    import json\n    print(load, dumps, a)\n").unwrap();
    assert!(now.contains("    from json import load as load_2, dumps\n    import json\n    print(load_2, dumps, load)\n"), "{now}");
    let why = one("j8", "class A:\n    def |go(self): return 1\n").unwrap_err();
    assert!(why.contains("nothing in the project calls `go`"), "{why}");
}

#[test]
fn members_move_between_classes() {
    let code = "class A:\n    k = 1\n\n    def go(self): ...\n\n\nclass B(A):\n    n = 2\n\n    # Runs.\n    def |go(self):\n        return self.k\n\n    def last(self):\n        return self.n\n\n\nclass C(A):\n    pass\n";
    let now = extracted("p1", "Pull `go` up into `A`", code, "").unwrap();
    assert_eq!(now, "class A:\n    k = 1\n\n    # Runs.\n    def go(self):\n        return self.k\n\n\nclass B(A):\n    n = 2\n\n    def last(self):\n        return self.n\n\n\nclass C(A):\n    pass\n");
    let why = extracted("p2", "Pull `last`", &code.replace('|', "").replace("def last", "def |last"), "").unwrap_err();
    assert!(why.contains("a.py:15: `self.n` belongs to `B`"), "{why}");
    let now = extracted("p3", "Push `k` down", "class A:\n    |k = 1\n\n\nclass B(A):\n    def f(self): return self.k\n\n\nclass C(A): ...\n", "").unwrap();
    assert_eq!(now, "class A:\n    pass\n\n\nclass B(A):\n    def f(self): return self.k\n    k = 1\n\n\nclass C(A): \n    k = 1\n".replace("self.k\n    k", "self.k\n\n    k"));
    let why = extracted("p4", "Push `k` down", "class A:\n    |k = 1\n\nclass B(A): ...\n\nA().k\n", "").unwrap_err();
    assert!(why.contains("a.py:6: `k` is used on `A` itself"), "{why}");
    let now = extracted("p9", "Extract a superclass", "class A(dict):\n    def |get(self, k):\n        def inner(): return super(A, self).get(k)\n        return inner()\n", "Base").unwrap();
    assert!(now.starts_with("class Base(dict):\n    def get(self, k):\n        def inner(): return super(Base, self).get(k)\n"), "{}", now);
    let now = extracted("p10", "Extract a superclass", "class A(dict):\n    def |get(self, k): return 1\n    def two(self): return super().get(2)\n", "Base").unwrap_err();
    assert!(now.contains("a.py:3: `super().get` would find"), "{now}");
    let now = extracted("p5", "Extract a superclass", "class A(dict):\n    x = 1\n\n    def |f(self) -> int: return 1\n", "Base").unwrap();
    assert_eq!(now, "class Base(dict):\n    def f(self) -> int: return 1\n\n\nclass A(Base):\n    x = 1\n");
    let now = extracted("p6", "Extract a protocol", "class A(dict):\n    async def |f(self, a: int) -> int: return 1\n", "Can").unwrap();
    assert_eq!(now, "from typing import Protocol\n\nclass Can(Protocol):\n    async def f(self, a: int) -> int: ...\n\n\nclass A(dict):\n    async def f(self, a: int) -> int: return 1\n");
}

#[test]
fn only_what_nothing_uses_is_deleted() {
    let files = [("pyproject.toml", PROJECT), ("a.py", "def |f(): return f\n\n\ndef g(): ...\n"), ("b.py", "from a import f, g\n")];
    let now = refactored("d1", &files, "Delete `f`", "").unwrap();
    assert_files(&now, &[("a.py", "def g(): ...\n"), ("b.py", "from a import g\n")]);
    let why = refactored("d2", &[files[0], files[1], ("b.py", "from a import f\n\nf()\n")], "Delete `f`", "").unwrap_err();
    assert!(why.contains("b.py:3"), "{why}");
    let why = refactored("d3", &[files[0], files[1], ("b.py", "import a\n\ngetattr(a, 'f')\n")], "Delete `f`", "").unwrap_err();
    assert!(why.contains("b.py:3"), "{why}");
}

fn actions(e: &mut Engine, path: &str, only: &str) -> Vec<Value> {
    let uri = e.uri(path);
    let found = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    let mut out = Vec::new();
    for d in found["items"].as_array().unwrap() {
        let r = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": d["range"], "context": {"diagnostics": [d], "only": [only]}}));
        out.extend(r.as_array().unwrap().iter().cloned());
    }
    out
}

/// `libs/core` and `libs/app`, which uses it. Both have a package `tests`, and `app` its own environment.
#[test]
fn projects_of_a_repository_know_each_other() {
    let app = "from core.tools import Tool, make\nfrom tests.helper import of_app\nimport installed\n\nclass Mine(Tool): ...\n\nmake(1), of_app(), installed.there, installed.gone\n";
    let docs = "def f():\n    \"\"\"See [`make`][core.tools.make].\"\"\"  # not `core.tools.maker`, core.tools.make\n    patch(\"core.tools.make.cache\")\n";
    let files = [
        ("libs/core/pyproject.toml", "[project]\nname = \"core\"\nversion = \"1\"\nrequires-python = \">=3.10\"\n"),
        ("libs/core/core/__init__.py", ""),
        ("libs/core/core/tools.py", "class Tool: ...\n\ndef make(x): ...\n"),
        ("libs/core/tests/__init__.py", ""),
        ("libs/core/tests/helper.py", "def of_core(): ...\n"),
        ("libs/core/tests/test_a.py", "from tests.helper import of_core\nfrom .helper import of_core as same\n\nof_core(), same()\n"),
        ("libs/app/pyproject.toml", "[project]\nname = \"app\"\nversion = \"1\"\n[tool.mypy]\n"),
        ("libs/app/.venv/pyvenv.cfg", "home = /usr/bin\n"),
        ("libs/app/.venv/lib/python3.12/site-packages/installed.py", "there = 1\n"),
        ("libs/app/src/app/__init__.py", ""),
        ("libs/app/src/app/main.py", app),
        ("libs/app/src/app/docs.py", docs),
        ("libs/app/tests/__init__.py", ""),
        ("libs/app/tests/helper.py", "def of_app(): ...\n"),
        ("libs/app/tests/test_a.py", "from tests.helper import of_app\nfrom tests.helper import of_core\n\nof_app(), of_core\n"),
    ];
    let mut e = Engine::new("repository", &files);
    for path in ["libs/core/tests/test_a.py", "libs/core/core/tools.py"] {
        assert_eq!(e.found(&[path], 1), Vec::<String>::new(), "{path}");
    }
    assert_eq!(e.found(&["libs/app/tests/test_a.py"], 1), ["libs/app/tests/test_a.py:2: Module `tests.helper` has no member `of_core`"]);
    let uri = e.uri("libs/core/core/tools.py");
    let edit = e.ask("textDocument/rename", json!({"textDocument": {"uri": uri}, "position": {"line": 2, "character": 4}, "newName": "build"}));
    let now = changed(&e, &edit);
    assert_eq!(now["libs/app/src/app/main.py"], app.replace("make", "build"));
    assert_eq!(now["libs/app/src/app/docs.py"], docs.replace("tools.make", "tools.build").replace("[`make`]", "[`build`]").replace("buildr", "maker"));
}

/// Each project has its own environment, with the same library in them, or one that is older.
#[test]
fn environments_of_a_repository_share_a_library() {
    let lib = "class Meta(type): ...\nclass Model(metaclass=Meta): ...\n";
    let app = "from core.tools import Tool\nfrom lib import Model\n\nclass Mine(Tool, Model): ...\n";
    let main = |name: &str| (format!("libs/{name}/pyproject.toml"), format!("[project]\nname = \"{name}\"\nversion = \"1\"\n"));
    let environment = |name: &str, version: &str| [
        (format!("libs/{name}/.venv/pyvenv.cfg"), "home = /usr/bin\n".to_string()),
        (format!("libs/{name}/.venv/lib/python3.12/site-packages/lib/__init__.py"), lib.to_string()),
        (format!("libs/{name}/.venv/lib/python3.12/site-packages/lib-{version}.dist-info/METADATA"), format!("Name: lib\nVersion: {version}\n")),
    ];
    let mut files = vec![main("core"), ("libs/core/core/__init__.py".into(), String::new()), ("libs/core/core/tools.py".into(), "from lib import Model\n\nclass Tool(Model): ...\n".into())];
    files.extend(environment("core", "1.0"));
    for name in ["same", "older", "without"] {
        files.push(main(name));
        files.push((format!("libs/{name}/{name}/__init__.py"), app.to_string()));
    }
    files.extend(environment("same", "1.0"));
    files.extend(environment("older", "0.9"));
    let mut e = Engine::new("environments", &files.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect::<Vec<_>>());
    for (name, from) in [("same", "core"), ("older", "older"), ("without", "core")] {
        let path = format!("libs/{name}/{name}/__init__.py");
        assert_eq!(e.found(&[&path], 1), Vec::<String>::new(), "{path}");
        let defined = e.at("textDocument/definition", &path, &app.replace("class Mine(Tool, Model)", "class Mine(Tool, |Model)"));
        assert!(defined.to_string().contains(&format!("libs/{from}/.venv/")), "{name}: {defined}");
    }
}

#[test]
fn what_a_stub_leaves_out_is_found_in_its_module() {
    let files = [("a.py", "def _go(x): return x\n\ndef pub(x): return _go(x)\n"), ("a.pyi", "def pub(x: int) -> int: ...\n"), ("b.py", "import a\nfrom a import _go\n\n_go(1)\na._go(2)\n")];
    let now = renamed("left_out", &[files[1], files[2], ("a.py", &files[0].1.replace("def _go", "def |_go"))], "_run").unwrap();
    assert_eq!(now["b.py"], files[2].1.replace("_go", "_run"));
    assert_eq!(now["a.py"], files[0].1.replace("_go", "_run"));
}

#[test]
fn a_rename_reaches_stubs_and_metaclasses() {
    let stub = ("m.pyi", "from typing import overload\n\n@overload\ndef f(size: int) -> int: ...\n@overload\ndef f(size: str) -> str: ...\n\nclass A:\n    def go(self, size: int) -> int: ...\n");
    let of = ("m.py", "def f(size): return size\n\nclass A:\n    def go(self, size): return size\n");
    let user = ("b.py", "from m import A, f\n\nf(size=1)\nA().go(size=2)\n");
    let now = renamed("s_stub", &[stub, user, (of.0, &of.1.replace("f(size", "f(|size"))], "width").unwrap();
    assert_eq!(now["m.pyi"], stub.1.replacen("size", "width", 2));
    assert_eq!(now["b.py"], user.1.replacen("size", "width", 1));
    let now = refactored("s_sig", &[("pyproject.toml", PROJECT), stub, user, (of.0, &of.1.replace("def go", "def |go"))], "signature", "size, x=1").unwrap();
    assert_eq!(now["m.pyi"], stub.1.replace("self, size: int", "self, size: int, x=1"));
    let a = "def |make_one(): return 1\n\nx = make_one()\n";
    let why = refactored("s_quoted", &[("pyproject.toml", PROJECT), ("a.py", a), ("b.py", "for n in ('make_one',): print(n)\n")], "Inline `make_one`", "").unwrap_err();
    assert!(why.contains("b.py:1: a string names it"), "{why}");
    let mut e = Engine::new("s_refs", &[("pyproject.toml", PROJECT), stub, user, ("m.py", of.1)]);
    for at in ["def |f(", "def |go("] {
        let marked = of.1.replacen(&at.replace('|', ""), at, 1);
        let items = e.at("textDocument/prepareCallHierarchy", "m.py", &marked);
        assert_eq!(e.ask("callHierarchy/incomingCalls", json!({"item": items[0]})).as_array().unwrap().len(), 1, "{at}");
        let (offset, line) = (marked.find('|').unwrap(), marked[..marked.find('|').unwrap()].matches('\n').count());
        let character = offset - marked[..offset].rfind('\n').map_or(0, |i| i + 1);
        let refs = e.ask("textDocument/references", json!({"textDocument": {"uri": e.uri("m.py")}, "position": {"line": line, "character": character}, "context": {"includeDeclaration": false}}));
        assert!(refs.as_array().unwrap().iter().any(|r| r["uri"].as_str().unwrap().ends_with("b.py")), "{at} {refs}");
    }
    // An override that has the new parameter already.
    let a = "class A:\n    def |go(self): ...\n\nclass B(A):\n    def go(self, x=1): ...\n";
    let why = refactored("s_twice", &[("pyproject.toml", PROJECT), ("a.py", a)], "signature", "x=1").unwrap_err();
    assert!(why.contains("a.py:5: `x` is a parameter there already"), "{why}");
    let a = "class Meta(type):\n    def __init__(cls, *a):\n        cls.hooks = 1\n\nclass A(metaclass=Meta):\n    |hooks: int\n    def go(self): return self.hooks\n";
    let now = renamed("s_meta", &[("a.py", a)], "ways").unwrap();
    assert_eq!(now["a.py"], a.replace('|', "").replace("hooks", "ways"));
}

#[test]
fn a_class_whose_decorator_is_unknown_is_still_a_class() {
    let a = "import nothere\n\n@nothere.mark()\nclass |Base:\n    def go(self): ...\n\nclass Child(Base): ...\n";
    let b = "import a\nfrom a import Base as B\n\nclass X(a.Base): ...\n\nclass Y(B):\n    def go(self): ...\n";
    let c = "import a\n\nOther = a.Base\n";
    let d = "import c\n\nclass Z(c.Other): ...\n";
    let mut e = Engine::new("decorated", &[("pyproject.toml", PROJECT), ("a.py", ""), ("b.py", b), ("c.py", c), ("d.py", d)]);
    let items = e.at("textDocument/prepareTypeHierarchy", "a.py", a);
    let found = e.ask("typeHierarchy/subtypes", json!({"item": items[0]}));
    let mut names: Vec<&str> = found.as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["Child", "X", "Y", "Z"]);
    let items = e.at("textDocument/prepareTypeHierarchy", "b.py", &b.replace("class Y", "class |Y"));
    assert_eq!(e.ask("typeHierarchy/supertypes", json!({"item": items[0]}))[0]["name"], "Base");
    let now = e.at("textDocument/rename", "b.py", &b.replace("def go", "def |go"));
    assert_eq!(changed(&e, &now).len(), 2);
}

/// The tutorial of Flask, which is a project of its own below the one of Flask.
#[test]
fn a_module_of_an_example_moves_for_its_own_tests_and_the_documentation() {
    let test = "from tests.helper import f\nfrom flaskr.db import get\n\npatch('flaskr.db.get')\n";
    let docs = "In ``flaskr/db.py``::\n\n    from flaskr.db import get\n";
    let files = [
        ("pyproject.toml", "[project]\nname = \"flask\"\n"),
        ("src/flask/__init__.py", ""),
        ("tests/__init__.py", ""),
        ("tests/helper.py", "def f(): ...\n"),
        ("tests/test_a.py", "from tests.helper import f\n"),
        ("docs/tutorial.rst", docs),
        ("examples/tutorial/pyproject.toml", "[project]\nname = \"flaskr\"\n"),
        ("examples/tutorial/flaskr/__init__.py", "from . import db\n"),
        ("examples/tutorial/flaskr/db.py", "def get(): ...\n"),
        ("examples/tutorial/tests/__init__.py", ""),
        ("examples/tutorial/tests/helper.py", "def f(): ...\n"),
        ("examples/tutorial/tests/test_db.py", test),
    ];
    let mut e = Engine::new("example", &files);
    let mut moved = |from: &str, to: &str| {
        let pair = json!([{"oldUri": e.uri(from), "newUri": e.uri(to)}]);
        let edit = e.ask("workspace/willRenameFiles", json!({"files": pair}));
        changed(&e, &edit)
    };
    let now = moved("examples/tutorial/flaskr/db.py", "examples/tutorial/flaskr/data.py");
    assert_eq!(now["examples/tutorial/tests/test_db.py"], test.replace("flaskr.db", "flaskr.data"));
    assert_eq!(now["docs/tutorial.rst"], docs.replace("flaskr.db", "flaskr.data").replace("flaskr/db", "flaskr/data"));
    // Both have a `tests.helper`.
    let now = moved("tests/helper.py", "tests/helping.py");
    assert_eq!(now.keys().collect::<Vec<_>>(), ["tests/test_a.py"]);
    let now = moved("examples/tutorial/tests/helper.py", "examples/tutorial/tests/helping.py");
    assert_eq!(now.keys().collect::<Vec<_>>(), ["examples/tutorial/tests/test_db.py"]);
}

#[test]
fn a_large_project_is_checked_in_parts() {
    let modules: Vec<(String, String)> = (0..60).map(|n| (format!("shop/m{n}.py"), format!("from shop.m{} import C as B\n\nclass C(B):\n    def f{n}(self): return self.f0()\n\nC().f0().gone{n}\n", n / 2))).collect();
    let mut files = vec![("pyproject.toml", PROJECT), ("shop/__init__.py", "")];
    files.extend(modules.iter().skip(1).map(|(p, t)| (p.as_str(), t.as_str())));
    files.push(("shop/m0.py", "class C:\n    def f0(self) -> int: return 1\n"));
    let paths: Vec<&str> = files.iter().map(|(p, _)| *p).filter(|p| p.ends_with(".py")).collect();
    let mut e = Engine::new("whole", &files);
    let whole = e.found(&paths, 1);
    assert!(whole.len() >= 59, "{whole:?}");
    let mut e = Engine::with("parts", &files, &[("SEMADEX_PYTHON_MB", "1")]);
    assert_eq!(e.found(&paths, 1), whole);
    // The next time, only what may have changed is checked again.
    let uris: Vec<String> = paths.iter().map(|p| e.uri(p)).collect();
    let mut known: std::collections::BTreeMap<String, (String, Vec<String>)> = Default::default();
    let mut ask = |e: &mut Engine| {
        let previous: Vec<Value> = known.iter().map(|(u, (id, _))| json!({"uri": u, "value": id})).collect();
        let r = e.ask("workspace/diagnostic", json!({"previousResultIds": previous, "files": uris}));
        let mut again = 0;
        for f in r["items"].as_array().unwrap().iter().filter(|f| f["kind"] == "full") {
            again += 1;
            known.insert(f["uri"].as_str().unwrap().to_string(), (f["resultId"].as_str().unwrap().to_string(), lines(&f["items"], 1)));
        }
        (again, known.values().flat_map(|(_, l)| l.clone()).collect::<Vec<_>>())
    };
    assert_eq!(ask(&mut e).1.len(), whole.len());
    assert_eq!(ask(&mut e).0, 0);
    let now = "class C:\n    def f0(self): return self\n    gone2 = gone3 = 1\n";
    e.change("shop/m0.py", now);
    let after = ask(&mut e).1;
    let mut fresh = Engine::new("fresh", &files);
    fresh.change("shop/m0.py", now);
    let expected = fresh.found(&paths, 1);
    assert_eq!(after.len(), expected.len());
    assert!(after.len() < whole.len(), "{after:?}");
}

#[test]
fn without_an_environment_nobody_knows_what_is_installed() {
    let code = "import django, sqlparse, jsno\nimport shop.gone\n";
    let needs = "[project]\nname = \"a\"\nversion = \"1\"\ndependencies = [\"django\"]\n[tool.ruff]\nrequired-version = \">=99\"\n";
    let mut e = Engine::new("no_environment", &[("pyproject.toml", needs), ("a.py", code), ("shop/__init__.py", "")]);
    let found = e.found(&["a.py", "pyproject.toml"], 1);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].contains("jsno") && found[1].contains("shop.gone"), "{found:?}");
    let warned = e.found(&["a.py"], 2);
    assert!(warned.iter().any(|w| w.contains("`sqlparse`: it isn't installed, and this project has no environment here")), "{warned:?}");
}

#[test]
fn tasks_go_by_the_settings_of_each_project() {
    let library = "[project]\nname = \"core\"\nversion = \"1\"\n[build-system]\nrequires = []\n";
    let helper = |name: &str| format!("from tests import conf_{name}\n\ndef help_{name}(): ...\n");
    let (a, b) = (helper("a"), helper("b"));
    let files = [
        ("core/pyproject.toml", library), ("core/core/__init__.py", ""),
        ("core/core/tools.py", "from pyd import build\n\nclass _Base:\n    def drawn(self): ...\n    def _hid(self): ...\n\nclass View(_Base):\n    def paint(self): ...\n    def _own(self): ...\n\nclass Config:\n    alone = 1\n\ndef offered(): return build(config=Config)\n\ndef used(): ...\n\ndef _unused(): ...\n"),
        ("core/tests/__init__.py", ""), ("core/tests/helper.py", a.as_str()), ("core/tests/conf_a.py", ""), ("core/tests/test_a.py", "from tests.helper import help_a\n\ndef test_a(): help_a()\n"),
        ("app/pyproject.toml", "[project]\nname = \"app\"\nversion = \"1\"\n"),
        ("app/app.py", "from core.tools import used\n\ndef lonely(): ...\n\nif __name__ == '__main__': used()\n"),
        ("app/tests/__init__.py", ""), ("app/tests/helper.py", b.as_str()), ("app/tests/conf_b.py", "import tests.helper\n"), ("app/tests/test_b.py", "from tests.helper import help_b\nimport app\n\ndef test_b(): help_b()\n"),
    ];
    let r = asked("projects", &files, "unused", &[]);
    let names: Vec<&str> = r["data"]["unused"].as_array().unwrap().iter().map(|u| u["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["lonely", "_Base._hid", "View._own", "_unused"], "{r:#}");
    let r = asked("projects2", &files, "affected-tests", &["app/tests/helper.py"]);
    let text = r["text"].as_str().unwrap();
    assert!(text.contains("test_b") && !text.contains("test_a"), "{text}");
    let r = asked("projects3", &files, "import-cycles", &[]);
    let text = r["text"].as_str().unwrap();
    assert!(text.contains("tests.conf_b") && !text.contains("core/tests"), "{text}");
}

#[test]
fn says_which_name_was_meant() {
    let code = "from collections import OrderdDict\nimport os.paht\n\ndef total(items): return items\n\nclass Item:\n    def __init__(self, count=1): self.price = count\n\ntotl([1])\nItem().prcie\nItem(cuont=2)\n[].apend(1)\nmaht.pi\nmath.pi\n";
    let mut e = Engine::new("meant", &[("pyproject.toml", PROJECT), ("a.py", code)]);
    e.open("a.py");
    let found = e.found(&["a.py"], 1);
    let meant = |line: usize| found.iter().find(|f| f.starts_with(&format!("a.py:{line}: "))).and_then(|f| f.split_once("Did you mean ")).map(|(_, m)| m);
    let all: Vec<_> = [1, 2, 9, 10, 11, 12, 13, 14].map(meant).to_vec();
    assert_eq!(all, [Some("`OrderedDict`?"), Some("`path`?"), Some("`total`?"), Some("`price`?"), Some("`count`?"), Some("`append`?"), None, None], "{found:?}");
    let fix = actions(&mut e, "a.py", "quickfix").into_iter().find(|a| a["title"] == "Change to `price`").unwrap();
    assert_eq!(applied(&e, "a.py", &fix["edit"]), code.replace("prcie", "price"));
}

#[test]
fn what_hasattr_denies_is_still_run() {
    let code = "class A:\n    def |go(self): ...\n\n    @property\n    def pin(self):\n        if not hasattr(self, \"_pin\"):\n            self._pin = self.go()\n        return self._pin\n";
    let now = renamed("denied", &[("a.py", code)], "run").unwrap();
    assert_eq!(now["a.py"], code.replace('|', "").replace("go(", "run("));
}

#[test]
fn what_the_build_writes_is_no_error() {
    let settings = "[project]\nname = \"p\"\nversion = \"1\"\nrequires-python = \">=3.10\"\n[tool.setuptools_scm]\nwrite_to = \"p/_made.py\"\n";
    let a = "from p._version import v\nfrom ._version import v as w\nfrom . import _version, _other\nfrom p import _version as x\nimport p._made\nimport p._gone\n";
    // A gitignore outside the analysis root must not suppress ordinary missing imports.
    let outer = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("written_later");
    std::fs::create_dir_all(&outer).unwrap();
    std::fs::write(outer.join(".gitignore"), "project/\n").unwrap();
    let mut e = Engine::new("written_later/project", &[("pyproject.toml", settings), (".gitignore", "_version.py\n"), ("p/__init__.py", ""), ("p/a.py", a)]);
    let found = e.found(&["p/a.py"], 1);
    assert_eq!(found.len(), 2, "{found:#?}");
    assert!(found[0].contains("_other") && found[1].contains("_gone"), "{found:#?}");
    let warnings = e.found(&["p/a.py"], 2).join("\n");
    assert!(warnings.contains("a.py:1: Cannot resolve imported module `p._version`: the build writes this file, and it isn't there yet"), "{warnings}");
}

#[test]
fn a_name_without_a_value_yet_was_not_meant() {
    let code = "def f():\n    with Client() as client: ...\n    for field in list(fielsd): ...\n    while f:\n        print(totl)\n        total = 1\n\n\ndef g(client):\n    with Client() as client: ...\n\n\nclass Stream(Streams): ...\n";
    let mut e = Engine::new("not_meant", &[("pyproject.toml", PROJECT), ("a.py", code)]);
    let found = e.found(&["a.py"], 1);
    let meant: Vec<_> = found.iter().map(|f| f.split_once("Did you mean ").map(|(_, m)| m)).collect();
    assert_eq!(meant, [Some("`client`?"), None, None, None, Some("`total`?")], "{found:#?}");
}

#[test]
fn offers_the_fix_that_is_meant() {
    let settings = "[project]\nname = \"a\"\nversion = \"1\"\nrequires-python = \">=3.10\"\n";
    let code = "\"\"\"Web.\"\"\"\n\nimport shop\n\n\nclass URL:\n    def join(self, url: URL | None) -> int: ...\n\n\nPath(\".\")\nprint(Cart)\ntyping.cast(int, 1)\n";
    let broken = "def f():\n    rteurn False\n\nform os import path\n";
    let mut e = Engine::new("fixes_meant", &[("pyproject.toml", settings), ("shop.py", "class Cart: ...\n"), ("a.py", code), ("b.py", broken)]);
    e.open("a.py");
    e.open("b.py");
    let all = actions(&mut e, "a.py", "quickfix");
    let now = |title: &str| {
        let fix = all.iter().find(|a| a["title"] == title).unwrap_or_else(|| panic!("{title}: {all:?}"));
        applied(&e, "a.py", &fix["edit"])
    };
    assert_eq!(now("Add `from __future__ import annotations`"), code.replacen("\n\n", "\n\nfrom __future__ import annotations\n\n", 1));
    assert_eq!(now("Put the type in quotes"), code.replace("URL | None", "\"URL | None\""));
    // The file reads the module as `shop` already.
    assert_eq!(now("import shop.Cart"), code.replace("import shop\n", "import shop\nfrom shop import Cart\n"));
    let titles: Vec<&str> = all.iter().filter_map(|a| a["title"].as_str()).collect();
    assert!(titles.iter().position(|t| *t == "import pathlib.Path") < titles.iter().position(|t| *t == "import zipfile.Path"), "{titles:?}");
    assert!(titles.contains(&"import typing") && !titles.iter().any(|t| t.contains("Create the variable `typing`") || t.contains("Create the constant `typing`")), "{titles:?}");
    let all = actions(&mut e, "b.py", "quickfix");
    let titles: Vec<&str> = all.iter().filter_map(|a| a["title"].as_str()).collect();
    assert!(titles.contains(&"Change to `return`") && titles.contains(&"Change to `from`") && !titles.iter().any(|t| t.starts_with("Create")), "{titles:?}");
}

#[test]
fn finds_who_uses_a_special_method() {
    let cart = "class Cart:\n    def __init__(self): ...\n    def __enter__(self): return self\n    def __exit__(self, *a): ...\n    def __len__(self): return 1\n    def __getitem__(self, i): return i\n    def __radd__(self, o): return o\n    def __repr__(self): return ''\n    def __iter__(self): return iter([])\n\nclass Big(Cart):\n    def __len__(self): return 2\n";
    let used = "from cart import Cart, Big\n\ndef f(c: Cart, b: Big, x):\n    with c, b as d:\n        len(c), len(b), len(x)\n        c[1], 1 + b\n    if c: ...\n    for i in c: ...\n    Cart().__enter__()\n";
    let mut e = Engine::new("special", &[("pyproject.toml", PROJECT), ("cart.py", cart), ("a.py", used)]);
    let uri = e.uri("cart.py");
    let mut lines = |method: &str| {
        let line = cart.lines().position(|l| l.contains(&format!("def {method}("))).unwrap();
        let r = e.ask("textDocument/references", json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": 10}, "context": {"includeDeclaration": false}}));
        let mut all: Vec<u64> = r.as_array().unwrap().iter().map(|l| l["range"]["start"]["line"].as_u64().unwrap() + 1).collect();
        all.sort();
        all
    };
    assert_eq!(lines("__init__"), [9]);
    assert_eq!(lines("__enter__"), [4, 4, 9]);
    assert_eq!(lines("__len__"), [5, 7]);
    assert_eq!(lines("__getitem__"), [6]);
    assert_eq!(lines("__radd__"), [6]);
    assert_eq!(lines("__iter__"), [8]);
}

#[test]
fn a_package_that_several_projects_have_is_one() {
    // `faiss` isn't installed, and the folder of that name is another module.
    let store = "import faiss\nfrom shop.core.cart import Cart\nfrom shop.gone import x\n\nfaiss.read_index(Cart)\n";
    let files = [
        ("core/pyproject.toml", "[project]\nname = \"shop-core\"\nversion = \"1\"\n"),
        ("core/shop/core/__init__.py", ""),
        ("core/shop/core/cart.py", "class Cart: ...\n"),
        ("agent/pyproject.toml", "[project]\nname = \"shop-agent\"\nversion = \"1\"\n"),
        ("agent/shop/__init__.py", ""),
        ("agent/shop/agent.py", "from shop.core.cart import Cart, Gone\n"),
        ("stores/pyproject.toml", "[project]\nname = \"shop-stores\"\nversion = \"1\"\ndependencies = [\"faiss\"]\n"),
        ("stores/shop/stores/faiss/__init__.py", ""),
        ("stores/shop/stores/faiss/base.py", store),
    ];
    let mut e = Engine::new("shared", &files);
    let found = |e: &mut Engine, path: &str| e.found(&[path], 1);
    assert_eq!(found(&mut e, "agent/shop/agent.py"), ["agent/shop/agent.py:1: Module `shop.core.cart` has no member `Gone`"]);
    assert_eq!(found(&mut e, "stores/shop/stores/faiss/base.py"), ["stores/shop/stores/faiss/base.py:3: Cannot resolve imported module `shop.gone`: `shop` is there, and has no such part"]);
}

#[test]
fn a_module_called_setup_is_no_project() {
    let files = [
        ("pyproject.toml", "[project]\nname = \"home\"\nversion = \"1\"\n"),
        ("home/__init__.py", ""),
        ("home/setup.py", "async def async_setup(hass): ...\n"),
        ("home/tools.py", "def setup(): ...\n\nclass Tool: ...\n"),
        ("home/a.py", "from home.tools import Tool as T\n\nclass Saw(T): ...\n"),
        ("tools/pyproject.toml", "[project]\nname = \"home-tools\"\nversion = \"1\"\n"),
        ("tools/t.py", ""),
    ];
    let mut e = Engine::new("setup_module", &files);
    let item = e.at("textDocument/prepareTypeHierarchy", "home/tools.py", "def setup(): ...\n\nclass To|ol: ...\n")[0].clone();
    let below = e.ask("typeHierarchy/subtypes", json!({"item": item}));
    assert_eq!(below[0]["name"], "Saw");
    assert_eq!(below[0]["detail"], "home.a");
    let made = e.ask("typeHierarchy/subtypes", json!({"item": below[0]}));
    assert_eq!(made, json!([]));
}

#[test]
fn a_variable_of_a_module_goes_to_all_files_that_use_it() {
    let init = ("pk/__init__.py", "");
    let used = "import pk.ty\nfrom . import ty as ft\nfrom .ty import SIZE, other\n\nx = ft.SIZE * SIZE\ny = [pk.ty.SIZE]\n";
    let try_it = |name: &str, own: &str, user: &str| refactored(name, &[("pyproject.toml", PROJECT), init, ("pk/ty.py", own), ("pk/m.py", user)], "Inline the variable", "");
    let now = try_it("everywhere", "|SIZE = 2 + 1\n\ndef other(): return SIZE\n", used).unwrap();
    assert_eq!(now["pk/ty.py"], "\ndef other(): return 2 + 1\n");
    assert_eq!(now["pk/m.py"], "import pk.ty\nfrom . import ty as ft\nfrom .ty import other\n\nx = (2 + 1) * (2 + 1)\ny = [2 + 1]\n");
    let refused = |name: &str, own: &str, user: &str| try_it(name, own, user).unwrap_err();
    assert_eq!(refused("needs", "B = int\n|A = B\n", "from . import ty as ft\nx: ft.A = 1\n"), "pk/m.py:2: `A` is used there too, and its value needs `B`, which that file may not have");
    assert_eq!(refused("object", "|A = []\n", "from . import ty as ft\nft.A.append(1)\n"), "pk/m.py:2: `A` is used there too, and its value would be made again");
    assert_eq!(refused("changed", "|A = 1\n", "from . import ty as ft\nft.A = 2\n"), "pk/m.py:2: `A` is more than read there");
    assert_eq!(refused("patched", "|A = 1\n", "from unittest import mock\nmock.patch('pk.ty.A', 2)\n"), "pk/m.py:2: a string names it");
    assert_eq!(refused("offered", "|A = 1\n__all__ = ['A']\n", ""), "`__all__` offers `A` to others");
    assert_eq!(refused("unknown", "|A = 1\n", "def f(x): return x.A\n"), "pk/m.py:1: this may be it, but the type before `.A` is unknown");
}

#[test]
fn fixes_imports_and_format() {
    let code = "import sys\nfrom os import path\nimport abc\n\nprint( path , abc)\nOrderedDict()\n";
    let mut e = Engine::new("fixes", &[("pyproject.toml", PROJECT), ("a.py", code)]);
    e.open("a.py");
    let all = actions(&mut e, "a.py", "quickfix");
    let titles: Vec<&str> = all.iter().map(|a| a["title"].as_str().unwrap()).collect();
    assert!(titles.contains(&"Remove unused import: `sys`"), "{titles:?}");
    assert!(titles.iter().any(|t| t.contains("collections.OrderedDict")), "{titles:?}");
    assert!(!titles.iter().any(|t| t.contains("Ignore")), "{titles:?}");
    let remove = all.iter().find(|a| a["title"].as_str().unwrap().contains("`sys`")).unwrap();
    assert!(applied(&e, "a.py", &remove["edit"]).starts_with("from os import path"));
    let organized = &actions(&mut e, "a.py", "source.organizeImports")[0];
    let text = applied(&e, "a.py", &organized["edit"]);
    assert!(text.starts_with("import abc\nfrom os import path\n"), "{text}");
    let uri = e.uri("a.py");
    let edits = e.ask("textDocument/formatting", json!({"textDocument": {"uri": uri}, "options": {"tabSize": 4, "insertSpaces": true}}));
    assert!(applied(&e, "a.py", &json!({"changes": {uri: edits}})).contains("print(path, abc)\n"));
}

#[test]
fn ruff_follows_the_projects_rules() {
    let code = "import os\n\n\ndef f(l):\n    return l\n";
    let config = format!("{PROJECT}\n[tool.ruff.lint]\nselect = [\"E741\"]\n");
    let mut e = Engine::new("ruff", &[("pyproject.toml", &config), ("a.py", code)]);
    let found = e.found(&["a.py"], 2);
    assert!(found.len() == 1 && found[0].starts_with("a.py:4: Ambiguous"), "{found:?}");
}

/// A type that names itself through `global` took ty forever: SQLAlchemy.
#[test]
fn a_union_that_contains_itself_ends() {
    let code = "from typing import Any, Dict, List, Union\n\n_Json = Union[Dict[str, \"_Json\"], List[\"_Json\"], str, int, None]\n\n\ndef f(a: _Json) -> _Json:\n    if isinstance(a, dict):\n        return {k: f(v) for k, v in a.items()}\n    return a\n";
    let mut e = Engine::new("recursive", &[("pyproject.toml", PROJECT), ("a.py", code)]);
    assert_eq!(e.found(&["a.py"], 1), [""; 0]);
}

/// What a task prints, in a project with a `python3` and nothing installed.
fn run(e: &Engine, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_semadex-python")).current_dir(&e.root).arg("run").args(args).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

#[test]
fn tasks_name_the_line_of_a_problem() {
    let test = "import unittest\n\n\nclass T(unittest.TestCase):\n    def test_a(self):\n        self.assertEqual(1, 2)\n\n    def test_b(self):\n        pass\n";
    let e = Engine::new("tasks", &[("requirements.txt", ""), ("test_a.py", test), ("wrong/bad.py", "x = = 1\n"), ("fails.py", "def f():\n    return 1 / 0\n\n\nf()\n")]);
    let out = run(&e, &["test"]);
    assert!(out.contains("@test_a.py:6") && out.contains("1 != 2"), "{out}");
    let out = run(&e, &["verify"]);
    assert!(out.contains("@wrong/bad.py:1"), "{out}");
    let out = run(&e, &["run", "fails.py"]);
    assert!(out.contains("fails.py:2: error") && out.contains("ZeroDivisionError"), "{out}");
}

fn asked(name: &str, files: &[(&str, &str)], task: &str, args: &[&str]) -> Value {
    let mut e = Engine::new(name, files);
    let cwd = e.root.to_str().unwrap().to_string();
    e.ask("semadex/task", json!({"task": task, "args": args, "cwd": cwd}))
}

#[test]
fn names_what_nothing_uses() {
    let files = [
        ("shop/__init__.py", ""),
        (
            "shop/cart.py",
            "import re\nfrom functools import cached_property\nfrom shop import web\n\n_LIMIT = 3\n_old, _new = 1, 2\n_word = re.compile('a')\n\n\nclass Cart:\n    unit = 'x'\n\n    def add(self): return self._check(_LIMIT, _new)\n    def _check(self, *a): return a\n    def _left(self): return self._lost()\n    def _lost(self): return 1\n    def _get_size(self): return 1\n    size = property(_get_size)\n    @cached_property\n    def total(self): return 1\n    def visit_x(self): return 1\n    def go(self, k): return getattr(self, f'visit_{k}')()\n    def by_name(self): return 1\n\n\nclass Big(Cart):\n    def _check(self, *a): return 2\n\n\ndef old():\n    return older()\n\n\ndef older(): ...\n\n\ndef helper(): ...\n\n\n@web.route('/')\ndef page(): ...\n\n\nclass Out:\n    def dumps(self, x): ...\n    def never(self): ...\n\n\nif __name__ == '__main__':\n    c = Big()\n    c.add(), c.size, c.go(1), getattr(c, 'by_name'), c.unit\n    print(1, file=Out())\n",
        ),
        ("shop/web.py", "def route(p):\n    return lambda f: f\n"),
        ("shop/lone.py", "x = 1\n"),
        ("tests/test_cart.py", "import pytest\nfrom shop.cart import helper\n\n@pytest.fixture\ndef lamp(): return 1\n\n@pytest.fixture\ndef dark(): return 1\n\ndef test_it(lamp): helper()\n"),
    ];
    let now = asked("u1", &files, "unused", &[]);
    let names = |k: &str| now["data"][k].as_array().unwrap().iter().map(|n| n["name"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>();
    assert_eq!(names("unused"), ["_old", "_word", "Cart._left", "Cart._lost", "Cart.total", "old", "older", "dark"], "{now:#}");
    assert_eq!(names("onlyTests"), ["helper"]);
    assert_eq!(now["data"]["files"], json!(["shop/lone.py"]));
}

#[test]
fn names_the_tests_that_a_change_can_break() {
    let files = [
        ("shop/__init__.py", ""),
        ("shop/base.py", "RATE = 2\n\ndef double(x): return x * RATE\n\ndef other(): return 1\n"),
        ("shop/cart.py", "from shop.base import double\n\nclass Cart:\n    def __init__(self): self.n = double(1)\n    def __eq__(self, o): return True\n    def empty(self): return 1\n"),
        ("tests/conftest.py", "import pytest\nfrom shop.cart import Cart\n\n@pytest.fixture\ndef cart(): return Cart()\n"),
        ("tests/test_a.py", "from shop.base import other\n\ndef test_cart(cart): assert cart.n\n\ndef test_other(): other()\n\nclass TestEmpty:\n    def test_empty(self, cart): cart.empty()\n"),
    ];
    let of = |name: &str, at: &str| {
        let now = asked(name, &files, "affected-tests", &[at]);
        now["data"]["tests"].as_array().unwrap().iter().map(|t| format!("{} {}", t["name"].as_str().unwrap(), t["sure"])).collect::<Vec<_>>()
    };
    assert_eq!(of("t1", "shop/base.py:1"), ["test_cart true", "TestEmpty.test_empty true"]);
    assert_eq!(of("t2", "shop/base.py:5"), ["test_other true"]);
    assert_eq!(of("t3", "shop/cart.py:5"), ["test_cart false", "TestEmpty.test_empty false"]);
    assert_eq!(of("t4", "shop/cart.py:6"), ["TestEmpty.test_empty true"]);
}

#[test]
fn names_circles_of_imports() {
    let files = [("a.py", "import b\n\nclass A: ...\n"), ("b.py", "from c import C\n"), ("c.py", "from a import A\n\nclass C(A): ...\n"), ("d.py", "def f(): import e\n"), ("e.py", "import d\n")];
    let now = asked("i1", &files, "import-cycles", &[]);
    assert_eq!(now["data"][0]["circles"], json!([["a", "b", "c"]]), "{now:#}");
    assert!(now["text"].as_str().unwrap().contains("b.py:1 imports c"), "{now:#}");
    assert!(now["data"][0]["failures"][0].as_str().unwrap().contains("c.py:1 needs `A` from `a`"), "{now:#}");
}

#[test]
fn says_which_modules_import_which() {
    let files = [
        ("shop/__init__.py", ""),
        ("shop/a.py", "import json\nfrom shop.b import x\nfrom .c.d import *\n"),
        ("shop/b.py", "def x():\n    from . import a\n    return a\n"),
        ("shop/c/__init__.py", ""),
        ("shop/c/d.py", "from typing import TYPE_CHECKING\nif TYPE_CHECKING:\n    from shop.a import x\ny = 1\n"),
        ("tests/test_a.py", "from shop import a, b\n"),
    ];
    let now = asked("d1", &files, "dependencies", &[]);
    assert_eq!(now["data"]["circles"], json!([{"in": "shop", "members": ["shop.a", "shop.b"], "places": ["shop/a.py:2", "shop/b.py:2"]}]), "{now:#}");
    let text = now["text"].as_str().unwrap();
    assert!(text.contains("shop.a -> shop.c  1 import, first at shop/a.py:3") && text.contains("shop.c -> shop.a  1 import, only for types, first at shop/c/d.py:3"), "{text}");
    let now = asked("d2", &files, "dependencies", &["shop/a.py"]);
    let of = |k: &str| now["data"][k].as_array().unwrap().iter().map(|m| m["to"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!((of("uses"), of("used_by"), of("outside")), (vec!["shop.b", "shop.c.d"], vec!["shop.b", "shop.c.d", "tests.test_a"], vec!["json"]), "{now:#}");
}

/// The type that hovering over the last `word` in a file shows.
fn type_at(e: &mut Engine, path: &str, word: &str) -> String {
    let text = std::fs::read_to_string(e.root.join(path)).unwrap();
    let before = &text[..text.rfind(word).unwrap()];
    let position = json!({"line": before.matches('\n').count(), "character": before.len() - before.rfind('\n').map_or(0, |i| i + 1)});
    let uri = e.uri(path);
    let r = e.ask("textDocument/hover", json!({"textDocument": {"uri": uri}, "position": position}));
    text_of(&r).replace("```python\n", "").lines().next().unwrap_or("").to_string()
}

#[test]
fn knows_what_fixtures_give() {
    let app = "class Client:\n    def get(self): return 1\nclass App:\n    def client(self): return Client()\n";
    let conftest = "import pytest\nfrom app import App\n\n@pytest.fixture\ndef app():\n    yield App()\n\n@pytest.fixture\ndef client(app):\n    return app.client()\n\n\
        @pytest.fixture(name='typed')\ndef _typed() -> App: ...\n\n@pytest.fixture\nasync def later():\n    return App()\n";
    let test = "def test_it(client, typed, later, mocker, spare):\n    print(client.get(), typed, later, mocker, spare)\n";
    let site = if cfg!(windows) { "venv/Lib/site-packages" } else { "venv/lib/python3.13/site-packages" };
    let files = [
        ("app.py".to_string(), app),
        ("tests/conftest.py".to_string(), conftest),
        ("tests/test_a.py".to_string(), test),
        ("venv/pyvenv.cfg".to_string(), "home = /usr/bin\nversion = 3.13.0\n"),
        (format!("{site}/pytest/__init__.py"), "from _pytest.fixtures import fixture as fixture\n"),
        (format!("{site}/_pytest/__init__.py"), ""),
        (format!("{site}/_pytest/fixtures.py"), "def fixture(function=None, *, name=None): ...\n"),
        (format!("{site}/_pytest/config/__init__.py"), "default_plugins = ('fixtures',)\nbuiltin_plugins = {*default_plugins}\n"),
        (format!("{site}/mock_it/__init__.py"), "from mock_it.plugin import mocker\n"),
        (format!("{site}/mock_it/plugin.py"), "import pytest\nclass Mocker: ...\ndef _mocker():\n    yield Mocker()\nmocker = pytest.fixture()(_mocker)\n"),
        (format!("{site}/mock_it-1.0.dist-info/entry_points.txt"), "[console_scripts]\na = b\n\n[pytest11]\nmock-it = mock_it\n"),
        (format!("{site}/spare.py"), "import pytest\n@pytest.fixture\ndef spare() -> str: ...\n"),
        (format!("{site}/spare-1.0.dist-info/entry_points.txt"), "[pytest11]\nspare = spare\n"),
    ];
    let files: Vec<_> = files.iter().map(|(path, text)| (path.as_str(), *text)).collect();
    let mut e = Engine::new("fixtures", &files);
    let mut types = |words: &[&str]| words.iter().map(|w| type_at(&mut e, "tests/test_a.py", w)).collect::<Vec<_>>();
    let expected = ["Unknown | Client", "App", "Unknown | App", "Unknown | Mocker", "str"];
    assert_eq!(types(&["client.get", "typed", "later", "mocker", "spare"]), expected);
}

#[test]
fn a_rename_follows_what_functions_return() {
    let app = "class Client:\n    def |fetch(self): return 1\n\ndef make():\n    return Client()\n\ndef use():\n    c = make()\n    return c.fetch()\n";
    let dog = "class Dog:\n    def fetch(self): return 2\n\ndef dog(): return Dog()\ndog().fetch()\n";
    let now = renamed("n20", &[("app.py", app), ("other.py", dog)], "load").unwrap();
    assert_eq!(now["app.py"], app.replace('|', "").replace("fetch", "load"));
    assert_eq!(now.get("other.py"), None);
}

const SHAPES: [(&str, &str); 4] = [
    ("app/__init__.py", ""),
    ("app/util.py", "import json as j\n__all__ = ['none']\ndef none(x): return x is None\ndef empty(x): return len(x) == 0\n"),
    (
        "app/a.py",
        "import json\nfrom json import loads as read\nfrom app.util import empty\n\n\ndef f(x, y):\n    a = json.loads(x)\n    b = read(\n        x,  # why\n    )\n    if x == None and not y == None:\n        return empty(x) or empty(y + \"a\")\n    return a == None, b\n\n\ndef g(items: list[str], n, *rest, key=None) -> int:\n    if n:\n        # first\n        print(n)  # and\n    print(items,\n          n)\n    return len(items) == 0, len(rest) == 0, len(n) == 0, h(1, key=n, other=2), \"a %s\" % n\n\n\ndef h(*a, **k): return a\n",
    ),
    ("app/b.py", "from .util import *\n\n\ndef empty(a): return True\nempty(1)\n\n\ndef late(json):\n    print(json.loads(1))\n    import json.decoder as d\n    return d\n"),
];

#[test]
fn code_is_found_by_its_shape() {
    let mut e = Engine::new("f1", &SHAPES);
    let cwd = e.root.to_str().unwrap().to_string();
    let mut find = |args: &[&str]| {
        let now = e.try_ask("semadex/task", json!({"task": "find", "args": args, "cwd": cwd}))?;
        Ok::<_, String>(now["data"]["matches"].as_array().unwrap().iter().map(|m| format!("{}:{}", m["file"].as_str().unwrap(), m["line"])).collect::<Vec<_>>())
    };
    assert_eq!(find(&["json.loads($a)"]).unwrap(), ["app/a.py:7", "app/a.py:8"]);
    assert_eq!(find(&["empty($a)"]).unwrap(), ["app/a.py:12", "app/a.py:12", "app/b.py:5"]);
    assert_eq!(find(&["empty($a)", "--at", "app/b.py"]).unwrap(), ["app/b.py:5"]);
    assert_eq!(find(&["app.util.empty($a)", "app/a.py"]).unwrap().len(), 2);
    assert_eq!(find(&["h($a, other=$o, **$$$k)"]).unwrap(), ["app/a.py:22"]);
    assert_eq!(find(&["h($a, other=$o)"]).unwrap().len(), 0);
    assert_eq!(find(&["'a %s' % $a"]).unwrap(), ["app/a.py:22"]);
    assert_eq!(find(&["def $f($$$a): $$$b"]).unwrap().len(), 7);
    assert_eq!(find(&["len($x) == 0", "--where", "x=list"]).unwrap(), ["app/a.py:22"]);
    assert_eq!(find(&["len($x) == 0", "--where", "x=collections.abc.Sequence"]).unwrap().len(), 2);
    assert_eq!(find(&["if $c: $$$_\nprint($$$_)"]).unwrap(), ["app/a.py:17"]);
    assert!(find(&["$a"]).unwrap_err().contains("fits everything") && find(&["f($a"]).unwrap_err().contains("not Python") && find(&["f($a)", "nowhere"]).unwrap_err().contains("is not there"));
}

#[test]
fn code_is_replaced_by_its_shape() {
    let replaced = |name: &str, args: &[&str]| {
        let mut e = Engine::new(name, &SHAPES);
        let cwd = e.root.to_str().unwrap().to_string();
        let args: Vec<&str> = args.iter().copied().chain(["--apply"]).collect();
        let now = e.ask("semadex/task", json!({"task": "replace", "args": args, "cwd": cwd}));
        let left: Vec<String> = now["data"]["left"].as_array().into_iter().flatten().map(|l| format!("{}: {}", l["line"], l["left"].as_str().unwrap())).collect();
        (changed(&e, &now["edit"]), left)
    };
    let has = |now: &(std::collections::BTreeMap<String, String>, Vec<String>), path: &str, parts: &[&str]| {
        for p in parts {
            assert!(now.0.get(path).is_some_and(|t| t.contains(p)), "{p}\n{now:#?}");
        }
    };
    let now = replaced("r1", &["$a == None", "$a is None"]);
    has(&now, "app/a.py", &["if x is None and not y is None:", "return a is None, b"]);
    // Imports come and go, and a comment is not lost.
    let now = replaced("r2", &["json.loads($a)", "ast.literal_eval($a)"]);
    has(&now, "app/a.py", &["from json import loads as read\nfrom app.util import empty\nimport ast\n", "a = ast.literal_eval(x)\n    b = read("]);
    assert!(!now.0["app/a.py"].contains("import json\n"), "{now:#?}");
    assert_eq!((now.0.len(), &now.1), (1, &vec!["8: the comment `# why` would be lost".to_string()]));
    let now = replaced("r3", &["len($x) == 0", "app.util.none($x or [])"]);
    has(&now, "app/a.py", &["import app.util\n", "return app.util.none(items or []), app.util.none(rest or [])"]);
    // Parentheses where they are needed, and layout that stays.
    let now = replaced("r4", &["empty($x)", "$x * 2", "--at", "app/a.py"]);
    has(&now, "app/a.py", &["return x * 2 or (y + \"a\") * 2"]);
    let now = replaced("r5", &["print($$$a)", "print(1, $$$a, flush=True)", "app/a.py"]);
    has(&now, "app/a.py", &["        print(1, n, flush=True)  # and\n", "    print(1, items,\n          n, flush=True)\n"]);
    let now = replaced("r6", &["if $c: $$$b", "while $c and 1:\n    $$$b\n    break", "app/a.py"]);
    has(&now, "app/a.py", &["    while (x == None and not y == None) and 1:\n        return", "    while n and 1:\n        # first\n        print(n)\n        break  # and\n"]);
    let now = replaced("r7", &["def g($$$a): $$$b", "def g($$$a, z=1): $$$b"]);
    assert_eq!(now.1, ["16: its return type `int` would be lost; write it in the pattern"]);
    let now = replaced("r8", &["h($$$a, key=$k)", "h($k, $$$a)"]);
    has(&now, "app/a.py", &["h(n, 1, other=2)"]);
    let now = replaced("r9", &["$x = json.loads($_)", "", "app/a.py"]);
    has(&now, "app/a.py", &["def f(x, y):\n    b = read("]);
}

/// The interpreter that the tests run with has no packages, so these projects use `unittest`.
#[test]
fn tells_which_lines_no_test_runs_and_where_time_goes() {
    let files = [
        ("shop.py", "import typing\n\nif typing.TYPE_CHECKING:\n    import os\n\n\ndef total(a):\n    if a:\n        return 1\n    x = [\n        1,\n    ]\n    return x\n\n\ndef old():  # pragma: no cover\n    return 1\n"),
        ("lone.py", "x = 1\n"),
        ("test_shop.py", "import unittest\nimport shop\n\n\nclass T(unittest.TestCase):\n    def test_it(self): self.assertEqual(shop.total(1), 1)\n    def test_bad(self): self.assertEqual(shop.total(1), 2)\n"),
        ("slow.py", "def busy():\n    s = 0\n    for i in range(2000000): s += i\n    return s\n\nbusy()\n"),
    ];
    let mut e = Engine::new("v1", &files);
    let cwd = e.root.to_str().unwrap().to_string();
    let now = e.ask("semadex/task", json!({"task": "coverage", "args": ["shop.py", "lone.py"], "cwd": cwd}));
    let files = now["data"]["files"].as_array().unwrap();
    let of = |n: &str| files.iter().find(|f| f["file"].as_str().unwrap().ends_with(n)).unwrap();
    assert_eq!(of("shop.py")["missing"], json!([[10, 13]]), "{now:#}");
    assert_eq!(of("lone.py")["loaded"], false);
    assert_eq!(now["data"]["failed"].as_array().unwrap().len(), 1, "{now:#}");
    let now = e.ask("semadex/task", json!({"task": "profile", "args": ["slow.py"], "cwd": cwd}));
    let first = &now["data"]["own"][0];
    assert_eq!((first["name"].as_str(), first["line"].as_u64()), (Some("busy"), Some(1)), "{now:#}");
}

#[test]
fn turns_methods_into_functions_and_back() {
    let class = ("shop.py", "\
class Cart:
    \"\"\"Things to buy.\"\"\"

    def __init__(self) -> None:
        self.prices: list[int] = []

    # What it costs.
    def |total(self, factor: int = 1) -> int:
        if not self.prices:
            return 0
        return sum(self.prices) * factor

    def show(self) -> str:
        return str(self.total()) + str(self.total(2))


def twice(carts: list[Cart]) -> int:
    return carts[0].total(factor=2)
");
    let other = ("use.py", "\
import shop


def run() -> int:
    c = shop.Cart()
    return (c or shop.Cart()).total() + shop.Cart.total(c, 3)
");
    let files = [("pyproject.toml", PROJECT), class, other];
    let now = refactored("tf1", &files, "Turn the method `total` into a function", "total_of").unwrap();
    let functions = [("shop.py", "\
class Cart:
    \"\"\"Things to buy.\"\"\"

    def __init__(self) -> None:
        self.prices: list[int] = []

    def show(self) -> str:
        return str(total_of(self)) + str(total_of(self, 2))


# What it costs.
def total_of(cart: Cart, factor: int = 1) -> int:
    if not cart.prices:
        return 0
    return sum(cart.prices) * factor


def twice(carts: list[Cart]) -> int:
    return total_of(carts[0], factor=2)
"), ("use.py", "\
import shop
from shop import total_of


def run() -> int:
    c = shop.Cart()
    return total_of((c or shop.Cart())) + total_of(c, 3)
")];
    assert_files(&now, &functions);

    let back: Vec<(&str, String)> = functions.iter().map(|(p, t)| (*p, t.replace("def total_of", "def |total_of"))).collect();
    let files = [("pyproject.toml", PROJECT), (back[0].0, &back[0].1), (back[1].0, &back[1].1)];
    let now = refactored("tf2", &files, "Turn `total_of` into a method", "Cart").unwrap();
    assert_files(&now, &[("shop.py", "\
class Cart:
    \"\"\"Things to buy.\"\"\"

    def __init__(self) -> None:
        self.prices: list[int] = []

    def show(self) -> str:
        return str(self.total_of()) + str(self.total_of(2))

    # What it costs.
    def total_of(self, factor: int = 1) -> int:
        if not self.prices:
            return 0
        return sum(self.prices) * factor


def twice(carts: list[Cart]) -> int:
    return carts[0].total_of(factor=2)
"), ("use.py", "\
import shop


def run() -> int:
    c = shop.Cart()
    return (c or shop.Cart()).total_of() + c.total_of(3)
")]);

    let refused = |name: &str, code: &str, to: &str| refactored(name, &[("pyproject.toml", PROJECT), ("a.py", code)], "Turn", to).unwrap_err();
    let why = refused("tf3", "class A:\n    def |f(self): return 1\n\nclass B(A):\n    def f(self): return 2\n", "");
    assert!(why.contains("overrides"), "{why}");
    let why = refused("tf4", "class A:\n    def |f(self): return 1\n\ncalls = [A().f]\n", "");
    assert!(why.contains("a.py:4") && why.contains("handed on"), "{why}");
    let why = refused("tf5", "class A:\n    def |f(self): return 1\n\ndef g(x):\n    return x.f()\n", "");
    assert!(why.contains("a.py:5"), "{why}");
    let why = refused("tf6", "class A:\n    f = 1\n\ndef |f(a: A): return a\n", "A");
    assert!(why.contains("already"), "{why}");
    let why = refused("tf7", "class A: ...\n\ndef |f(a: A): return a\n\nf(3)\n", "A");
    assert!(why.contains("a.py:5"), "{why}");
}

#[test]
fn inverts_what_answers_yes_or_no() {
    let a = ("a.py", "\
class Base:
    items: list[int] = []

    def |is_empty(self) -> bool:
        if self.items is None:
            return True
        return len(self.items) == 0


class Odd(Base):
    def is_empty(self) -> bool:
        return super().is_empty() or not self.items


def show(b: Base) -> int:
    if not b.is_empty():
        return 1
    while b.is_empty() and b.items:
        pass
    b.is_empty()
    return int(b.is_empty() == True)
");
    let now = refactored("inv1", &[("pyproject.toml", PROJECT), a], "Invert `is_empty`", "has_items").unwrap();
    assert_files(&now, &[("a.py", "\
class Base:
    items: list[int] = []

    def has_items(self) -> bool:
        if self.items is None:
            return False
        return len(self.items) != 0


class Odd(Base):
    def has_items(self) -> bool:
        return not (not super().has_items() or not self.items)


def show(b: Base) -> int:
    if b.has_items():
        return 1
    while not b.has_items() and b.items:
        pass
    b.has_items()
    return int((not b.has_items()) == True)
")]);
    let refused = |name: &str, code: &str| refactored(name, &[("pyproject.toml", PROJECT), ("a.py", code)], "Invert", "no").unwrap_err();
    let why = refused("inv2", "def |yes() -> bool:\n    return True\n\nall = filter(yes, [])\n");
    assert!(why.contains("a.py:4") && why.contains("handed on"), "{why}");
    let why = refused("inv3", "def |yes(x: str):\n    if x:\n        return True\n");
    assert!(why.contains("only offered"), "{why}");
}

#[test]
fn turns_classes_into_dataclasses() {
    let a = ("a.py", "\
from typing import Optional


class |Point:
    \"\"\"A place.\"\"\"

    kind = 1

    def __init__(self, x: int, y: int = 0, *, name: Optional[str] = None, tag=None) -> None:
        self.x = x
        self.y = y
        self.name = name
        self.tag = tag
        self.length = x + y

    def far(self) -> bool:
        return self.length > 9
");
    let now = refactored("dc1", &[("pyproject.toml", PROJECT), a], "into a dataclass", "").unwrap();
    assert_files(&now, &[("a.py", "\
from dataclasses import KW_ONLY, dataclass
from typing import Any, Optional


@dataclass(eq=False)
class Point:
    \"\"\"A place.\"\"\"

    x: int
    y: int = 0
    _: KW_ONLY
    name: Optional[str] = None
    tag: Any = None

    kind = 1

    def __post_init__(self) -> None:
        self.length = self.x + self.y

    def far(self) -> bool:
        return self.length > 9
")]);
    let now = refactored("dc2", &[("pyproject.toml", PROJECT), ("a.py", "class |P:\n    def __init__(self, x: int):\n        self.x = x\n\n    def f(self):\n        return self.x\n")], "into a dataclass", "").unwrap();
    assert_files(&now, &[("a.py", "from dataclasses import dataclass\n\n\n@dataclass(eq=False)\nclass P:\n    x: int\n\n    def f(self):\n        return self.x\n")]);
    let refused = |name: &str, code: &str| refactored(name, &[("pyproject.toml", PROJECT), ("a.py", code)], "into a dataclass", "").unwrap_err();
    let why = refused("dc3", "class |P:\n    def __init__(self, *x: int):\n        self.x = x\n");
    assert!(why.contains("a.py:2") && why.contains("any number"), "{why}");
    let why = refused("dc4", "class |P:\n    def __init__(self, x: int):\n        self.y = x\n");
    assert!(why.contains("not kept"), "{why}");
}

#[test]
fn puts_parameters_into_one_object() {
    let a = ("a.py", "\
import os


class Mail:
    def |send(self, to: str, copies: list[\"Mail\"], *, urgent: bool = False, size=3) -> str:
        if urgent:
            return f\"{to} {size}\"
        return to + os.sep + str([c for c in copies])


def run(m: Mail) -> None:
    m.send(\"a\", [], urgent=True)
    m.send(copies=[m], to=m.send(\"b\", []))
");
    let b = ("b.py", "from a import Mail\n\nMail.send(Mail(), \"x\", [])\n");
    let now = refactored("po1", &[("pyproject.toml", PROJECT), a, b], "Put the parameters of `send`", "").unwrap();
    assert_files(&now, &[("a.py", "\
import os
from dataclasses import KW_ONLY, dataclass
from typing import Any


@dataclass
class SendArgs:
    to: str
    copies: list[\"Mail\"]
    _: KW_ONLY
    urgent: bool = False
    size: Any = 3


class Mail:
    def send(self, args: SendArgs) -> str:
        if args.urgent:
            return f\"{args.to} {args.size}\"
        return args.to + os.sep + str([c for c in args.copies])


def run(m: Mail) -> None:
    m.send(SendArgs(\"a\", [], urgent=True))
    m.send(SendArgs(copies=[m], to=m.send(SendArgs(\"b\", []))))
"), ("b.py", "from a import Mail, SendArgs\n\nMail.send(Mail(), SendArgs(\"x\", []))\n")]);

    // Only the selected ones, of a constructor.
    let a = ("a.py", "\
class Box:
    def __init__(self, name: str, |width: int = 1, height: int = 1|, color: str = \"\") -> None:
        self.size = width * height


class Small(Box): ...


Box(\"a\")
Box(\"b\", color=\"red\")
Small(\"c\", 2, 3, \"blue\")
Small(
    \"d\",
    width=2,
    height=3,
)
isinstance(3, Box)
");
    let now = refactored("po2", &[("pyproject.toml", PROJECT), a], "Put the parameters of", "Size").unwrap();
    assert_files(&now, &[("a.py", "\
from dataclasses import dataclass


@dataclass
class Size:
    width: int = 1
    height: int = 1


class Box:
    def __init__(self, name: str, args: Size, color: str = \"\") -> None:
        self.size = args.width * args.height


class Small(Box): ...


Box(\"a\", Size())
Box(\"b\", color=\"red\", args=Size())
Small(\"c\", Size(2, 3), \"blue\")
Small(
    \"d\",
    Size(
        width=2,
        height=3,
    ),
)
isinstance(3, Box)
")]);
    let refused = |name: &str, code: &str| refactored(name, &[("pyproject.toml", PROJECT), ("a.py", code)], "Put the", "").unwrap_err();
    let why = refused("po3", "def |f(a, b): ...\n\nf(*[1, 2])\n");
    assert!(why.contains("a.py:3") && why.contains("several"), "{why}");
    let why = refused("po4", "def |f(a, b):\n    a = 3\n");
    assert!(why.contains("another value"), "{why}");
}

#[test]
fn gives_a_type_a_name() {
    let a = ("a.py", "\
from typing import Callable


def f(x: |Callable[[int], str]|, y: int = 1) -> list[Callable[[int], str]]:
    return [x]
");
    let now = refactored("al1", &[("pyproject.toml", PROJECT), a], "Give the type", "Show").unwrap();
    let text = &now["a.py"];
    assert!(text.contains("def f(x: Show, y: int = 1) -> list[Show]:"), "{text}");
    assert!(text.contains("type Show = Callable[[int], str]\n\n\ndef") || text.contains("Show: TypeAlias = Callable[[int], str]\n\n\ndef"), "{text}");
}

#[test]
fn a_rename_changes_the_documentation() {
    let code = [("shop/__init__.py", "from .cart import Cart as Cart, total as total\n"), ("shop/cart.py", "class Base:\n    def |pay(self): ...\n\nclass Cart(Base): ...\n\ndef total(x): ...\n")];
    let rst = "\
Shop
====

.. currentmodule:: shop

Call :meth:`Cart.pay` or :meth:`you pay <shop.Cart.pay>`, not :meth:`Other.pay`. You pay ``Cart.pay()`` or `pay`.

.. autoclass:: Cart
   :members: pay, stop

   .. method:: pay()

      Calls :func:`total`, see :func:`~shop.cart.total` and total.

.. autofunction:: total

An example::

    from shop import Cart, total
    c = Cart()
    c.pay(total(\"total\"), total=total)
    x.pay()
    class Mine(Cart):
        def pay(self): self.pay()
        def total(self): return total(3)

Then https://x.org/shop.total and shop.total(3).
";
    let md = "# Shop\n\n::: shop.Cart\n    :members: pay\n\n```python\nimport shop\nshop.total(shop.Cart().pay())\n>>> shop.total\n```\n\n```sh\npay total shop.total\n```\n\nUse `total` or `shop.total`.\n";
    let history = "Changes\n\n- ``shop.total`` is new, :func:`shop.total`\n";
    let all = |mark: &str| {
        let py = if mark == "pay" { code[1].1.to_string() } else { code[1].1.replace('|', "").replace("total", "|total") };
        renamed(&format!("docs_{mark}"), &[code[0], ("shop/cart.py", &py), ("docs/index.rst", rst), ("README.md", md), ("CHANGES.rst", history)], "zz").unwrap()
    };
    let now = all("pay");
    let expected = "\
Shop
====

.. currentmodule:: shop

Call :meth:`Cart.zz` or :meth:`you pay <shop.Cart.zz>`, not :meth:`Other.pay`. You pay ``Cart.zz()`` or `pay`.

.. autoclass:: Cart
   :members: zz, stop

   .. method:: zz()

      Calls :func:`total`, see :func:`~shop.cart.total` and total.

.. autofunction:: total

An example::

    from shop import Cart, total
    c = Cart()
    c.zz(total(\"total\"), total=total)
    x.pay()
    class Mine(Cart):
        def zz(self): self.zz()
        def total(self): return total(3)

Then https://x.org/shop.total and shop.total(3).
";
    assert_eq!(now["docs/index.rst"], expected, "{}", now["docs/index.rst"]);
    assert_eq!(now["README.md"], md.replace(":members: pay", ":members: zz").replace("Cart().pay()", "Cart().zz()"), "{}", now["README.md"]);
    let now = all("total");
    let expected = rst.replace(":func:`total`", ":func:`zz`").replace("shop.cart.total", "shop.cart.zz").replace("autofunction:: total", "autofunction:: zz").replace("Cart, total", "Cart, zz")
        .replace("(total(\"total\"), total=total)", "(zz(\"total\"), total=zz)").replace("shop.total(3)", "shop.zz(3)").replace("return total(3)", "return zz(3)");
    assert_eq!(now["docs/index.rst"], expected, "{}", now["docs/index.rst"]);
    assert_eq!(now["README.md"], "# Shop\n\n::: shop.Cart\n    :members: pay\n\n```python\nimport shop\nshop.zz(shop.Cart().pay())\n>>> shop.zz\n```\n\n```sh\npay total shop.total\n```\n\nUse `zz` or `shop.zz`.\n", "{}", now["README.md"]);
    assert_eq!(now["CHANGES.rst"], history.replace(":func:`shop.total`", ":func:`shop.zz`"));
}

#[test]
fn reads_and_changes_notebooks() {
    let cell = |id: usize, code: &str| {
        let lines: Vec<&str> = code.split_inclusive('\n').collect();
        json!({"cell_type": "code", "execution_count": id, "metadata": {}, "outputs": [{"output_type": "stream", "name": "stdout", "text": ["load total\n"]}], "source": lines})
    };
    let notebook = |cells: &[&str]| {
        let mut all = vec![json!({"cell_type": "markdown", "metadata": {}, "source": ["# load\n", "text"]})];
        all.extend(cells.iter().enumerate().map(|(i, c)| cell(i, c)));
        serde_json::to_string_pretty(&json!({"cells": all, "metadata": {"language_info": {"name": "python"}}, "nbformat": 4, "nbformat_minor": 5})).unwrap() + "\n"
    };
    let shop = "class Cart:\n    def total(self, n: int = 1) -> int:\n        return n\n\n\ndef load(path: str) -> Cart:\n    return Cart()\n";
    let cells = ["%matplotlib inline\nfrom shop import load", "%%time\ncart = load(\"ä\\n\")  # 😀 \"x\"\ncart.total()", "!ls\ndisplay( cart.totl() )\nx = later+1\n", "later = 1\nnothing", "%%bash\nls | load"];
    let text = notebook(&cells);
    let files = [("pyproject.toml", PROJECT), ("shop.py", shop), ("a.ipynb", &text)];
    let mut e = Engine::new("notebook", &files);
    let line = |code: &str| text.lines().position(|l| l.contains(code)).unwrap();
    let uri = e.uri("a.ipynb");
    let found = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}))["items"].clone();
    let short: Vec<(usize, i64, String)> = found.as_array().unwrap().iter().map(|d| (d["range"]["start"]["line"].as_u64().unwrap() as usize, d["severity"].as_i64().unwrap(), d["message"].as_str().unwrap().to_string())).collect();
    let has = |code: &str, level: i64, words: &str| short.iter().any(|(l, s, m)| *l == line(code) && *s == level && m.contains(words));
    assert!(has("totl", 1, "has no attribute `totl`\nDid you mean `total`? (cell 4)") && has("later+1", 2, "later") && has("nothing", 1, "nothing"), "{short:#?}");
    assert_eq!(short.len(), 3, "{short:#?}");

    let root = e.root.clone();
    let mut change = |method: &str, params: Value| {
        let mut answer = e.ask(method, params);
        if method == "semadex/task" {
            answer = answer["edit"].take();
        }
        let edit = if answer.is_array() { json!({"documentChanges": [{"textDocument": {"uri": e.uri("a.ipynb")}, "edits": answer}]}) } else { answer };
        changed(&e, &edit)
    };
    // From the module, and from a place in the notebook.
    let now = change("textDocument/rename", json!({"textDocument": {"uri": uri.replace("a.ipynb", "shop.py")}, "position": {"line": 5, "character": 5}, "newName": "read"}));
    let expected = cells.map(|c| if c.contains("bash") { c.to_string() } else { c.replace("load", "read") });
    assert_eq!(now["a.ipynb"], notebook(&expected.each_ref().map(String::as_str)));
    let at = line("cart.total()");
    let now = change("textDocument/rename", json!({"textDocument": {"uri": uri}, "position": {"line": at, "character": text.lines().nth(at).unwrap().find("total").unwrap()}, "newName": "sum"}));
    assert_eq!(now["a.ipynb"], text.replace("cart.total()", "cart.sum()"));
    assert!(now["shop.py"].contains("def sum("));

    let args = json!(["$a.total()", "$a.total(2)", "--apply"]);
    let now = change("semadex/task", json!({"task": "replace", "args": args, "cwd": root}));
    assert_eq!(now["a.ipynb"], text.replace("cart.total()", "cart.total(2)"));

    let now = change("textDocument/formatting", json!({"textDocument": {"uri": uri}, "options": {}}));
    let expected = [cells[0], cells[1], "!ls\ndisplay(cart.totl())\nx = later + 1", cells[3], cells[4]];
    assert_eq!(now["a.ipynb"], notebook(&expected));
}

#[test]
fn compares_a_package_with_a_commit() {
    let shop = "def load(path): return path\n";
    let mut e = Engine::new("api", &[("pyproject.toml", PROJECT), ("shop/__init__.py", "from .store import load\n"), ("shop/store.py", shop)]);
    let git = |args: &[&str]| {
        let done = Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@b.c"]).args(args).current_dir(&e.root).output().unwrap();
        assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "a"]);
    git(&["tag", "-m", "b", "v1"]);
    std::fs::write(e.root.join("shop/store.py"), "def load(path, kind): return path\n").unwrap();
    let cwd = e.root.clone();
    for args in [json!([]), json!(["v1"]), json!(["v1", "."])] {
        let now = e.ask("semadex/task", json!({"task": "api-diff", "args": args, "cwd": cwd}));
        assert_eq!(now["data"]["breaks_callers"], json!([{"name": "shop.load()", "what": "new parameter `kind` needs a value"}]), "{now}");
        assert_eq!(now["ok"], true);
    }
    let now = e.ask("semadex/task", json!({"task": "api-diff", "args": ["--fail-on", "breaking"], "cwd": cwd}));
    assert_eq!(now["ok"], false);
}

/// What each case gives: the files, the offer, its answer, and the lines that are new or gone.
fn becomes(name: &str, files: &[(&str, &str)], cases: &[(&str, &str, &str, &[&str])]) {
    for (n, (place, offer, given, expected)) in cases.iter().enumerate() {
        let (path, word) = place.split_once(':').unwrap();
        let marked: Vec<(&str, String)> = files.iter().map(|(p, t)| {
            let (before, word) = word.rsplit_once('|').unwrap_or(("", word));
            (*p, if *p == path { t.replacen(&format!("{before}{word}"), &format!("{before}|{word}"), 1) } else { t.to_string() })
        }).collect();
        let mut all: Vec<(&str, &str)> = vec![("pyproject.toml", PROJECT)];
        all.extend(marked.iter().map(|(p, t)| (*p, t.as_str())));
        let now = refactored(&format!("{name}{n}"), &all, offer, given).unwrap_or_else(|e| panic!("{place} {offer}: {e}"));
        let mut lines: Vec<String> = Vec::new();
        for (p, t) in files {
            let Some(new) = now.get(*p) else { continue };
            let count = |text: &str, line: &str| text.lines().filter(|l| *l == line).count();
            let mut seen: Vec<&str> = Vec::new();
            for l in t.lines().chain(new.lines()).filter(|l| !l.is_empty()) {
                let (a, b) = (count(t, l), count(new, l));
                if a != b && !seen.contains(&l) {
                    seen.push(l);
                    lines.push(format!("{}{l}", if a > b { "-" } else { "+" }));
                }
            }
        }
        assert_eq!(lines, *expected, "{place} {offer}\n{now:#?}");
    }
}

#[test]
fn creates_what_the_code_uses() {
    let shop = "\
\"\"\"A shop.\"\"\"
from dataclasses import dataclass
from enum import Enum


class Color(Enum):
    RED = \"red\"


@dataclass
class Item:
    name: str


class Cart:
    def __init__(self, items: list[Item]) -> None:
        self.items = items

    def total(self, rate: float) -> int:
        self.log(\"total\", rate)
        if self.is_empty():
            return 0
        return self.extra


def discount(cart: Cart, percent: int) -> int:
    return cart.total(1.0) * percent
";
    let main = "\
import datetime
import shop
from shop import Cart, Item, load_all, Shelf, MAX_ITEMS


def run(day: datetime.date) -> bool:
    cart = Cart([Item(\"pen\", weight=2)])
    for i in load_all(day, \"x\"):
        print(i)
    Shelf(cart, 3)
    if len(cart.items) > MAX_ITEMS:
        raise TooMany(cart)
    cart.clear(force=True)
    print(shop.Color.GREEN)
    shop.discount(cart, 3, round_up=True)
    print(offset)
    return compute(cart.items, *[1], key=lambda i: i.name, **{})


async def other():
    await fetch(shelf=3)
    return LIMIT


if __name__ == \"__main__\":
    start_all()
";
    let files = [("shop.py", shop), ("main.py", main)];
    becomes("create", &files, &[
        ("shop.py:self.|log", "Create the method", "", &["+    def log(self, text: str, rate: float) -> None:", "+        raise NotImplementedError"]),
        ("shop.py:is_empty", "Create the method", "", &["+    def is_empty(self) -> bool:", "+        raise NotImplementedError"]),
        ("shop.py:extra", "Create the attribute", "3", &["+        self.extra = 3"]),
        ("shop.py:extra", "Create the property", "", &["+    @property", "+    def extra(self) -> int:", "+        raise NotImplementedError"]),
        ("main.py:weight", "Create the field", "int = 0", &["+    weight: int = 0"]),
        ("main.py:load_all", "Create the function", "", &["+from datetime import date", "+def load_all(day: date, text: str):", "+    raise NotImplementedError"]),
        ("main.py:Shelf", "Create the class", "", &["+class Shelf:", "+    def __init__(self, cart: Cart, number: int) -> None:", "+        self.cart = cart", "+        self.number = number"]),
        ("main.py:MAX_ITEMS", "Create the constant", "5", &["+MAX_ITEMS = 5"]),
        ("main.py:TooMany", "Create the class", "", &["+class TooMany(Exception):", "+    pass"]),
        ("main.py:clear", "Create the method", "", &["+    def clear(self, force: bool) -> None:", "+        raise NotImplementedError"]),
        ("main.py:GREEN", "Create the member", "\"green\"", &["+    GREEN = \"green\""]),
        ("main.py:round_up", "Add the parameter", "round_up: bool = False", &["-def discount(cart: Cart, percent: int) -> int:", "+def discount(cart: Cart, percent: int, round_up: bool = False) -> int:"]),
        ("main.py:offset", "Create the variable", "1", &["+    offset = 1"]),
        ("main.py:offset", "a parameter of the function", "offset: int = 1", &["-def run(day: datetime.date) -> bool:", "+def run(day: datetime.date, offset: int = 1) -> bool:"]),
        ("main.py:compute", "Create the function", "", &["+from collections.abc import Callable", "+def compute(items: list[Item], *args, key: Callable, **kwargs) -> bool:", "+    raise NotImplementedError"]),
        ("main.py:fetch", "Create the function", "", &["+async def fetch(shelf):", "+    raise NotImplementedError"]),
        ("main.py:LIMIT", "Create the constant", "3", &["+LIMIT = 3"]),
        ("main.py:start_all", "Create the function", "", &["+def start_all():", "+    raise NotImplementedError"]),
    ]);
    // What there is, is not created.
    let nothing = |name: &str, code: &str| refactored(name, &[("pyproject.toml", PROJECT), ("a.py", code)], "Create", "").unwrap_err();
    for (n, code) in ["def f():\n    return |len([])\n", "x = [y for y in range(3) if |y]\n", "import os\n|os.zzz()\n", "class A:\n    x = 1\n\n\nA().|x\n", "def f(a):\n    return a.|b\n"].iter().enumerate() {
        nothing(&format!("create_no{n}"), code);
    }
}

#[test]
fn writes_what_a_class_inherits() {
    let store = "\
from abc import ABC, abstractmethod
from collections.abc import Mapping

LIMIT = 10


class Store(ABC):
    def __init__(self, path: str, *, limit: int = LIMIT) -> None:
        self.path = path

    @abstractmethod
    def load(self, key: str, *, limit: int = 3) -> list[int]: ...

    @property
    @abstractmethod
    def size(self) -> int: ...

    @abstractmethod
    async def close(self) -> None: ...

    @classmethod
    def make(cls, *args: str, near=LIMIT, **more) -> \"Store\":
        return cls(*args)
";
    let main = "\
from collections.abc import Mapping
from store import Store


class Memory(Store):
    pass


class Table(Mapping[str, int]):
    \"\"\"Rows.\"\"\"
";
    let files = [("store.py", store), ("main.py", main)];
    becomes("inherit", &files, &[
        ("main.py:Memory", "Implement", "", &["-    pass", "+    def load(self, key: str, *, limit: int = 3) -> list[int]:", "+        raise NotImplementedError", "+    @property", "+    def size(self) -> int:", "+    async def close(self) -> None:"]),
        ("main.py:Memory", "Override", "__init__", &["-from store import Store", "-    pass", "+from store import Store, LIMIT", "+    def __init__(self, path: str, *, limit: int = LIMIT) -> None:", "+        super().__init__(path, limit=limit)"]),
        ("main.py:Memory", "Override", "make", &["-from store import Store", "-    pass", "+from store import Store, LIMIT", "+    @classmethod", "+    def make(cls, *args: str, near=LIMIT, **more) -> Store:", "+        return super().make(*args, near=near, **more)"]),
        ("main.py:Table", "Implement", "", &["-from collections.abc import Mapping", "+from collections.abc import Mapping, Iterator", "+    def __iter__(self) -> Iterator[str]:", "+        raise NotImplementedError", "+    def __len__(self) -> int:", "+    def __getitem__(self, key: str) -> int:"]),
        ("main.py:Table", "Override", "get", &["+    def get(self, key, default=None):", "+        return super().get(key, default)"]),
    ]);
}

#[test]
fn turns_methods_into_properties() {
    let shop = "\
class Shop:
    def __init__(self, name: str) -> None:
        self.name = name
        self.carts = []

    def title(self) -> str:
        return self.name.upper()

    @property
    def busy(self) -> bool:
        return len(self.carts) > 3

    def clean(self) -> None:
        self.carts = []


class Big(Shop):
    def title(self) -> str:
        return super().title() + \"!\"
";
    let main = "from shop import Shop\n\n\ndef use(s: Shop) -> str:\n    s.clean()\n    s.name = \"b\"\n    return f\"{s.title()} {s.busy}\"\n";
    let files = [("shop.py", shop), ("main.py", main)];
    becomes("property", &files, &[
        ("shop.py:title", "into a property", "", &["+    @property", "-        return super().title() + \"!\"", "+        return super().title + \"!\"", "-    return f\"{s.title()} {s.busy}\"", "+    return f\"{s.title} {s.busy}\""]),
        ("shop.py:busy", "into a method", "", &["-    @property", "-    return f\"{s.title()} {s.busy}\"", "+    return f\"{s.title()} {s.busy()}\""]),
        ("shop.py:self.|name", "behind a property", "_name", &[
            "-        self.name = name", "-        return self.name.upper()", "+    @property", "+        self._name = name", "+    def name(self) -> str:", "+        return self._name", "+    @name.setter",
            "+    def name(self, value: str) -> None:", "+        self._name = value", "+        return self._name.upper()",
        ]),
    ]);
    let marked = shop.replace("def clean", "def |clean");
    let why = refactored("property_no", &[("pyproject.toml", PROJECT), ("shop.py", &marked), ("main.py", main)], "into a property", "").unwrap_err();
    assert!(why.contains("main.py:5") && why.contains("what it does"), "{why}");
}

#[test]
fn a_forgotten_await_is_an_error() {
    let main = "\
async def fetch() -> list[int]:
    return []


async def go():
    print(fetch()[0])
    for x in fetch():
        pass
    a, b = fetch()
    print(fetch() + [1])
    with fetch():
        pass
    fetch().append(1)
    print(len(fetch()), sorted(fetch()))
    (await fetch())[0]
    return [x for x in await fetch()]


def plain():
    return fetch()[0] if fetch() else 1
";
    let mut e = Engine::new("forgotten", &[("pyproject.toml", PROJECT), ("main.py", main)]);
    let mut said = e.found(&["main.py"], 1);
    said.sort_by_key(|d| d.split(':').nth(1).unwrap().parse::<u32>().unwrap());
    let lines: Vec<&str> = said.iter().map(|d| d.split(':').nth(1).unwrap()).collect();
    assert_eq!(lines, ["6", "7", "9", "10", "11", "13", "14", "14", "20"], "{said:#?}");
    assert!(e.found(&["main.py"], 2).iter().any(|d| d.contains("main.py:20: ") && d.contains("await")));
    assert!(said[0].contains("Is `await` missing?") && said[8].contains("needs an `async def`"), "{said:#?}");
    let fixes: Vec<Value> = actions(&mut e, "main.py", "quickfix").into_iter().filter(|a| a["title"] == "Add `await`").collect();
    let texts: Vec<&str> = fixes.iter().flat_map(|a| a["edit"]["changes"].as_object().unwrap().values()).map(|edits| edits[0]["newText"].as_str().unwrap()).collect();
    assert_eq!(texts.len(), 8, "{texts:?}");
    assert!(texts.contains(&"(await fetch())") && texts.contains(&"await fetch()"), "{texts:?}");
}

#[test]
fn writes_out_types() {
    let shop = "\
from contextlib import contextmanager


class Cart:
    def __init__(self, items, open=True):
        self.items = items
        self.open = open

    def busy(self):
        return len(self.items) > 3

    def me(self):
        return self

    def each(self):
        for i in range(3):
            yield str(i)

    def later(self):
        raise NotImplementedError

    async def load(self, path=None):
        return {\"a\": 1.5} if path else None


@contextmanager
def shop(name):
    yield Cart([1])


def odd(what):
    return what.zzz


def read(path):
    return open(path)
";
    let main = "import shop\n\n\ndef test():\n    c = shop.Cart([2], open=False)\n    c.load(\"x\")\n    with shop.shop(\"a\"):\n        pass\n    shop.read(\"a\")\n    shop.odd(zzz())\n";
    let mut e = Engine::new("annotate", &[("pyproject.toml", PROJECT), ("shop.py", shop), ("test_main.py", main)]);
    let cwd = e.root.to_str().unwrap().to_string();
    let now = e.ask("semadex/task", json!({"task": "annotate", "args": ["--apply"], "cwd": cwd}));
    let text = &changed(&e, &now["edit"])["shop.py"];
    let expected = shop
        .replace("from contextlib import contextmanager\n", "from collections.abc import Iterator\nfrom contextlib import contextmanager\nfrom io import TextIOWrapper\nfrom typing import Self\n")
        .replace("(self, items, open=True)", "(self, items: list[int], open: bool = True) -> None")
        .replace("busy(self)", "busy(self) -> bool")
        .replace("me(self)", "me(self) -> Self")
        .replace("each(self)", "each(self) -> Iterator[str]")
        .replace("path=None)", "path: str | None = None) -> dict[str, float] | None")
        .replace("shop(name)", "shop(name: str) -> Iterator[Cart]")
        .replace("read(path)", "read(path: str) -> TextIOWrapper");
    assert_eq!(*text, expected, "{text}\n{}", now["text"]);
    let said = now["text"].as_str().unwrap();
    assert!(said.contains("`what`, the result of `odd`") && said.contains("the result of `later`"), "{said}");
    // An older Python has other names for them.
    let old = PROJECT.replace("3.11", "3.8");
    let files = [("pyproject.toml", old.as_str()), ("a.py", "def |f(a=1):\n    return [1] if a else None\n")];
    let now = refactored("annotate_old", &files, "Write out", "").unwrap();
    assert_eq!(now["a.py"], "from typing import List, Optional\n\n\ndef f(a: int = 1) -> Optional[List[int]]:\n    return [1] if a else None\n", "{}", now["a.py"]);
}

#[test]
fn offers_other_ways_to_write_code() {
    let files = [("a.py", "def f(a, b):\n    if a:\n        x = 1\n    else:\n        x = 2\n    return \"%s-%s\" % (a, b), x\n")];
    becomes("rewrite", &files, &[
        ("a.py:if a", "`else`-block", "", &["-    if a:", "-        x = 1", "-    else:", "-        x = 2", "+    x = 1 if a else 2"]),
        ("a.py:\"%s", "format specifiers", "", &["-    return \"%s-%s\" % (a, b), x", "+    return \"{}-{}\".format(a, b), x"]),
    ]);
}

#[test]
fn lists_what_a_package_offers() {
    let mut e = Engine::new("offers", &[
        ("pyproject.toml", PROJECT),
        ("shop/__init__.py", "from shop.cart import Cart, total\n\n__all__ = [\"Cart\", \"total\"]\n"),
        ("shop/cart.py", "class Cart:\n    \"\"\"What is bought.\"\"\"\n\n    size: int = 0\n\n    def add(self, item: str) -> None:\n        \"\"\"Put it in.\"\"\"\n\n    def _hide(self): ...\n\n\ndef total(cart: Cart, *, rate: float = 1.0) -> float:\n    return rate\n"),
    ]);
    let cwd = e.root.clone();
    let mut run = |args: Value| {
        let now = e.ask("semadex/task", json!({"task": "package-api", "args": args, "cwd": cwd}));
        now["text"].as_str().or(now["output"].as_str()).unwrap_or_else(|| panic!("{now}")).to_string()
    };
    let all = run(json!(["shop"]));
    assert!(all.contains("class Cart") && all.contains("What is bought.") && all.contains("def total(cart: Cart, *, rate: float = 1.0) -> float"), "{all}");
    let one = run(json!(["shop", "Cart"]));
    assert!(one.contains("def add(self, item: str) -> None") && one.contains("size: int") && !one.contains("_hide"), "{one}");
    let one = run(json!(["shop", "Cart.add"]));
    assert!(one.contains("Put it in."), "{one}");
}

#[test]
fn creates_what_all_uses_need() {
    let files = [
        ("shop.py", "class Cart:\n    def owner(self):\n        return Owner(self)\n\n    def find(self) -> \"Owner\": ...\n\n\nclass Big(Cart):\n    def last(self) -> Owner: ...\n"),
        ("main.py", "from shop import Cart, load, NotThere\n\nload(1, unit=\"kg\")\nload(2, \"g\", deep=True)\ntry:\n    load(3)\nexcept NotThere:\n    pass\n\n\ndef use(c: Cart):\n    if not hasattr(c, \"x\"):\n        c.clear(1)\n    return sorted([1], key=order)\n"),
    ];
    becomes("needs", &files, &[
        // In front of the class that needs it while the module loads, with a name for `self`.
        ("shop.py:return |Owner", "Create the class", "", &["+class Owner:", "+    def __init__(self, cart: \"Cart\") -> None:", "+        self.cart = cart"]),
        // From where it is used, not only from its import.
        ("main.py:load(1", "Create the function `load` in shop.py", "", &["+def load(number: int, unit: str | None = None, deep: bool | None = None) -> None:", "+    raise NotImplementedError"]),
        ("main.py:except |NotThere", "Create the class `NotThere` in shop.py", "", &["+class NotThere(Exception):", "+    pass"]),
        ("main.py:c.|clear", "Create the method", "", &["+    def clear(self, number: int) -> None:", "+        raise NotImplementedError"]),
        ("main.py:key=|order", "Create the function", "", &["+def order():", "+    raise NotImplementedError"]),
    ]);
}

#[test]
fn leaves_properties_that_others_know() {
    let shop = "from typing import Protocol\n\n\nclass Named(Protocol):\n    def |title(self) -> str: ...\n";
    assert!(refactored("prop1", &[("pyproject.toml", PROJECT), ("shop.py", shop)], "into a property", "").unwrap_err().contains("protocol"));
    let shop = "import threading\n\n\nclass Worker(threading.Thread):\n    @property\n    def |name(self) -> str:\n        return \"a\"\n";
    assert!(refactored("prop2", &[("pyproject.toml", PROJECT), ("shop.py", shop)], "into a method", "").unwrap_err().contains("not part of the project"));
}

#[test]
fn writes_types_that_python_can_read() {
    let mut e = Engine::new("readable", &[
        ("pyproject.toml", PROJECT),
        ("shop.py", "import itertools\nimport functools\nimport multiprocessing\n\n\ndef pairs(a: list[int]):\n    return zip(a, a)\n\n\ndef near(a: list[int]):\n    return itertools.pairwise(a)\n\n\ndef keys(a: dict[str, int]):\n    return a.keys()\n\n\ndef queue():\n    return multiprocessing.Queue()\n\n\ndef part(a: list[int]):\n    return slice(1, 2)\n\n\ndef handed(a):\n    return 1\n\n\ndef told(a):\n    return 1\n\n\nclass Base:\n    def put(self, thing) -> object: ...\n\n    def give(self) -> object: ...\n\n\nclass Sub(Base):\n    def put(self, thing):\n        return 2\n\n    def give(self):\n        return \"a\"\n\n\ndef use(b, s: Sub):\n    handed(1)\n    told(1)\n    b.put(1)\n    s.put(2)\n    return map(handed, [\"a\"])\n"),
    ]);
    let cwd = e.root.clone();
    let now = e.ask("semadex/task", json!({"task": "annotate", "args": [], "cwd": cwd}));
    let all = now["data"]["written"].as_array().unwrap().iter().map(|w| w["text"].as_str().unwrap()).collect::<Vec<_>>();
    let wanted = [
        "pairs(a: list[int]) -> Iterator[tuple[int, int]]",
        "near(a: list[int]) -> Iterator[tuple[int, int]]",
        "keys(a: dict[str, int]) -> KeysView[str]",
        "queue() -> Queue",
        "part(a: list[int]) -> slice",
        // `map` calls it with something else, and so may `b.put`.
        "handed(a) -> int",
        "told(a: int) -> int",
        "put(thing) -> int",
        "give() -> str",
        "use(b, s: Sub) -> Iterator",
    ];
    assert_eq!(all, wanted, "{now:#}");
}

#[test]
fn names_mistakes_in_settings() {
    let e = Engine::new("settings", &[("pyproject.toml", PROJECT), ("a.py", "import os\n")]);
    let mut e = e;
    let uri = e.uri("pyproject.toml");
    for (text, line, level, message) in [
        ("[project]\nname = \"a\"\nversion =\n", 2, 1, "string values must be quoted"),
        ("[project]\nname = \"a\"\n[tool.ruff]\nline-length = \"x\"\n", 3, 1, "invalid type"),
        ("[project]\nname = \"a\"\nrequires-python = \"abc\"\n", 2, 1, "Failed to parse version"),
        ("[tool.ruff.lint]\nselect = [\"E\", \"ZZZ9\"]\n", 1, 2, "`ZZZ9`"),
        ("[tool.ty.rules]\nnothing = \"error\"\n", 1, 2, "`nothing`"),
    ] {
        std::fs::write(e.root.join("pyproject.toml"), text).unwrap();
        e.send(json!({"jsonrpc": "2.0", "method": "workspace/didChangeWatchedFiles", "params": {"changes": [{"uri": uri, "type": 2}]}}));
        let all = e.ask("workspace/diagnostic", json!({"previousResultIds": [], "files": [uri]}));
        let found = &all["items"][0]["items"][0];
        assert_eq!((found["range"]["start"]["line"].as_u64(), found["severity"].as_u64()), (Some(line), Some(level)), "{text}: {all}");
        assert!(found["message"].as_str().unwrap().contains(message), "{all}");
    }
}

#[test]
fn a_folder_rename_is_seen_without_restarting_the_engine() {
    let code = "from pkg.old.deep.module import value\nfrom pkg.new.deep.module import value\n";
    let files = [("pyproject.toml", PROJECT), ("app.py", code), ("pkg/__init__.py", ""),
        ("pkg/old/deep/module.py", "value = 1\n")];
    let mut e = Engine::new("renamed_folder", &files);
    let before = e.found(&["app.py"], 1);
    assert_eq!(before.len(), 1, "{before:?}");
    assert!(before[0].contains("pkg.new"), "{before:?}");
    std::fs::rename(e.root.join("pkg/old"), e.root.join("pkg/new")).unwrap();
    // The client may report only the files, not the renamed directories.
    let changes = json!([{"uri": e.uri("pkg/old/deep/module.py"), "type": 3},
        {"uri": e.uri("pkg/new/deep/module.py"), "type": 1}]);
    e.send(json!({"jsonrpc": "2.0", "method": "workspace/didChangeWatchedFiles", "params": {"changes": changes}}));
    let after = e.found(&["app.py"], 1);
    assert_eq!(after.len(), 1, "{after:?}");
    assert!(after[0].contains("pkg.old"), "{after:?}");
    let mut fresh = Engine::new("renamed_folder_fresh", &[("pyproject.toml", PROJECT), ("app.py", code), ("pkg/__init__.py", ""),
        ("pkg/new/deep/module.py", "value = 1\n")]);
    assert_eq!(after, fresh.found(&["app.py"], 1));
}

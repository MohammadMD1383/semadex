//! Talks to the built engine the way the core does.

mod runner;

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
    /// What the engine told beside its answers.
    notes: Vec<String>,
}

impl Engine {
    /// Starts in a new project with these files.
    fn new(name: &str, files: &[(&str, &str)]) -> Engine {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_dir_all(&root);
        for (path, text) in files {
            let p = root.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_semadex-php"))
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (to, from) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        let mut e = Engine { child, to, from, root, next: 0, notes: Vec::new() };
        let uri = e.uri("");
        e.ask("initialize", json!({"processId": null, "clientInfo": {"name": "semadex"}, "rootUri": uri, "workspaceFolders": [{"uri": uri, "name": "x"}],
            "capabilities": {"workspace": {"workspaceEdit": {"documentChanges": true, "resourceOperations": ["create", "rename", "delete"]}}, "window": {"workDoneProgress": true}, "textDocument": {"diagnostic": {},
                "codeAction": {"codeActionLiteralSupport": {"codeActionKind": {"valueSet": []}}, "dataSupport": true, "resolveSupport": {"properties": ["edit"]}}, "documentSymbol": {"hierarchicalDocumentSymbolSupport": true}}}}));
        e.send(json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}));
        e
    }

    fn uri(&self, path: &str) -> String {
        let full = if path.is_empty() { self.root.clone() } else { self.root.join(path) };
        tower_lsp_server::gen_lsp_types::Uri::from_file_path(&full)
            .expect("valid file path")
            .to_string()
            .trim_end_matches('/')
            .to_owned()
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
            if v["method"] == "semadex/note" {
                self.notes.push(v["params"]["message"].as_str().unwrap().to_owned());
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
        self.send(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": uri, "languageId": "php", "version": 1, "text": text}}}));
    }

    /// Changes a file on disk and says so.
    fn change(&mut self, path: &str, text: &str) {
        std::fs::write(self.root.join(path), text).unwrap();
        let uri = self.uri(path);
        self.send(json!({"jsonrpc": "2.0", "method": "workspace/didChangeWatchedFiles", "params": {"changes": [{"uri": uri, "type": 2}]}}));
    }

    /// Changes an open file, on disk as well.
    fn edit(&mut self, path: &str, text: &str) {
        let uri = self.uri(path);
        self.next += 1;
        self.send(json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {"textDocument": {"uri": uri, "version": self.next}, "contentChanges": [{"text": text}]}}));
        self.change(path, text);
    }

    /// Errors of an opened file as `line: message`.
    fn errors(&mut self, path: &str) -> Vec<String> {
        self.open(path);
        let uri = self.uri(path);
        let r = self.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
        lines(&r["items"], 1)
    }

    /// `workspace/diagnostic` as (path, errors).
    fn check_all(&mut self) -> Vec<(String, Vec<String>)> {
        let r = self.ask("workspace/diagnostic", json!({"previousResultIds": []}));
        let root = self.uri("") + "/";
        let mut out: Vec<_> = r["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f["uri"].as_str().unwrap().trim_start_matches(&root).to_owned(), lines(&f["items"], 1)))
            .collect();
        out.sort();
        out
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

const COMPOSER: (&str, &str) = ("composer.json", r#"{"require": {"php": ">=8.3"}, "autoload": {"psr-4": {"App\\": "src/"}}}"#);

/// Each of these stops PHP before the program runs. One file per rule.
const REFUSED: &[&str] = &[
    "while (1) { try { } finally { break; } }",
    "class A { public string $foo; } class B extends A { public private(set) string $foo; }",
    "trait T {} class C extends T {}",
    "class P { final private function __construct() {} } class C extends P { public function __construct() {} }",
    "class P { final public int $a = 1; } class C extends P { public int $a = 2; }",
    "function f(\\int $a) {}",
    "class C { public ?static $a = null; }",
    "function &f() { yield from [1]; }",
    "function f($a) { [array($b)] = $a; }",
    "function f($a) { [list($b)] = $a; }",
    "function f($a) { ['a' => $b, , 'c' => $d] = $a; }",
    "function f($a) { foreach ($a as &$this) {} }",
    "function f($a) { [&$y] = $a?->b; }",
    "function f($a) { return function () use ($a) { static $a; }; }",
    "function f() { try { } finally { goto end; } end: }",
    "class C { const A = [1]; } C::A[] = 2;",
    "break;",
    "function f() { continue 2; }",
    "while (true) { break 2; }",
    "$this = 1;",
    "foreach ([1] as $this) {}",
    "[$a, 'k' => $b] = [1];",
    "final class P {} class C extends P {}",
    "class P { final function f() {} } class C extends P { function f() {} }",
    "class P { function f(int $a) {} } class C extends P { function f(string $a) {} }",
    "class P { function f() {} } class C extends P { function f($a) {} }",
    "class P { function f(): int { return 1; } } class C extends P { function f(): string { return ''; } }",
    "class P { public function f() {} } class C extends P { private function f() {} }",
    "class P { function f() {} } class C extends P { static function f() {} }",
    "class P { public $x; } class C extends P { private $x; }",
    "abstract class P { abstract public function __construct(); } class C extends P { private function __construct() {} }",
    "interface I {} class C extends I {}",
    "class C implements Countable {}",
    "function f(): int { yield 1; }",
    "function f(int $a = 'x') {}",
    "class C { public int $x = null; }",
    "class C { function f() {} function f() {} }",
    "class C { abstract function f(); }",
    "function f($a, $a) {}",
    "function f(): void { return 1; }",
    "enum E { public $x; }",
    "echo match(1) { default => 1, default => 2 };",
    "goto nowhere;",
    "class C { function f( }",
    "$a === $b === $c;",
    "$a < $b < $c;",
    "$a == $b != $c;",
    "$a <=> $b <=> $c;",
    "isset(f());",
    "isset($a->b());",
    "isset(A::B);",
    "isset(true ? $a : 1);",
    "isset($a + 1);",
    "unset(f());",
    "unset($a?->b);",
    "unset($a?->b->c);",
    "unset($this);",
    "f() = 1;",
    "$a->b() = 1;",
    "(true ? $a : 1)[1] = 2;",
    "(true ? $a : 1)->x = 2;",
    "[1, 2][0] = 1;",
    "[1, 2][] = 1;",
    "(clone $a)->x = 1;",
    "(new A)->x = 1;",
    "(new A)[1] = 1;",
    "A::B[1] = 1;",
    "A::B->x = 1;",
    r#""abc"[1] = 1;"#,
    "$a?->b = 1;",
    "$a?->b->c = 1;",
    "$a?->b[1] = 1;",
    "$a?->b()[1] = 1;",
    "$x = &$a?->b;",
    "$x = &new A;",
    "$x = &(true ? $a : 1);",
    "[] = $a;",
    "[[]] = $a;",
    "[$a, f()] = [1, 2];",
    "[$a + 1] = $c;",
    "list(, ) = $c;",
    "[$a, 'x' => $b] = $c;",
    "[...$a] = $c;",
    "[$a?->b] = $c;",
    "$this = 1;",
    "[$this] = $a;",
    "foreach ($a as f()) {}",
    "foreach ($a as $this) {}",
    "foreach ($a as $a?->b) {}",
    "foreach ($a as [$k] => $b) {}",
    "foreach ($a as []) {}",
    "foreach ($a as $x + 1) {}",
    "f()++;",
    "$a->b()++;",
    "++$a?->b;",
    "$a?->b++;",
    "(true ? $a : 1)++;",
    "5++;",
    "f() += 1;",
    "(true ? $a : 1)[1]++;",
    "A::B++;",
    "$a[] ;",
    "$b = $a[];",
    "$b = $a[] + 1;",
    "isset($a[]);",
    "unset($a[]);",
    "return $a[];",
    "echo $a[1][];",
    "f(&$a);",
    "f(...$a, $b);",
    "function q($a = f()) {}",
    "function q($a = new class {}) {}",
    "function q($a = [1, f(2)]) {}",
    "function q($a = $b::class) {}",
    "function q($a = static::class) {}",
    "enum X: int { case A = f(); }",
    "x: x: echo 1;",
    "$a instanceof $b->c();",
    "$a instanceof f();",
    "$a = b = c;",
    "yield 1;",
    "function () use ($a, $a) {};",
    "function ($a) use ($a) {};",
    "function () use ($_GET) {};",
    "$a = [&f()];",
    "$a = [&$b?->c];",
    "$a = [, 1];",
    "$a = [1, , 2];",
    "function f() {} function F() {}",
    "class A { const B = [1]; } isset(A::B);",
    "(new ArrayObject)->x = 1;",
    "(new ArrayObject)[1] = 1;",
    "(new ArrayObject)[] = 1;",
    "function q($a = new ArrayObject(...[1])) {}",
    "$a[] ??= 1;",
    "[$a] += [1];",
    "foreach ($a[] as $b) {}",
    "$x = [&$a[]];",
    "$x = [$a[]];",
    "$a[]->b();",
    "function q() { yield $a[]; }",
    "$f = fn() => $a[];",
    r#""a$b" == "c" == 1;"#,
    "1 <> 2 <> 3;",
    "!$a == $b == $c;",
    "$a == !$b == $c;",
    "isset($a, f());",
    "isset((f()));",
    "isset(X);",
    r#"isset("a");"#,
    "isset($a = 1);",
    "isset(ArrayObject::class);",
    "unset($a[]);",
    "unset($a[][1]);",
    "unset(X);",
    "($a) = 1;",
    "($a)++;",
    r#"$a instanceof "X";"#,
    "function q($a = 1 instanceof ArrayObject) {}",
    "function q($a = $b) {}",
    "function q($a = [$b]) {}",
    r#"function q($a = "x$b") {}"#,
    "fn($a = f()) => 1;",
    "class Q { function a($a = static::X) {} const X = 1; }",
    "$x = & new ArrayObject;",
    r#"$x = &"a";"#,
    "$x = &PHP_EOL;",
    "$a = array(1, , 2);",
    "f([, $a]);",
    "yield;",
    "const Q = [1, 2]; Q[1] = 2;",
    "$a->b?->c = 1;",
    "strlen(...) = 1;",
    "echo $a, $b[];",
    "if ($a[]) {}",
    "while ($a = $b[]) {}",
    "$a ? $b[] : 1;",
    r#"$a = "x{$b[]}";"#,
    "throw $a[];",
    "function unset(): void {}",
    "function list() {}",
    "const FOR = 1;",
    "const TRUE = 1;",
    "use A\\B as static;",
    "use function A\\b as array;",
    "clone: echo 1;",
    "#[Readonly] class A {}",
    "$a = readonly;",
    "break: echo 1;",
    "class A { use self; }",
    "unset();",
    "isset();",
    "function f(self $a) {}",
    "function f() { return static::class; }",
    "function f() { return new parent; }",
    "class A { function f() { function g() { return self::class; } } }",
    "function f(?null $a) {}",
    "enum A { case class; }",
    "while (1) { break 0; }",
    "while (1) { continue view; }",
    "f(..., 1);",
    "function f(A&A $a) {}",
    "function f((A|B)&C $a) {}",
    "interface I { final function f(); }",
    "class A { use T { a as; } }",
    "$f = function() use () {};",
    "foreach ($a as &$b => $c) {}",
    "static $a; static $a;",
    "goto a; while (1) { a: }",
    "function f() { goto a; } a:",
    "[$a, $b] =& $c;",
    "new final class {};",
    "use A\\{};",
    "if (1) { use A; }",
    "function f() { const A = 1; }",
    "$a = \"\\u{110000}\";",
    "$a = \"\\u{zz}\";",
    "#[] class A {}",
    "$a = (real) 1;",
    "#[A] const B = 1, C = 2;",
    "echo 1, 2,;",
    "echo;",
    "fn() => 1();",
    "?> <?= ?> <?php",
    "class A { $a; }",
];

/// What PHP takes although it is close to the above.
const TAKEN: &[&str] = &[
    "while (1) { try { break; } finally { foreach ([1] as $a) { continue; } } }",
    "function f() { return \"${var} ${for['a']}\"; }",
    "class A { public protected(set) string $foo; } class B extends A { public string $foo; } class C extends A { public protected(set) string $foo; }",
    "function f(object $o) { return \"${o} {$o->a}\"; }",
    "function f(array $list) { return \"${list['a']}\"; }",
    "function f(array $a) { list('a' => $b, 'c' => list($d)) = $a; [, $e] = $a; return [$b, $d, $e]; }",
    "function f(array $a) { [&$b] = $a; $b = 1; return $a; }",
    "function f() { try { goto end; end: } finally { while (true) { break; } } }",
    "class P { final public int $a = 1; public int $b = 1; } class C extends P { public int $b = 2; }",
    "class P { private function __construct() {} } class C extends P { public function __construct() {} }",
    "class P { public function __construct() {} } class C extends P { private function __construct(int $a) {} }",
    r#"$p = 'é'; echo "{$p}\xFF", "\377$p\x80", "\u{ff}\xC3{$p}\xA9", `ls \xFF$p`, <<<A
        a\xFE{$p}\x9f
        A;"#,
    "isset(f()[1]);",
    "isset($a->b()->c);",
    "isset(($a));",
    "isset(A::B[1]);",
    "isset(A::$b);",
    r#"isset("abc"[1]);"#,
    "isset($a?->b);",
    "empty(f());",
    "unset($a->b()->c);",
    "unset(($a)[1]);",
    "unset(A::$b);",
    "f()[1] = 1;",
    "f()->x = 1;",
    "f()[] = 1;",
    "$x = &f();",
    "$x = &$a[1];",
    "[$a, $b] = [1, 2];",
    "[f()[1]] = [1];",
    "[$a, [$b, $c]] = $c;",
    "list($a, , $b) = $c;",
    "foreach ($a as $k => [$b, $c]) {}",
    "foreach ($a as &$b) {}",
    "foreach (f() as &$b) {}",
    "foreach ([1] as &$b) {}",
    "f($a[]);",
    "$a[][1] = 2;",
    "$a[]++;",
    "$a[] += 1;",
    "class A { const B = [1]; public static $b; } A::$b->x = 1; A::$b[] = 1; unset(A::$b[1]);",
    "class A { const B = [1]; public static $b; } unset(A::$b);",
    "class A { const B = [1]; } isset(A::B[1]);",
    "[$a[], $b->c, $d[1][]] = $c;",
    "[&$a, [&$b]] = $c;",
    "foreach ($a as $b[]) {}",
    "foreach ($a as $b->c => $d[1]) {}",
    "foreach ($a as [&$b]) {}",
    "foreach ($a[] as &$b) {}",
    "$x = &$a[];",
    "$a[]->b = 1;",
    "$a[]['x'] = 1;",
    "function &q() { return $a[]; }",
    "new ArrayObject($a[]);",
    "$a->b[]->c[] = 1;",
    "$f = fn() => yield 1;",
    "$$a[] = 1;",
    "1 < 2 == 3 > 4;",
    "$a == $b && $b == $c;",
    "$a == ($b == $c);",
    "$a = $b == $c = $d;",
    "isset($this);",
    "isset($$a);",
    "isset((($a)));",
    "isset(($a[1]));",
    "isset(($a->b));",
    "isset(f()->x);",
    "isset([1][0]);",
    "empty($a + 1);",
    "unset($a, $b->c);",
    "unset($$a);",
    "unset(f()->x);",
    "unset(f()[1]);",
    "++$a[1]; --$a->b; $a[1]--;",
    "($a)[1] = 2;",
    "(($a))->x = 2;",
    "$a instanceof ArrayObject;",
    "$a instanceof static;",
    "class T { static $c; function a() { return $this instanceof self || $this instanceof static || $this instanceof self::$c; } }",
    "$a instanceof $b[1];",
    "$a instanceof $b::$c;",
    r#"$a instanceof ("X");"#,
    "!$a instanceof ArrayObject;",
    "$a instanceof ArrayObject instanceof ArrayObject;",
    "function q() { x: echo 1; } function r() { x: echo 1; }",
    "if ($a) { function q() {} } function q() {}",
    "if ($a) { function q() {} } else { function q() {} }",
    "function q($a = PHP_INT_MAX * 2, $b = [1, 'x' => ArrayObject::ARRAY_AS_PROPS | 1], $c = -1, $d = __DIR__ . '/x', $e = null ?? 1) {}",
    "class Q { public static int $a = 1; }",
    "class Q { public function __construct(public readonly int $a = 1) {} }",
    "$x = &$a->b()->c;",
    "$x = &$a->b();",
    "$x = &A::$b;",
    "$a = [1, 2, ];",
    "list(, $a) = $b;",
    "[, $a] = $b;",
    "[[, $a], $c] = $b;",
    "foreach ($b as [, $a]) {}",
    "$f = function () { return yield; };",
    "$a?->b['x'];",
    "isset($a?->b['x']);",
    "$a?->b()->c()->d;",
    "$a[f()?->x] = 1;",
    "$a->{$b?->c} = 1;",
    "f()[$a?->b] = 1;",
    "static::$a = 1;",
    "$a::$b['x'] = 1;",
    "f()::$b = 1;",
    r#""a"::$b = 1;"#,
    "clone($a)->b;",
    "print($a) && print($b);",
    "$a and $b or $c xor $d;",
    "$a . -$b . +$c;",
    "-$a ** -$b ** $c;",
    "(int) $a ** 2;",
    "$a = $b += $c ??= $d .= 1;",
    r#"$a + $b << 2 . "x";"#,
    "$a > $b === $c < $d;",
    "@$a[1]++;",
    "@f() ?: 1;",
    "return new class extends ArrayObject { public $a = 1; };",
    "f(...)->x;",
    "$a->b(...);",
    "f(function() { yield 1; });",
    "while (1) { break (1); }",
    "a: while (1) { goto a; }",
    "goto b; b: echo 1;",
    "while (1) { goto c; } c: echo 1;",
    r#"$a = "\u{1F600} \\u{zz} \u";"#,
    r"$a = '\u{zz}';",
    "$a = <<<'X'\n\\u{zz}\nX;",
    "function enum() {} function readonly() {} readonly(); function self() {}",
    "function f() { return function(self $a) { return static::class; }; }",
    "function f() { return new class { const A = self::class; function g(self $x) {} }; }",
    "$f = static fn() => static::class; echo self::class;",
    "class A { var $a; use T { a as protected; b as c; } }",
    "use A\\{B, C,};",
    "use A\\array;",
    "echo 1 ?> <?= 1, 2 ?> <?php",
    "class A { const FOR = 1; function list() {} function unset() {} } A::list(); (new A)->unset(); echo A::FOR;",
    "function f(?A $a, A&B $b, (A&B)|C $c) {}",
    "if (1) { function f() { static $a; } function g() { static $a; } }",
];

#[test]
fn what_php_refuses_is_an_error() {
    let files: Vec<(String, String)> = REFUSED.iter().enumerate().map(|(i, code)| (format!("src/c{i:03}.php"), format!("<?php\nnamespace N{i};\nuse Countable;\n{code}\n"))).collect();
    let mut all: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    all.push(COMPOSER);
    let mut e = Engine::new("refused", &all);
    let missed: Vec<_> = e.check_all().into_iter().filter(|(_, errors)| errors.is_empty()).map(|(p, _)| REFUSED[p[5..8].parse::<usize>().unwrap()]).collect();
    assert!(missed.is_empty(), "{missed:#?}");
    assert_eq!(e.check_all().len(), REFUSED.len());
}

/// Mistakes in other languages inside PHP, each with the line and a word of what is told.
const EMBEDDED_WRONG: &[(&str, u64, &str)] = &[
    ("<script>let x = ;</script>", 1, "javascript_syntax"),
    ("<script>function f(a { return <?= $a ?>; }</script>", 1, "javascript_syntax"),
    ("<a onclick=\"go(1;\">x</a>", 1, "javascript_syntax"),
    ("<style>.a { color: red; .b } p { margin 0; }</style>", 1, "css_syntax"),
    ("<style>@media (min-width: 3px) { a { color: red; }</style>", 1, "css_syntax"),
    ("<div class=\"a\" class=\"b\">x</div>", 1, "html_syntax"),
    ("<html><body><div><span></div></body></html>", 1, "html_syntax"),
    ("<script type=\"application/json\">{\"a\": 1,}</script>", 1, "json_syntax"),
    ("<?php\n(new PDO(''))->query(\"SELEC * FROM users\");", 2, "sql_syntax"),
    ("<?php\n(new PDO(''))->query(\"SELECT * FROM users WHERE\");", 2, "sql_syntax"),
    ("<?php\n(new PDO(''))->query(\"SELECT a, FROM users WHERE id = $id\");", 2, "sql_syntax"),
    ("<?php\n(new PDO(''))->prepare('INSERT INTO t (a, b VALUES (?, ?)');", 2, "sql_syntax"),
    ("<?php\n$sql = 'UPDATE t SET a = 1 WHER id = 3';", 2, "sql_syntax"),
    ("<?php\n$sql = <<<SQL\n  SELECT id\n  FROM users ORDER id\n  SQL;", 4, "sql_syntax"),
    ("<?php\n$js = <<<JS\nconst a = [1, 2;\nJS;", 3, "javascript_syntax"),
];

const EMBEDDED_RIGHT: &[&str] = &[
    "<html><body <?php if ($x) { ?>class=\"a\"<?php } else { ?>class=\"b\"<?php } ?>><ul><li>one<li>two</ul><br><p>one<p>two</body></html>",
    "<script>const c = <?= json_encode($a) ?>; f(<?php echo $b; ?>);</script>",
    "<script><?php if ($x): ?>let y = 1;<?php else: ?>let y = 2;<?php endif; ?></script>",
    "<script type=\"module\">import a from './a.js'; await a();</script>",
    "<script type=\"text/template\"><div {x}></script>",
    "<style>.a { color: <?= $c ?>; width: calc(100% - 3px) } @media print { .b { x: y } } .c { &:hover { color: red } }</style>",
    "<?php $js = <<<JS\n    import Echo from 'laravel-echo';\n    window.Echo = new Echo({ key: import.meta.env.KEY });\n    JS;\n$js = <<<JS\n    var let = 010; with (a) b();\n    JS;",
    "<div><?php include 'end.php';",
    "<?php $db->query('SELECT * FROM `users` WHERE id IN (' . implode(',', $ids) . ')');",
    "<?php $db->query(\"SELECT * FROM $table WHERE $column = :id LIMIT 5\");",
    "<?php $db->query('SELECT [update], n.[id] FROM {select} n JOIN {{%users}} u ON [[u.id]] = {n}.a[1] WHERE [id] IN (:ids[])');",
    "<?php $db->query(\"SELECT LOWER(rdb\\$name) FROM rdb\\$relations\"); $db->query('SELECT MAX(a) FROM {stats_' . $s . '}');",
    "<?php $sql = 'SELECT MIN(s.t) FROM (SELECT c.time AS t FROM a c '; $db->query($sql . ') s');",
    "<?php $db->query('SELECT * FROM users' . ($x ? ' WHERE a = 1' : ''));",
    "<?php $db->query(sprintf('SELECT %s FROM %s WHERE id = %d', $a, $b, $c));",
    "<?php $a = 'Select a user from the list'; $b = 'Update your profile'; $c = 'Delete the file from disk?'; $d = 'SELECT ... FROM ...';",
    "<?php $db->exec('CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, a VARCHAR(20)) ENGINE=InnoDB');",
    "<?php $db->exec('INSERT INTO t SET a = 1 ON DUPLICATE KEY UPDATE a = 2'); $db->exec('PRAGMA foreign_keys = ON');",
    "<?php $db->query('SELECT a FROM t FORCE INDEX (i) WHERE a = 1'); $db->query('SHOW TABLES');",
    "<?php $dom->query('div.a > span'); $x->query('select');",
    "<?php $h = '<div>' . $x . '</div>'; $i = '<div class=\"'; $j = '</div>';",
];

#[test]
fn other_languages_in_php_are_read() {
    let name = |i: usize, kind: &str| format!("src/{kind}{i:03}.php");
    let mut files: Vec<(String, &str)> = EMBEDDED_WRONG.iter().enumerate().map(|(i, w)| (name(i, "wrong"), w.0)).collect();
    files.extend(EMBEDDED_RIGHT.iter().enumerate().map(|(i, code)| (name(i, "right"), *code)));
    let mut all: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), *t)).collect();
    all.push(COMPOSER);
    let mut e = Engine::new("embedded", &all);
    let r = e.ask("workspace/diagnostic", json!({"previousResultIds": []}));
    let mut found: Vec<(String, u64, String)> = Vec::new();
    for f in r["items"].as_array().unwrap() {
        let file = f["uri"].as_str().unwrap().rsplit('/').next().unwrap();
        for d in f["items"].as_array().unwrap().iter().filter(|d| d["code"].as_str().is_some_and(|c| c.ends_with("_syntax") || c == "compile_error")) {
            found.push((format!("src/{file}"), d["range"]["start"]["line"].as_u64().unwrap() + 1, d["code"].as_str().unwrap().into()));
        }
    }
    found.dedup();
    found.sort();
    let wanted: Vec<_> = EMBEDDED_WRONG.iter().enumerate().map(|(i, (_, line, code))| (name(i, "wrong"), *line, (*code).to_owned())).collect();
    assert_eq!(found, wanted);
}

#[test]
fn what_php_takes_is_no_compile_error() {
    let files: Vec<(String, String)> = TAKEN.iter().enumerate().map(|(i, code)| (format!("src/t{i:03}.php"), format!("<?php\nnamespace N{i};\nuse ArrayObject;\n{code}\n"))).collect();
    let mut all: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    all.push(COMPOSER);
    let mut e = Engine::new("taken", &all);
    let wrong: Vec<_> = e
        .check_all()
        .into_iter()
        .flat_map(|(p, errors)| errors.into_iter().map(move |m| (p.clone(), m)))
        .filter(|(_, m)| !["not found", "Undefined", "nknown", "null"].iter().any(|k| m.contains(k)))
        .map(|(p, m)| (TAKEN[p[5..8].parse::<usize>().unwrap()], m))
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// PHP 8.6 refuses to declare each of these.
const DECLARED_WRONG: &[&str] = &[
    "trait T { function f(int $a) {} } class P { use T; } class A extends P { function f(string $a) {} }",
    "trait T { abstract function f(): self; } class A { use T; function f(): ?self {} }",
    "trait U { abstract function f(int $a); } trait T { use U; } class A { use T; function f(string $a) {} }",
    r"#[\Attribute] interface A {}",
    r"#[\Attribute] trait A {}",
    r"#[\Attribute] enum A {}",
    r"#[\Attribute] abstract class A {}",
    r"#[\Deprecated] class A {}",
    r"#[\NoDiscard] function f(): void {}",
    r"class A { public int $x { #[\NoDiscard] get => 1; } }",
    r"class A { #[\Override] function f() {} }",
    r"class A { #[\Override] public $f; }",
    r"class A { #[\Override] function __construct() {} }",
    r"class P { function __construct() {} } class A extends P { #[\Override] function __construct() {} }",
    r"class P { private function f() {} } class A extends P { #[\Override] function f() {} }",
    "class A { function f() { return parent::f(); } }",
    "class A { function f() { return new parent; } }",
    "class A { const CLASS = 1; }",
    "class A { final private const X = 1; }",
    r#"class A { const int X = "a"; }"#,
    "class P { final const X = 1; } class A extends P { const X = 2; }",
    "class P { public const X = 1; } class A extends P { protected const X = 2; }",
    "class P { const int X = 1; } class A extends P { const X = 2; }",
    r#"class P { const int X = 1; } class A extends P { const string X = "2"; }"#,
    "class P { public int $x; } class A extends P { public $x; }",
    "class P { public $x; } class A extends P { public int $x; }",
    "class P { public int $x; } class A extends P { public ?int $x; }",
    "class P { public $x; } class A extends P { public static $x; }",
    "class P { public readonly int $x; } class A extends P { public int $x; }",
    "class P { public int $x; } class A extends P { public readonly int $x; }",
    "class P { } readonly class A extends P { }",
    "readonly class P { } class A extends P { }",
    r"class A { private \DateTime $x = null; }",
    r"function f(\DateTime $x = 5) {}",
    r#"function f(callable $x = "a") {}"#,
    r"use X\Foo; class Foo {}",
    r"class Foo {} use X\Foo;",
    r"use function X\foo; function foo() {}",
    r"function foo() {} use function X\foo;",
    r"use const X\FOO; const FOO = 1;",
    r"use X\{Foo}; class Foo {}",
    r"use X\Foo; interface Foo {}",
    r"use X\Foo; if (1) { class Foo {} }",
    r"use X\Never;",
    r"use X\Mixed;",
    r"use X\Int; ",
    r"use X\Foo as String;",
    "$f = fn &() => $a?->b;",
    "$f = fn &() => $a?->b->c;",
    "function &f($a) { return $a?->b; }",
    "class A { public int $x { &get => $this->y?->z; } }",
    "class A { public int $x { set(string $v) => 1; } }",
    "class A { public int $x { set($v) => 1; } }",
    "class P { function f() {} } abstract class A extends P { abstract function f(); }",
    "interface I { function f(int $a); } class A implements I { function f(string $a) {} }",
    "interface I { function f(int $a); } class A implements I { function f() {} }",
    "interface I { function f(): int; } class A implements I { function f() {} }",
    "interface I { function f(): static; } class A implements I { function f(): self {} }",
    "interface I { function f(): mixed; } class A implements I { function f() {} }",
    "interface I { function f(): mixed; } class A implements I { function f(): void {} }",
    "interface I { function f(): void; } class A implements I { function f(): mixed {} }",
    "trait T { abstract function f(int $a); } class A { use T; function f(string $a) {} }",
    "class P { function f(...$a) {} } class A extends P { function f($a) {} }",
    "class P { function f(int $a) {} } class A extends P { function f(string ...$a) {} }",
    "class P { function &f() {} } class A extends P { function f() {} }",
    "class P { function f(int $a = null) {} } class A extends P { function f(int $a) {} }",
    r"class P { function f(callable $a) {} } class A extends P { function f(\Closure $a) {} }",
    "class P { function f(): float {} } class A extends P { function f(): int {} }",
    r"class A implements \Countable { function count($a) {} }",
    "class P { function f($a) {} } class A extends P { function f(int $a) {} }",
    "class P { public $x; } class A extends P { function __construct(public int $x) {} }",
    "interface I { function f(); } interface J extends I { function f($a); }",
    "class A { public $a; public $a; }",
    "class A { const A = 1; const A = 2; }",
    "class A { function __construct(public $a) {} public $a; }",
    "interface I { private function f(); }",
    "class A { abstract function f(); }",
    "abstract class A { abstract function f() {} }",
    "class A { function f(); }",
    "class A { static function __construct() {} }",
    "class A { function __get($a, $b) {} }",
    "class A { static function __call($a, $b) {} }",
    "class A { function __callStatic($a, $b) {} }",
    "class A { function __toString(): int {} }",
    "class A { function __isset($a): int {} }",
    "class A { function __construct(): void {} }",
    "class A { function __clone($a) {} }",
    "enum E { public $a; }",
    "enum E { case A; case A; }",
    "enum E { function __get($a) {} }",
    "enum E { case A; const A = 1; }",
];

/// And takes these.
const DECLARED_RIGHT: &[&str] = &[
    r"trait T { #[\Override] function f() {} }",
    "class A { function f() { return function() { return parent::f(); }; } }",
    "trait A { function f() { return parent::f(); } }",
    "class A { const float X = 1; }",
    "interface P { const X = 1; } class A implements P { const X = 2; }",
    "class P { public int|string $x; } class A extends P { public string|int $x; }",
    r"class A { private ?\DateTime $x = null; }",
    r"function f(\DateTime $x = null) {}",
    "function f(iterable $x = []) {} function g(mixed $x = 5) {} function h(object $x = null){}",
    r"use X\Resource; use X\Enum; use X\Numeric;",
    r"use function X\int; ",
    "class A { public int $x { set(int|string $v) => 1; } }",
    "interface I { function f(): iterable; } class A implements I { function f(): array {} }",
    "interface I { function f(): self; } class A implements I { function f(): static {} }",
    "interface I { function f(): self; } class A implements I { function f(): A {} }",
    "interface I { function f(): void; } class A implements I { function f(): never {} }",
    "trait T { function f(int $a) {} } class A { use T; function f(string $a) {} }",
    "class P { function f($a, $b) {} } class A extends P { function f(...$a) {} }",
    "trait T { abstract function f(): self; } class A { use T; function f(): self {} }",
    "trait T { abstract function f($a, self $b); } class A { use T; function f($a, A $b) {} }",
    r"trait T { function f() {} } class P { use T; } class A extends P { #[\Override] function f() {} }",
    r"trait T { function f(int $a) {} } class P { use T { f as g; } function f(string $a) {} } class A extends P { #[\Override] function g(int $a) {} }",
    "class P { function f() {} } class A extends P { function &f() {} }",
    r"class P { function f(): callable {} } class A extends P { function f(): \Closure {} }",
    r"class P { function f(): \Traversable {} } class A extends P { function f(): \Generator {} }",
    "class P { function f(): object {} } class A extends P { function f(): static {} }",
    "class P { private function f(): int {} } class A extends P { function f(): string {} }",
    r#"class P { function f(): \Stringable {} } class S { function __toString() {return "";} } class A extends P { function f(): S {} }"#,
    r"class A implements \IteratorAggregate { function getIterator(): array {} }",
    "class P { function f($a) {} } class A extends P { function f(mixed $a) {} }",
    r#"enum E implements \Countable { function count(): string { return ""; } }"#,
    "class A { private function __get($a) {} }",
];

#[test]
fn classes_and_functions_are_declared_as_php_does_it() {
    let composer = ("composer.json", r#"{"require": {"php": ">=8.5"}, "autoload": {"psr-4": {"App\\": "src/"}}}"#);
    let all: Vec<(bool, &str)> = DECLARED_WRONG.iter().map(|c| (true, *c)).chain(DECLARED_RIGHT.iter().map(|c| (false, *c))).collect();
    let mut texts: Vec<(String, String)> = all.iter().enumerate().map(|(i, (_, code))| (format!("src/d{i:03}.php"), format!("<?php\nnamespace N{i};\n{code}\n"))).collect();
    // `strict_types` and namespaces of their own.
    let alone = [
        (true, "namespace A; declare(strict_types=1);"),
        (true, "echo 1; declare(strict_types=1);"),
        (true, "declare(strict_types=1) { }"),
        (false, "declare(ticks=1); declare(strict_types=1);"),
        (false, "declare(ticks=1, strict_types=1);"),
        (false, "/** x */ declare(strict_types=1); namespace B; use B\\Foo; class Foo {}"),
        (false, "namespace C; class Foo {} use C\\Foo;"),
    ];
    let all: Vec<(bool, &str)> = all.into_iter().chain(alone).collect();
    texts.extend(alone.iter().enumerate().map(|(i, (_, code))| (format!("src/e{i:03}.php"), format!("<?php\n{code}\n"))));
    let mut files: Vec<(&str, &str)> = texts.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    files.push(composer);
    let told = Engine::new("declared", &files).check_all();
    let errors = |path: &str| told.iter().filter(|(p, _)| p == path).flat_map(|(_, e)| e.clone()).filter(|m| !m.contains("can reach its end")).collect::<Vec<_>>();
    let not_seen: Vec<_> = all.iter().zip(&texts).filter(|((wrong, _), (path, _))| *wrong == errors(path).is_empty()).map(|((_, code), (path, _))| (code, errors(path))).collect();
    assert!(not_seen.is_empty(), "{not_seen:#?}");
}

/// Every call around it reads each argument, several times.
#[test]
fn deeply_nested_calls_take_no_time() {
    let nested = |call: &str| (0..40).fold("$a".to_owned(), |inner, _| call.replace('%', &inner));
    let code = format!("<?php\nfunction f(array $a, array $b) {{ return {}; }}\nfunction g(string $a) {{ return {}; }}\n", nested("array_merge(%, $b)"), nested("trim(%)"));
    let started = std::time::Instant::now();
    let mut e = Engine::new("nested", &[COMPOSER, ("src/deep.php", &code)]);
    assert_eq!(e.errors("src/deep.php"), Vec::<String>::new());
    assert!(started.elapsed().as_secs() < 30);
}

/// Correct, and close to what the rules look for.
const FINE: &str = r#"<?php
declare(strict_types=1);
namespace App;

abstract class Base {
    protected int $n = 1;
    public float $f = 1;
    public function __construct(protected ?string $s = null) {}
    protected function f(int $a, string ...$rest): iterable { return []; }
    private function own(): int { return 1; }
    abstract public function g(): ?Base;
}
final class Fine extends Base {
    public function __construct(private readonly array $items) { parent::__construct(null); }
    public function f(int|string $a, ?string $b = null, mixed ...$rest): \Generator { yield 1; }
    private function own(string $different): string { return $different; }
    public function g(): self { return $this; }
    public function h(array $rows): array {
        foreach ($rows as ['id' => $id, 'name' => [$first, $last]]) {
            while (true) {
                switch ($id) { case 1: break 3; default: continue 2; }
            }
        }
        [, $x] = $rows;
        ['a' => $y] = $rows;
        $last = null;
        array_walk($rows, function ($r) use (&$last) { $last = $r; });
        $set = function (int $n = 1, float $m = 2, ?array $o = null): void {};
        $set();
        return [$x, $y, $last, $first ?? null, strlen((string) $id), $this->items];
    }
    public function maybe(int|string $v): string { return is_int($v) ? (string) $v : $v; }
}
if (function_exists('apcu_fetch_all')) { apcu_fetch_all(); }
if (class_exists(\Missing\Thing::class)) { new \Missing\Thing(); }
try { (new Fine([]))->h([]); } catch (\Missing\Error $e) { }
"#;

#[test]
fn correct_code_has_no_errors() {
    let mut e = Engine::new("fine", &[COMPOSER, ("src/Fine.php", FINE)]);
    assert_eq!(e.errors("src/Fine.php"), Vec::<String>::new());
    assert_eq!(e.check_all(), [("src/Fine.php".to_owned(), vec![])]);
}

const WRONG: &str = r#"<?php
declare(strict_types=1);
namespace App;

final class Wrong {
    private int $n = 0;
    /** @param int $documented */
    public function f(int $a, $documented): string {
        $this->missing();
        $this->f(1);
        $this->f([], 1);
        $this->f(1, 'a');
        new Nowhere();
        strlenn('a');
        return $undefined;
    }
}
"#;

#[test]
fn certain_mistakes_are_errors_and_doubts_are_not() {
    let mut e = Engine::new("wrong", &[COMPOSER, ("src/Wrong.php", WRONG)]);
    let one = e.errors("src/Wrong.php");
    let at: Vec<&str> = one.iter().map(|l| l.split(':').next().unwrap()).collect();
    assert_eq!(at, ["9", "10", "11", "13", "14", "15"], "{one:#?}");
    assert_eq!(e.check_all()[0].1, one, "both ways of checking agree");
}

#[test]
fn libraries_are_not_checked_but_known() {
    let lib = "<?php\nnamespace Lib;\nclass A { function f(int $a) {} }\nbreak;\n";
    let user = "<?php\nnamespace App;\n(new \\Lib\\A)->f([]);\n";
    let installed = r#"{"packages": [{"name": "lib/a", "install-path": "../lib/a", "autoload": {"psr-4": {"Lib\\": "src/"}}}]}"#;
    let mut e = Engine::new(
        "library",
        &[
            COMPOSER,
            ("vendor/autoload.php", "<?php\n"),
            ("vendor/composer/installed.json", installed),
            ("vendor/composer/autoload_psr4.php", "<?php\n$vendorDir = dirname(__DIR__);\nreturn array('Lib\\\\' => array($vendorDir . '/lib/a/src'));\n"),
            ("vendor/lib/a/src/A.php", lib),
            ("src/User.php", user),
        ],
    );
    let all = e.check_all();
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].1.len(), 1, "{all:?}");
}

/// Each line works when it runs, though the types PHPantom has say otherwise.
const DOUBTFUL: &str = r#"<?php
declare(strict_types=1);
namespace App;

use function App\Fn\defer;

class Registry {
    /** @var Registry */
    protected $other;
    protected ?\Closure $maker = null;

    /** @return ($name is class-string<T> ? T : mixed) @template T of object @param string|class-string<T> $name */
    public function make($name) { return $name; }
    /** @return Registry */
    public function next(int $a = 0) { return $this; }
    /** @return array<int, Registry> */
    public function all() { return []; }

    public function run(\Closure|int $default, Registry $r): void {
        defer();
        \defer();
        $r->make('some.name')->anything();
        $r->all()[0]->anything();
        $this->other->next(1, 2);
        $this->other->anything();
        $this->next()->next('a');
        ($this->maker)(1)->anything();
        $default instanceof \Closure ? $default() : $default;
        if (method_exists($r, 'later')) {
            $r->later();
        }
        new \DatePeriod(new \DateTime(), new \DateInterval('P1D'), 5);
    }
}
"#;

/// Each of these was once told as a mistake in a well-known project.
#[test]
fn unusual_but_right_code_is_not_told() {
    let text = r##"<?php
namespace App;

final class Holder {
    public const A = 1;
    /** @var array<string, mixed> */
    public array $x = [];
    public ?\stdClass $p = null;
    public static function make(): static { return new static(); }
    public function name(): string { return 'a'; }
    /** @uses name() */
    public function used(): string { return $this->name(); }
}
/** @param Holder::A|2 $kind */
function kinds(int $kind): int { return $kind; }
/** @return \Generator<int, Holder> */
function inner(): \Generator { yield new Holder(); }
/** @return \Generator<int, Holder> */
function outer(): \Generator { yield from inner(); }
class Closures {
    public function run(): string {
        $one = fn(self $other): string => $other->word();
        $two = function (): static { return $this; };
        return $one($this) . $two()->word();
    }
    private function word(): string { return 'w'; }
}
function xml(\SimpleXMLElement $a): void {
    foreach ($a->{'x-y'}->children() as $child) {
        echo $child->getName();
    }
}
function big(\GMP $n): string { return (string) $n . "$n"; }
function dates(\DateTimeImmutable $a, \DateTimeImmutable $b): \DatePeriod {
    return new \DatePeriod($a, new \DateInterval('P1D'), $b);
}
function replaced(string $s): string { return trim(strtr($s, ['a' => 'b'])); }
foreach (outer() as $h) {
    echo $h->name(), kinds(Holder::A);
}
"##;
    let mut e = Engine::new("unusual", &[COMPOSER, ("src/a.php", text)]);
    e.open("src/a.php");
    let uri = e.uri("src/a.php");
    let all = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}))["items"].clone();
    for severity in [1, 2] {
        assert_eq!(lines(&all, severity), Vec::<String>::new(), "{all:#}");
    }
}

/// What a library writes that runs on several versions of PHP, as Guzzle does.
#[test]
fn code_for_several_versions_is_right() {
    let text = r##"<?php
namespace App;

class Failed extends \RuntimeException {}
interface Job {
    /** @throws \LogicException if there is nothing to do */
    public function wait(): void;
}
final class Holder {
    private int $count = 0;
    /** @throws \LogicException */
    public function sure(): void { throw new \LogicException('no'); }
    public function run(Job $job): void {
        try {
            $job->wait();
        } catch (Failed $e) {
        }
        try {
            $this->sure();
        } catch (Failed $e) { // told
        }
    }
    public function digest(string $algorithm): ?string {
        $h = \hash($algorithm, 'a');
        return $h === false ? null : $h;
    }
    private static function isNew(): bool { return \PHP_VERSION_ID >= 80100 && \class_exists('Fiber'); }
    public function later(): int {
        if (!self::isNew()) {
            return 0;
        }
        \Fiber::suspend();
        return \constant('CURLOPT_PROTOCOLS_STR') + \CURLOPT_PROTOCOLS_STR;
    }
    public function now(): void {
        \Fiber::suspend(); // told
    }
}
function look(Holder $x): int {
    $read = static function (Holder $x) { return $x->count; };
    return \Closure::bind(static function (Holder $x) { return $x->count; }, null, Holder::class)($x)
        + \Closure::bind($read, null, Holder::class)($x)
        + $x->count; // told
}
"##;
    let mut e = Engine::new("versions", &[("composer.json", r#"{"require": {"php": ">=7.4", "ext-curl": "*"}, "autoload": {"psr-4": {"App\\": "src/"}}}"#), ("src/a.php", text)]);
    e.open("src/a.php");
    let uri = e.uri("src/a.php");
    let all = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}))["items"].clone();
    let mut told: Vec<u64> = all.as_array().unwrap().iter().filter(|d| d["severity"] != 3 && d["severity"] != 4).map(|d| d["range"]["start"]["line"].as_u64().unwrap()).collect();
    told.sort();
    told.dedup();
    let expected: Vec<u64> = text.lines().zip(0..).filter(|(l, _)| l.contains("// told")).map(|(_, n)| n).collect();
    assert_eq!(told, expected, "{all:#}");
}

/// What a large project of Drupal showed: each of these was told as a mistake.
#[test]
fn what_every_version_takes_is_right_for_an_old_one() {
    let composer = r#"{"require": {"php": ">=7.2"}, "autoload": {"psr-4": {"": "src/"}}}"#;
    let code = r#"<?php
trait Has {
    // The final $values are here.
    /** Never final $values. */
    protected $values = [];
}
abstract class Model { use Has; const A = 1; const B = self::A . 'b'; }
class Post extends Model {
    protected $values = ['id' => 1];
    public function __construct(string $f = self::B, array $o = [self::A => 'x'], int $n = -1) { static $times = 0, $all = [Model::A]; }
    public function up() { return get_parent_class(static::class)::zz(); }
    public function made(string $class) { return (new $class())->go(); }
}
"#;
    let mut e = Engine::new("old", &[("composer.json", composer), ("src/a.php", code)]);
    e.open("src/a.php");
    let found = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": e.uri("src/a.php")}}));
    let told: Vec<&str> = found["items"].as_array().unwrap().iter().filter(|d| d["severity"].as_u64() < Some(3)).filter_map(|d| d["message"].as_str()).collect();
    assert!(told.is_empty(), "{told:#?}");
}

#[test]
fn more_unusual_but_right_code_is_not_told() {
    let text = r##"<?php
namespace App;

trait Makes {
    protected function make(array $values, bool $sure = false): int { return count($values) + (int) $sure; }
}
class Base {
    use Makes { make as traitMake; }
    protected function make(string $id, string $label): int { return $this->traitMake([$id, $label]); }
}
class Child extends Base {
    public function run(\Traversable $names, \ArrayObject|\SplObjectStorage $either): int {
        assert($names instanceof \ArrayAccess, 'like an array');
        $names['a'] = 'b';
        $either['a'] = 1;
        return $this->make('basic', 'Basic block') + $this->walk($names) + $either->count() + strlen(helper()) + HELPS;
    }
    private function walk(\Traversable $t): int { return iterator_count($t); }
}
class Closed { protected function hidden(): int { return 1; } }
class Open extends Closed { public function hidden(): int { return 2; } }
final class Shut { private function hidden(): int { return 1; } }
class Uses {
    public function __construct(private Closed $c, private Shut $s) {}
    public function run(): int {
        return $this->c->hidden()
            + $this->s->hidden(); // told
    }
}

trait Inner { public function add(int $a): int { return $a; } }
trait Outer { use Inner; }
class Renames {
    use Outer { add as addInner; }
    public function add(int $a): int { return $this->addInner($a) + 1; }
}
class First extends \Exception { public function one(): int { return 1; } }
class Second extends \Exception { public function two(): int { return 2; } }
class Catches {
    public function run(): int {
        try {
            try { return $this->go(); }
            catch (First $e) { return $e->one(); }
            catch (Second $e) { return $e->two(); }
        } catch (\Exception $e) { return $e->getCode(); }
    }
    /** @throws First */
    private function go(): int { throw rand() ? new First() : new Second(); }
}
abstract class Stub {
    public function __construct(int $a) {}
    public static function make(): static { return new static(); }
}
interface Node {}
class Call implements Node { public function __construct(private string $name) {} public function name(): string { return $this->name; } }
class Leaf implements Node { public function __construct(public readonly string $name) {} }
abstract class Printed { public function __toString(): string { return 'a'; } }
class Again extends Printed { public function __toString() { return 'b'; } }
class Several {
    public function names(Node $n): string {
        return match (true) { $n instanceof Call => $n->name(), $n instanceof Leaf => $n->name, default => '' };
    }
    public function isNew(object $o): bool {
        if ($o instanceof \Countable && !$o->count()) { return true; }
        return $o instanceof \Elsewhere\Lazy && !$o->isStarted();
    }
    public function bytes(string $hex): string {
        $bytes = hex2bin($hex);
        $bytes[0] = $bytes[0] ^ 'a';
        return bin2hex($bytes);
    }
    public function parse(\Elsewhere\Xml $x): string { $x->parse('a', $type); return $type; }
    public function caught(): void { try { $this->parse(new \Elsewhere\Xml()); } catch (Node $e) { echo 1; } }
    public function known(int $a): int { switch ($a) { case 1: return 1; case 2: return 2; } }
    public function size(): int { return \FFI::cdef('int getpagesize(void);')->getpagesize(); }
}
interface Takes { public function put(\old_name $u): \old_name; }
class Puts implements Takes { public function put(Again $u): Again { return $u; } }
class Guesses {
    protected $class;
    /** @var array $frame */
    protected $frame = array();
    /** @var Guesses */
    public static $mock = null;
    public function __construct(\Elsewhere\Names $n) { $this->class = $n->of('a'); }
    public function made(): bool { $a = new $this->class(1); return $a->has(2); }
    public function copy(): void { $r = clone $this->frame; $r->id = 1; $this->takes($r); static::$mock->other(); }
    private function takes(\stdClass $r): void { echo $r->id; }
    public function sum(\Elsewhere\Names $n): void { list(, $a) = $n->a(); list(, $b) = $n->b(); list(, $c) = $n->c(); $this->all($a + $b + $c); }
    private function all(?array $all): void { echo count($all ?? []); }
}
class_alias(Again::class, \old_name::class);
trait Fails {
    public static function limit(): int { $c = static::class; return $c::LIMIT; }
    public function mail(): int { if (rand()) { return 1; } static::fail('no'); }
}
trait Asks { public function __get(string $name): ?object { return null; } }
class Router extends \Elsewhere\Matcher {
    use Asks;
    public function all(array $more): array { return array_merge($this->allow, $more); }
}
"##;
    let helpers = "<?php\nfunction helper(): string { return 'a'; }\ndefine('HELPS', 1);\n";
    let mut e = Engine::new("more-unusual", &[COMPOSER, ("includes/helpers.inc", helpers), ("src/a.php", text)]);
    let expected = text.lines().position(|l| l.contains("// told")).unwrap();
    let errors = e.errors("src/a.php");
    assert_eq!(errors.len(), 1, "{errors:?}");
    let uri = e.uri("src/a.php");
    let all = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}))["items"].clone();
    assert_eq!(all.as_array().unwrap().iter().find(|d| d["severity"] == 1).unwrap()["range"]["start"]["line"], json!(expected), "{all:#}");
}

/// Without anything asked before.
#[test]
fn the_first_search_finds_members() {
    let unnamed = "<?php\nnamespace App;\nfunction make(): object { return new class { public function connectAgain(): void {} }; }\n";
    let mut e = Engine::new("first-search", &[COMPOSER, ("src/Wire.php", "<?php\nnamespace App;\nclass Wire { public function connectNow(): void {} }\n"), ("src/make.php", unnamed)]);
    let found = e.ask("workspace/symbol", json!({"query": "connect"}));
    let mut names: Vec<&str> = found.as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).filter(|n| n.contains("::connect")).collect();
    names.sort();
    names.retain(|n| n.starts_with('@') || n.starts_with("App"));
    assert_eq!(names, ["@anonymous::connectAgain", "App\\Wire::connectNow"]);
}

/// A forgotten `use` and words of the language with a mistake in them.
#[test]
fn what_is_not_imported_is_told() {
    let text = "<?php\nnamespace App;\n\nclass C {\n    public static function a(): int { return staitc::a(); }\n    public function b(): int { return isst($this->x) ? counted() : 1; }\n    public function c(Tool $t): never { throw new RuntimeException('a'); }\n}\n";
    let deep = "<?php\nnamespace App\\Deep;\n\nclass Tool {}\nfunction counted(): int { return 1; }\n";
    let mut e = Engine::new("not-imported", &[COMPOSER, ("src/C.php", text), ("src/Deep/Tool.php", deep)]);
    e.check_all();
    e.open("src/C.php");
    let uri = e.uri("src/C.php");
    let all = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}))["items"].clone();
    let mut fixes = |part: &str| {
        let found = all.as_array().unwrap().iter().find(|d| d["message"].as_str().unwrap().contains(part)).unwrap_or_else(|| panic!("{part}: {all:#}"));
        let fixes = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": found["range"], "context": {"diagnostics": [found]}}));
        let titles: Vec<String> = fixes.as_array().unwrap().iter().map(|f| f["title"].as_str().unwrap().to_owned()).collect();
        titles
    };
    assert_eq!(fixes("`\\RuntimeException` isn't imported")[0], "Import `RuntimeException`");
    assert_eq!(fixes("`\\App\\Deep\\Tool` isn't imported")[0], "Import `App\\Deep\\Tool`");
    assert_eq!(fixes("`\\App\\Deep\\counted` isn't imported")[0], "Change to '\\App\\Deep\\counted'");
    for (part, fix) in [("did you mean `static`?", "Change to 'static'"), ("did you mean `isset()`?", "Change to 'isset'")] {
        let all = fixes(part);
        assert_eq!(all[0], fix);
        assert!(!all.iter().any(|f| f.starts_with("Create ")), "{all:?}");
    }
}

/// A folder with a `composer.json` of its own was renamed, or another branch has another one.
#[test]
fn implementations_are_known_after_composer_json_changed() {
    let mut e = Engine::new(
        "composer-again",
        &[
            COMPOSER,
            ("src/Shape.php", "<?php\nnamespace App;\ninterface Shape { public function area(): int; }\n"),
            ("src/Square.php", "<?php\nnamespace App;\nclass Square implements Shape { public function area(): int { return 1; } }\n"),
            ("src/Sub/composer.json", "{}"),
        ],
    );
    e.check_all();
    let uri = e.uri("src/Shape.php");
    e.open("src/Shape.php");
    let found = |e: &mut Engine| match e.ask("textDocument/implementation", json!({"textDocument": {"uri": uri}, "position": {"line": 2, "character": 35}})) {
        Value::Array(all) => all.len(),
        one => usize::from(one.is_object()),
    };
    assert_eq!(found(&mut e), 1);
    std::fs::rename(e.root.join("src/Sub"), e.root.join("src/Sub2")).unwrap();
    let changes = [("src/Sub/composer.json", 3), ("src/Sub2/composer.json", 1)].map(|(path, kind)| json!({"uri": e.uri(path), "type": kind}));
    e.send(json!({"jsonrpc": "2.0", "method": "workspace/didChangeWatchedFiles", "params": {"changes": changes}}));
    assert_eq!(found(&mut e), 1);
}

#[test]
fn a_class_without_a_name_is_in_the_method_that_makes_it() {
    let text = "<?php\nnamespace App;\n\nclass Shop {\n    public function make(): object {\n        return new class { public function go(): int { return 1; } };\n    }\n}\n";
    let mut e = Engine::new("unnamed", &[COMPOSER, ("src/Shop.php", text)]);
    e.open("src/Shop.php");
    let uri = e.uri("src/Shop.php");
    let outline = e.ask("textDocument/documentSymbol", json!({"textDocument": {"uri": uri}}));
    assert_eq!(outline.as_array().unwrap().len(), 1, "{outline:#}");
    let made = &outline[0]["children"][0]["children"][0];
    assert_eq!((&made["name"], &made["range"]["start"]["line"]), (&json!("@anonymous"), &json!(5)), "{outline:#}");
    assert_eq!(made["children"][0]["name"], "go", "{outline:#}");
}

#[test]
fn what_only_docblocks_say_is_no_error() {
    let functions = "<?php\nnamespace App\\Fn;\nfunction defer(?callable $c = null): void {}\n";
    let global = "<?php\nif (! function_exists('defer')) {\n    function defer(?callable $c = null): void {}\n}\n";
    let composer = r#"{"name": "a/b", "require": {"php": "^8.3"}, "autoload": {"psr-4": {"App\\": "src/"}, "files": ["src/fn.php", "src/global.php"]}}"#;
    let mut e = Engine::new("doubtful", &[("composer.json", composer), ("src/fn.php", functions), ("src/global.php", global), ("src/Registry.php", DOUBTFUL)]);
    assert_eq!(e.errors("src/Registry.php"), [""; 0]);
}

/// Each marked line is wrong by the type a docblock gives, and right by the object that comes.
#[test]
fn an_object_only_docblocks_describe_is_no_error() {
    let text = r#"<?php
namespace App;
interface Routes { function get($uri, $action); }
class Router implements Routes { function get($uri, $action = null) {} }
class Store { function put(int $a, int $b) {} }
class Uses {
    private Routes $routes;
    /** @return Store */
    function store() { return make(); }
    function typed(): Store { return new Store; }
    /** @param Store[] $all */
    function run(array $all, Store $s) {
        $this->routes->get('/');
        $store = $this->store();
        $store->put(1);
        $store->forget();
        $this->store()->forget();
        foreach ($all as $one) { $one->forget(); }
        $s->forget();
        $t = $this->typed();
        $t->forget();
        $t->put(1);
    }
}
"#;
    let mut e = Engine::new("described", &[COMPOSER, ("src/Uses.php", text)]);
    let errors = e.errors("src/Uses.php");
    let lines: Vec<&str> = errors.iter().map(|l| l.split(':').next().unwrap()).filter(|l| *l != "9").collect();
    assert_eq!(lines, ["19", "21", "22"], "{errors:?}");
}

#[test]
fn syntax_of_a_newer_php_is_a_warning() {
    let text = "<?php\nnamespace App;\n#[\\Attribute]\nclass When { function __construct(public \\Closure $c) {} }\n#[When(static function (): bool { return true; })]\nclass Used {}\n";
    let mut e = Engine::new("newer", &[("composer.json", r#"{"name": "a/b", "require": {"php": "^8.3"}}"#), ("src/a.php", text)]);
    assert_eq!(e.errors("src/a.php"), [""; 0]);
}

#[test]
fn a_missing_package_is_a_warning() {
    let text = "<?php\nnamespace App;\nuse Gone\\Thing;\nuse function Gone\\Testing\\check;\nnew Thing();\ncheck(1);\nnew Typo();\n";
    let mut e = Engine::new("missing", &[COMPOSER, ("src/A.php", text)]);
    assert_eq!(e.errors("src/A.php"), ["7: Class App\\Typo not found"]);
    let uri = e.uri("src/A.php");
    let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    assert_eq!(lines(&r["items"], 2), ["5: Class Gone\\Thing not found", "6: Function check() not found"]);
}

#[test]
fn before_composer_install_a_file_tells_once() {
    let text = "<?php\nnamespace App;\nnew \\Zend_Db();\nnew \\Zend_Log();\n\\zend_go();\nnew Typo();\n";
    let asks = r#"{"require": {"php": ">=8.3", "zend/all": "1.*"}, "autoload": {"psr-4": {"App\\": "src/"}}}"#;
    let mut e = Engine::new("uninstalled", &[("composer.json", asks), ("src/A.php", text)]);
    assert_eq!(e.errors("src/A.php"), ["6: Class App\\Typo not found"]);
    let uri = e.uri("src/A.php");
    let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    assert_eq!(lines(&r["items"], 2), ["3: Class Zend_Db not found; the packages of composer.json aren't installed, so run `composer install`"]);
}

/// Each of these was an error once, and each is right, or right with the class that isn't there.
#[test]
fn what_a_missing_class_or_a_guess_explains_is_no_error() {
    let text = r#"<?php
namespace App;
abstract class Half extends \Gone\Base implements \Countable {}
class Whole extends Half {}
class Magic { function __call($n, $a) { return 1; } }
class Below extends Magic { function name() { return parent::name() . self::other(); } }
interface Told {}
class Tells extends Magic implements Told {}
class Uses {
    /** @var \stdClass[] */
    private $all;
    /** @return \stdClass[] */
    function listed() { return $this->all; }
    /** @param string[]|null $parts @param array $file @param \stdClass|null $one */
    function run(Whole $w, Told $t, \Throwable $e, $parts, $file, $one, \ArrayObject|\SplStack $either) {
        $w->anything();
        $t->anything();
        $e->getProcess();
        if (empty($parts)) { return; }
        explode(',', $parts);
        strlen(current($this->all));
        strlen(str_replace('a', 'b', $file));
        foreach ($this->listed() as $l) { strlen($l); }
        if ($one) { $one = $this->text(new \ArrayObject); } else { strlen($one); }
        $either->push(1);
        try { return 1; } catch (Whole $x) {}
    }
    private function text(\ArrayObject $o): \ArrayObject { return $o; }
    /** @covers ::nothing @covers \App\Uses::nothing */
    function ends(): int { return 1; }
}
class Failing extends \Gone\TestCase { function f(): int { $this->fail(); } }
"#;
    let mut e = Engine::new("explained", &[COMPOSER, ("src/Uses.php", text)]);
    let errors: Vec<_> = e.errors("src/Uses.php").into_iter().filter(|m| !m.contains("Gone")).collect();
    assert_eq!(errors, [""; 0]);
}

/// Compared with what `ReflectionFunction` says about everything built in.
#[test]
fn built_in_functions_take_what_php_says() {
    let text = r#"<?php
namespace App;
class Own { function f() {} }
class Mine extends \Exception {}
function calls($a, \IntlCalendar $i, \Generator $g, \ReflectionProperty $p, \Redis $r, \ArrayObject $o) {
    strlen($a, $a);
    new Mine($a, $a, $a, $a);
    $o->count($a);
    (new Own)->f($a);
    $i->isSet($a);
    $g->throw($a);
    \IntlCalendar::fromDateTime($a);
    $p->setValue($a);
    session_set_cookie_params($a, $a, $a);
    $r->lSize($a);
    $r->get();
}
"#;
    let mut e = Engine::new("builtin", &[COMPOSER, ("src/a.php", text)]);
    let told = ["6: Expected 1 argument, got 2", "7: Expected at most 3 arguments, got 4", "8: Expected 0 arguments, got 1"];
    assert_eq!(e.errors("src/a.php"), told);
}

#[test]
fn constants_that_nothing_defines_are_told() {
    let text = r#"<?php
namespace App;
use const App\Other\DEEP;
const HERE = 1;
define('App\LATER', 2);
echo HERE, LATER, DEEP, ELSEWHERE, \PHP_EOL, E_ALL, namespace\HERE;
echo HER, \App\NOPE;
if (defined('MAYBE')) { echo MAYBE; }
"#;
    let other = "<?php\nnamespace App\\Other;\nconst DEEP = 1;\ndefine('ELSEWHERE', 1);\n";
    let dynamic = "<?php\nforeach (['A_B'] as $n) { define($n, 1); }\necho A_B;\n";
    let mut e = Engine::new("constants", &[COMPOSER, ("src/a.php", text), ("src/b.php", other), ("src/c.php", dynamic)]);
    for (file, told) in [("src/a.php", &["7: Constant HER not found, did you mean `HERE`?", "7: Constant App\\NOPE not found"][..]), ("src/c.php", &[])] {
        e.open(file);
        let uri = e.uri(file);
        let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
        assert_eq!(lines(&r["items"], 2), told);
    }
}

/// Marked lines are told; the others look alike and are right, or not certain.
#[test]
fn comparisons_that_types_settle_are_told() {
    let text = r#"<?php
namespace App;
class Box { public ?Box $in = null; public Box $set; function self(): self { return $this; } function maybe(): ?Box { return null; }
    /** @return Box */ function told() {} function fill(array &$a, $b) {} }
trait Has { function has(): bool { return $this->own() === null; } function own(): int { return 1; } }
function f(string $s, Box $b, ?Box $n, $any, int $i = null, array ...$rest) {
    if (preg_match('/a/', $s) === true) {} // told
    if (strpos($s, 'a') === null) {} // told
    if (strpos($s, 'a') === false) {}
    $b?->self(); // told
    $b->self()?->self(); // told
    $b->maybe()?->self();
    $b->told()?->self();
    $b->in?->self();
    $b->set?->self(); // told
    $n?->self();
    $x = $b->self() ?? 1; // told
    $x = $b->set ?? 1;
    $i === null;
    is_null($s); // told
    is_null($any);
    $s === 1; // told
    $s == 1;
    $rest === null; // told
    (string) $any === 5; // told
    $any . 'a' === null; // told
}
function g(array $list, Box $b, bool $c) {
    if ($c) { $late = 1; }
    $late === null;
    $r = count($list);
    $r === '1'; // told
    foreach ($list as $r2) { $r2 = 1; $r2 === null; }
    $m = 1;
    preg_match('/a/', 'a', $m);
    $m === null;
    $k = 1;
    $b->fill($k, $r);
    $k === null;
    $q = 1;
    $use = function () use (&$q) { $q = null; };
    $q === null;
    $w = null;
    while ($c) { if ($w === null) { $w = 1; } }
    $v = 1; $v2 = &$v;
    $v === null;
    $u = 1; unset($u);
    is_null($u);
    ($y = count($list)) === null; // told
    if ($c && ($z = count($list))) {}
    $z === null;
    $t = $c ? 1 : 2.5;
    $t === 'a'; // told
    $t === 1;
}
"#;
    let mut e = Engine::new("settled", &[COMPOSER, ("src/a.php", text)]);
    e.open("src/a.php");
    let uri = e.uri("src/a.php");
    let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    let items = r["items"].as_array().unwrap();
    let told: std::collections::BTreeSet<u64> = items.iter().filter(|d| ["never_identical", "needless_null_check"].contains(&d["code"].as_str().unwrap_or(""))).map(|d| d["range"]["start"]["line"].as_u64().unwrap() + 1).collect();
    let wanted: std::collections::BTreeSet<u64> = text.lines().zip(1..).filter(|(l, _)| l.ends_with("// told")).map(|(_, i)| i).collect();
    assert_eq!(told, wanted, "{items:#?}");
}

#[test]
fn phpstorm_metadata_says_what_a_container_gives() {
    let text = r#"<?php
namespace App;
interface Container { function get(string $id); }
class Box implements Container, \ArrayAccess {
    const ONE = 1;
    const TWO = 2;
    function state(): int { return 1; }
    function get(string $id) {}
    static function same($x) {}
    function first(array $list) {}
    static function stop() { exit; }
    function mode(int $mode) {}
    function offsetExists(mixed $o): bool { return true; }
    function offsetGet(mixed $o): mixed { return null; }
    function offsetSet(mixed $o, mixed $v): void {}
    function offsetUnset(mixed $o): void {}
}
class Mailer {}
class Logger {}
function run(Box $b, Container $c, string $any) {
    $b->get('mail')->a();
    $c->get('mail')->b();
    $c->get(Logger::class)->c();
    $c->get($any)->fine();
    $c->get('other')->fine();
    $b['mail']->d();
    $b[Logger::class]->e();
    $b['other']->fine();
    Box::same(new Mailer)->f();
    $b->first([new Logger])->g();
    service('mail')->h();
}
/** @return mixed */
function service(string $id) {}
function ends(): int { Box::stop(); }
function states(Box $b) {
    if ($b->state() === /*here*/ 5) {}
    $x = match ($b->state()) { Box::ONE => 1, /*here*/ default => 3 };
    switch ($b->state()) { case Box::ONE: break; case /*here*/ 7: break; }
}
"#;
    let meta = r#"<?php
namespace PHPSTORM_META {
    override(\App\Container::get(0), map(['' => '@', 'mail' => \App\Mailer::class]));
    override(new \App\Box, map(['' => '@', 'mail' => \App\Mailer::class]));
    override(\App\Box::same(0), type(0));
    override(\App\Box::first(0), elementType(0));
    override(\App\service(0), map(['mail' => \App\Mailer::class]));
    exitPoint(\App\Box::stop());
    expectedArguments(\App\Box::mode(), 0, \App\Box::ONE);
    expectedReturnValues(\App\Box::state(), \App\Box::ONE, \App\Box::TWO);
}
"#;
    let mut e = Engine::new("meta", &[COMPOSER, ("src/a.php", text), (".phpstorm.meta.php", meta)]);
    e.open("src/a.php");
    let uri = e.uri("src/a.php");
    let report = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    let found: Vec<_> = report["items"].as_array().unwrap().iter()
        .filter(|d| ["unknown_member", "missing_return"].contains(&d["code"].as_str().unwrap_or("")))
        .map(|d| d["message"].as_str().unwrap().split_whitespace().nth(1).unwrap().to_owned())
        .collect();
    assert_eq!(found, [
        "App\\Mailer::a()", "App\\Mailer::b()", "App\\Logger::c()", "App\\Mailer::d()", "App\\Logger::e()",
        "App\\Mailer::f()", "App\\Logger::g()", "App\\Mailer::h()",
    ]);

    let places: Vec<u32> = (0..).zip(text.lines()).filter(|(_, l)| l.contains("/*here*/")).map(|(i, _)| i).collect();
    let hover = e.ask("textDocument/hover", json!({"textDocument": {"uri": uri}, "position": {"line": places[0], "character": 13}}));
    assert!(hover.to_string().contains("one of `\\\\App\\\\Box::ONE`, `\\\\App\\\\Box::TWO`"), "{hover}");
    let expected: [&[&str]; 3] = [&["Box::ONE", "Box::TWO"], &["Box::TWO"], &["Box::TWO"]];
    for (line, expected) in places.into_iter().zip(expected) {
        let column = text.lines().nth(line as usize).unwrap().find("/*here*/").unwrap();
        let items = e.ask("textDocument/completion", json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": column}}));
        let items = items.as_array().or(items["items"].as_array()).unwrap().clone();
        let labels: Vec<_> = items.iter().filter(|i| i["detail"] == "Expected result").map(|i| i["label"].as_str().unwrap()).collect();
        assert_eq!(labels, expected);
    }
}

#[test]
fn a_member_leads_to_its_type() {
    let text = "<?php\nnamespace App;\nclass Place {}\nclass Own {\n    /** @var Place|null */\n    private $loose;\n    private ?Place $typed;\n    /** @return Place */\n    function told() {}\n    function got(): Place {}\n    private int $number;\n}\n";
    let mut e = Engine::new("typedef", &[COMPOSER, ("src/a.php", text)]);
    e.open("src/a.php");
    let uri = e.uri("src/a.php");
    for (name, leads) in [("$loose", true), ("$typed", true), ("told", true), ("got", true), ("$number", false)] {
        let (line, at) = text.lines().enumerate().find_map(|(i, l)| Some((i, l.find(name)?))).unwrap();
        let r = e.ask("textDocument/typeDefinition", json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": at + 1}}));
        let first = if r.is_array() { &r[0] } else { &r };
        assert_eq!(first["range"]["start"]["line"] == 2, leads, "{name}: {r}");
    }
}

#[test]
fn hover_works_on_declarations_too() {
    let mut e = Engine::new("hover", &[COMPOSER, ("src/Fine.php", FINE)]);
    e.open("src/Fine.php");
    let line = FINE.lines().position(|l| l.contains("function maybe")).unwrap();
    let uri = e.uri("src/Fine.php");
    let r = e.ask("textDocument/hover", json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": 22}}));
    assert_eq!(r["contents"]["value"], "```php\npublic function maybe(int|string $v): string\n```");
}

/// The edits of a refactoring, as `line: new text`, or why it is refused.
fn refactor(e: &mut Engine, path: &str, at: (u32, u32), title: &str, name: Option<&str>) -> Result<Vec<String>, String> {
    refactor_range(e, path, at, at, title, name)
}

fn refactor_range(e: &mut Engine, path: &str, start: (u32, u32), end: (u32, u32), title: &str, name: Option<&str>) -> Result<Vec<String>, String> {
    let uri = e.uri(path);
    let position = |at: (u32, u32)| json!({"line": at.0, "character": at.1});
    let range = json!({"start": position(start), "end": position(end)});
    let offered = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": range, "context": {"diagnostics": []}}));
    let mut action = offered.as_array().unwrap().iter().find(|a| a["title"].as_str().unwrap().starts_with(title)).unwrap_or_else(|| panic!("{offered:#}")).clone();
    if let Some(name) = name {
        action["data"]["newName"] = json!(name);
    }
    if action.get("edit").is_none() {
        action = e.try_ask("codeAction/resolve", action)?;
    }
    let mut out = Vec::new();
    for (file, edits) in action["edit"]["changes"].as_object().into_iter().flatten() {
        for t in edits.as_array().unwrap() {
            out.push(format!("{}:{}: {}", file.rsplit('/').next().unwrap(), t["range"]["start"]["line"].as_u64().unwrap() + 1, t["newText"].as_str().unwrap().trim()));
        }
    }
    for change in action["edit"]["documentChanges"].as_array().into_iter().flatten() {
        let file = change["textDocument"]["uri"].as_str().unwrap_or("").rsplit('/').next().unwrap();
        for t in change["edits"].as_array().into_iter().flatten() {
            out.push(format!("{file}:{}: {}", t["range"]["start"]["line"].as_u64().unwrap() + 1, t["newText"].as_str().unwrap().trim()));
        }
    }
    out.sort();
    Ok(out)
}

const SHAPES: &str = "<?php
namespace App;
class Shape {
    public function area(int $w, int $h = 1): int { return $w * $h; }
    public function spare(): void {}
    public function named(): void {}
    public function loose(int $a): int { return $a; }
}
class Square extends Shape {
    public function area(int $w, int $h = 1): int { return $w; }
}
";
const USES: &str = "<?php
namespace App;
function use_shapes(Square $s, $any): void {
    $s->area(2, 3);
    $s->AREA(4);
    $s->loose(1);
    $any->loose(1);
    call_user_func([$s, 'named']);
    new class extends Shape {
        public function area(int $w, int $h = 1): int { return 0; }
    };
}
";

#[test]
fn a_closure_has_its_own_variables_wherever_it_stands() {
    let places = [
        "return new static(@);",
        "$x = new self(@);",
        "throw new \\Exception(@);",
        "yield @;",
        "yield 1 => @;",
        "print f(@);",
        "return clone f(@);",
        "return !f(@);",
        "return \"a {$this->f(@)}\";",
        "return isset(f(@)->a);",
        "return new class(@) {};",
        "return [f(@)];",
    ];
    let methods: String = places.iter().enumerate().map(|(i, p)| format!("    function m{i}(?string $key) {{ {} }}\n", p.replace('@', "function () { $key = 1; echo $key; }"))).collect();
    let code = format!("<?php\nnamespace App;\nclass Places {{\n{methods}    function last(?string $one) {{ for ($i = 0; $i < 3; $two = $this->next()) {{ echo $two; }} }}\n    function next(): ?Places {{ return null; }}\n}}\n");
    let mut e = Engine::new("closures", &[COMPOSER, ("src/Places.php", &code)]);
    e.open("src/Places.php");
    let uri = e.uri("src/Places.php");
    let mut hover = |line: usize, column: usize| e.ask("textDocument/hover", json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": column}})).to_string();
    for (i, line) in code.lines().enumerate().filter(|(_, l)| l.contains("echo $key")) {
        let said = hover(i, line.find("echo $key").unwrap() + 6);
        assert!(said.contains("$key = 1"), "{line}\n{said}");
    }
    let (i, line) = code.lines().enumerate().find(|(_, l)| l.contains("$two = ")).unwrap();
    let said = hover(i, line.find("$two = ").unwrap() + 1);
    assert!(said.contains("$two = ?Places"), "{said}");
}

#[test]
fn a_class_is_called_where_it_is_made() {
    let code = "<?php\nnamespace App;\nclass C { public function __construct(int $n) {} }\nclass D extends C { public function __construct() { parent::__construct(1); } }\nclass E {}\nfunction make() { return [new C(2), new E()]; }\n";
    let mut e = Engine::new("made", &[COMPOSER, ("src/a.php", code)]);
    e.open("src/a.php");
    e.check_all();
    for (at, callers) in [((2, 6), vec!["__construct", "make"]), ((4, 6), vec!["make"])] {
        let uri = e.uri("src/a.php");
        let items = e.ask("textDocument/prepareCallHierarchy", json!({"textDocument": {"uri": uri}, "position": {"line": at.0, "character": at.1}}));
        let calls = e.ask("callHierarchy/incomingCalls", json!({"item": items[0]}));
        let mut names: Vec<_> = calls.as_array().unwrap().iter().map(|c| c["from"]["name"].as_str().unwrap()).collect();
        names.sort_unstable();
        assert_eq!(names, callers, "{items:#}");
    }
}

#[test]
fn a_string_that_looks_like_a_comment_is_none() {
    let code = "<?php\nclass A {\n    public int $size = 1;\n    function t() {\n        $a = 'src/**';\n        $this->\n    }\n}\n";
    let mut e = Engine::new("nocomment", &[COMPOSER, ("src/a.php", code)]);
    e.open("src/a.php");
    let uri = e.uri("src/a.php");
    let found = e.ask("textDocument/completion", json!({"textDocument": {"uri": uri}, "position": {"line": 5, "character": 15}}));
    assert!(found.to_string().contains("size"), "{found}");
}

#[test]
fn a_method_of_a_trait_is_used_by_its_other_name() {
    let code = "<?php\ntrait Tr { public function inc(int $by = 1): static { return $this; } }\nclass Pt { use Tr { inc as protected incr; }\n    function ab() { return $this->incr(by: 2)->inc(by: 3); } }\n";
    let mut e = Engine::new("alias", &[COMPOSER, ("src/a.php", code)]);
    e.open("src/a.php");
    e.check_all();
    let uri = e.uri("src/a.php");
    let at = |c: usize| json!({"line": 1, "character": c});
    let line = code.lines().nth(1).unwrap();
    let found = e.ask("textDocument/references", json!({"textDocument": {"uri": uri}, "position": at(line.find("inc").unwrap()), "context": {"includeDeclaration": false}}));
    assert_eq!(found.as_array().unwrap().iter().filter(|r| r["range"]["start"]["line"] == 3).count(), 2, "{found:#}");
    let edits = e.ask("textDocument/rename", json!({"textDocument": {"uri": uri}, "position": at(line.find("$by").unwrap() + 1), "newName": "$amount"}));
    assert_eq!(edits.to_string().matches("amount").count(), 3, "{edits:#}");
}

#[test]
fn what_overrides_a_method_is_found_below_every_class() {
    let code = r#"<?php
interface I { public function m(): int; }
class A implements I { public function m(): int { return 1; } }
class B extends A { public function m(): int { return 2; } }
class C extends B { public function m(): int { return 3; } }
abstract class S { protected static function t(): int { return 1; } }
class T extends S { protected static function t(): int { return 1; } }
class U extends T { protected static function t(): int { return 2; } }
class V { private function p(): int { return 1; } }
class W extends V { private function p(): int { return 2; } }
class X { public function a(B $b): int { return $b->m(); } }
"#;
    let mut e = Engine::new("below", &[COMPOSER, ("src/a.php", code)]);
    e.open("src/a.php");
    e.check_all();
    let uri = e.uri("src/a.php");
    for (line, name, below) in [(1, "m()", vec![2, 3, 4]), (2, "m()", vec![3, 4]), (3, "m()", vec![4]), (4, "m()", vec![]), (5, "t()", vec![6, 7]), (6, "t()", vec![7]), (8, "p()", vec![]), (10, "m()", vec![4])] {
        let at = json!({"line": line, "character": code.lines().nth(line).unwrap().find(name).unwrap()});
        let found = e.ask("textDocument/implementation", json!({"textDocument": {"uri": uri}, "position": at}));
        let list = match found {
            Value::Array(all) => all,
            Value::Null => Vec::new(),
            one => vec![one],
        };
        let mut lines: Vec<u64> = list.iter().map(|r| r["range"]["start"]["line"].as_u64().unwrap()).collect();
        lines.sort_unstable();
        assert_eq!(lines, below, "{name} in line {line}");
    }
}

#[test]
fn a_check_before_a_call_decides_whose_method_it_is() {
    let code = r#"<?php
interface Store { public function put(): void; }
interface Linked { public function url(string $p): string; }
class Front {
    private static ?object $last = null;
    private static $any;
    public function __construct(private Store $store) {}
    public function a(): string { if (! $this->store instanceof Linked) { throw new \LogicException('no'); } return $this->store->url('a'); }
    public function b(): string { assert($this->store instanceof Linked); return $this->store->url('b'); }
    public function c(): string { return self::$last instanceof Linked ? self::$last->url('c') : ''; }
    public function d(): string { if (static::$any instanceof Linked) { return static::$any->url('d'); } return ''; }
    public function e(): string { if (Front::$any instanceof Linked) { return Front::$any->url('e'); } return ''; }
}
"#;
    let mut e = Engine::new("checked", &[COMPOSER, ("src/a.php", code)]);
    e.open("src/a.php");
    e.check_all();
    let uri = e.uri("src/a.php");
    let at = json!({"line": 2, "character": code.lines().nth(2).unwrap().find("url").unwrap()});
    let found = e.ask("textDocument/references", json!({"textDocument": {"uri": uri}, "position": at, "context": {"includeDeclaration": false}}));
    let mut lines: Vec<u64> = found.as_array().unwrap().iter().map(|r| r["range"]["start"]["line"].as_u64().unwrap()).collect();
    lines.sort_unstable();
    assert_eq!(lines, [7, 8, 9, 10, 11], "{found:#}");
}

#[test]
fn a_call_on_one_of_several_values_is_a_usage_of_each() {
    let code = r#"<?php
class Aa { public ?Aa $next = null; public ?Bb $bb = null; public function m(): int { return 1; } }
class Bb { public function m(): int { return 2; } }
function g(?Aa $a, Bb $b, int $k, bool $is): void {
    ($a ?? $b)->m();
    ($k ? $a : $b)->m();
    ($a ?: $b)->m();
    match ($k) { 1 => $a, 2 => $b, default => throw new Exception }->m();
    ($a?->next ?? $a?->bb ?? new Bb)->m();
    ($is ? $is : $b)->m();
}
/** @return list<object> */
function h(string $name): array { $e = strstr($name, '::', true); return $e::cases(); }
"#;
    let mut e = Engine::new("either", &[COMPOSER, ("src/a.php", code)]);
    e.open("src/a.php");
    let found = e.check_all();
    assert!(found.iter().all(|(_, codes)| codes.is_empty()), "{found:?}");
    let uri = e.uri("src/a.php");
    for (line, used) in [(1, vec![4, 5, 6, 7, 8]), (2, vec![4, 5, 6, 7, 8, 9])] {
        let at = json!({"line": line, "character": code.lines().nth(line).unwrap().find("m()").unwrap()});
        let found = e.ask("textDocument/references", json!({"textDocument": {"uri": uri}, "position": at, "context": {"includeDeclaration": false}}));
        let mut lines: Vec<u64> = found.as_array().unwrap().iter().map(|r| r["range"]["start"]["line"].as_u64().unwrap()).collect();
        lines.sort_unstable();
        assert_eq!(lines, used, "{found:#}");
    }
}

/// The types come from comments, from what is in an array and from names of classes in variables.
#[test]
fn a_call_on_what_is_no_object_by_a_comment_is_a_warning() {
    let code = r#"<?php
class Doubted {
    /** @var string[] */
    private $nodes = [];
    private string $class = 'Doubted';
    /** @var array<string, array{title: string}> */
    private array $named = [];
    /** @var int */
    protected static $counted = [];
    function a(): mixed { return $this->nodes[1]->label(); }
    function b(array $d): mixed { return (new $this->class($d))->get(); }
    function c(): mixed { $p = $this->named; return $p['the first one'][ 'title']->render(); }
    function d(string $f): mixed { return isset($this->nodes[$f]) ? $this->nodes[$f]->getPublic() : $f; }
    function e(?callable $c = null): mixed { return isset($c) ? $c->bindTo($this) : null; }
    function f(string $n): void { static::$counted[$n] = 0; }
}
"#;
    let mut e = Engine::new("doubted", &[COMPOSER, ("src/a.php", code)]);
    for (_, found) in e.check_all() {
        assert!(found.is_empty(), "{found:?}");
    }
}

/// What throws an `Error` whatever the values are, each tried with PHP.
#[test]
fn a_comment_about_what_is_cloned_or_added_is_no_proof() {
    let code = r#"<?php
class T { /** @var string */ protected $base; private $got;
    function a() { $s = clone($this->base); $s->param(1); }
    /** @return bool */ function &info() { return $this->got; }
    function b() { $t =& $this->info(); $t->up(); }
    /** @param string $data */ function c($data) { if ($data) { $data += ['a' => 1]; } return $data; }
    function d(string $data) { return [1] + $data; }
}
"#;
    let mut e = Engine::new("cloned", &[COMPOSER, ("src/a.php", code)]);
    assert_eq!(e.errors("src/a.php"), ["7: An array cannot be used with `+`"]);
}

#[test]
fn a_template_knows_what_its_comments_only_say() {
    let block = "<?php\nclass Block { private $item;\n    /** @return array|null */\n    public function getItem() { return $this->item; } }\n";
    let page = "<?php /** @var $block \\Block */ ?>\n<?php $item = $block->getItem() ?>\n<p><?= $item->getName() ?></p>\n";
    let mut e = Engine::new("template", &[COMPOSER, ("src/Block.php", block), ("page.phtml", page)]);
    e.check_all();
    assert_eq!(e.errors("page.phtml"), Vec::<String>::new());
}

#[test]
fn what_always_fails_when_it_runs_is_told() {
    let classes = "final class O { public ?O $next = null; function m(): int { return 1; } }\nclass P {}\ninterface I { function m(): int; }\nfinal class F implements ArrayAccess { function offsetExists(mixed $o): bool { return true; } function offsetGet(mixed $o): mixed { return 1; } function offsetSet(mixed $o, mixed $v): void {} function offsetUnset(mixed $o): void {} function __invoke(): int { return 1; } }\nfunction int(int $a): void {}\n";
    let errors = [
        "function d(O $o): mixed { return $o[0]; }",
        "function d(O $o): bool { return isset($o[0]); }",
        "function d(O $o): void { [$a] = $o; }",
        "function d(O $o): mixed { return $o(); }",
        "function d(int $o): mixed { return $o(); }",
        "function d(): mixed { return clone 5; }",
        "function d(): void { throw 5; }",
        "function d(P $o): void { throw $o; }",
        "function d(P $o): int { return $o + 1; }",
        "function d(P $o): void { $o++; }",
        "function d(array $o): int { return $o * 2; }",
        "function d(array $o, int $n): int { return $n + $o; }",
        "function d(): int { return 'abc' * 2; }",
        "function d(int $n): int { return $n % 0; }",
        "function d(string $s): void { $s[] = 'x'; }",
        "function d(string $s): string { return $s['x']; }",
        "function d(string $s): void { unset($s[0]); }",
        "function d(int $n): void { $n['a'] = 1; }",
        "function d(P $o): array { return [$o => 1]; }",
        "function d(array $a, O $o): mixed { return $a[$o]; }",
        "function d(int $n): array { return [...$n]; }",
        "function d(int $n): object { return new $n; }",
        "function d(): Generator { yield from 5; }",
        "function d(int $n): void { $n->x(); }",
        "function d(): void { int('a'); }",
        "function d(): void { int(null); }",
        "function d(): int { return null; }",
    ];
    let warnings = [
        "function d(P $o): mixed { return $o[0]; }",
        "function d(P $o): mixed { return $o(); }",
        "function d(?O $o): mixed { return $o[0]; }",
        "/** @param O $o */ function d($o) { return $o[0]; }",
        "function d(?O $o): int { return $o->m(); }",
        "function d(O $o): int { return $o->next->m(); }",
        "function d(int $n): void { foreach ($n as $x) { echo $x; } }",
        "function d(array $a): string { return \"$a\"; }",
        "function d(int $n): mixed { return $n[0]; }",
    ];
    let right = [
        "function d(F $o): mixed { unset($o[1]); $o[] = 1; $o['a'] = 2; return $o[0] ?? $o(); }",
        "function d(I $o): mixed { return $o[0]; }",
        "function d(?O $o): ?int { return $o?->m(); }",
        "function d(?O $o): int { if (!$o) { return 0; } return $o->m(); }",
        "function d(?O $o): int { return $o === null ? 0 : $o->m(); }",
        "function d(?O $o): int { assert($o !== null); return $o->m(); }",
        "function d(array $a, array $b): array { return $a + $b; }",
        "function d(array $a, mixed $b): mixed { return $a + $b; }",
        "function d(string $a, string $b): string { return $a ^ $b; }",
        "function d(string $s): mixed { return $s[0] . $s['1'] . ($s['x'] ?? ''); }",
        "function d(string $s): mixed { return $s(); }",
        "function d(array $c): mixed { return $c(); }",
        "function d(mixed $o): mixed { return clone $o; }",
        "function d(SimpleXMLElement $x): mixed { return $x['a'] + $x->b[0] + 1; }",
        "function d(GMP $x): mixed { return $x + 1; }",
        "function d(SplObjectStorage $s, O $o): mixed { return $s[$o]; }",
        "function d(?array $a): mixed { $a[] = 1; return $a[0]; }",
        "function d(iterable $i): Generator { yield from $i; foreach ($i as $x) { echo $x; } }",
        "function d(object $o): void { foreach ($o as $x) { echo $x; } }",
        "function d(Exception $e): void { throw $e; }",
        "function d(string $n): int { return $n * 2 + '3' + '1e3'; }",
        "function d(): void { int('12'); }",
    ];
    let all: Vec<(&str, Option<u64>)> = errors.iter().map(|c| (*c, Some(1))).chain(warnings.iter().map(|c| (*c, Some(2)))).chain(right.iter().map(|c| (*c, None))).collect();
    let uses = "use ArrayAccess, Exception, Generator, GMP, SimpleXMLElement, SplObjectStorage;";
    let files: Vec<(String, String)> = all.iter().enumerate().map(|(i, (code, _))| (format!("src/c{i:03}.php"), format!("<?php\nnamespace N{i};\n{uses}\n{classes}{code}\n"))).collect();
    let mut given: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    given.push(COMPOSER);
    let mut e = Engine::new("fails", &given);
    let report = e.ask("workspace/diagnostic", json!({"previousResultIds": []}));
    let mut wrong = Vec::new();
    for file in report["items"].as_array().unwrap() {
        let uri = file["uri"].as_str().unwrap();
        let (code, severity) = all[uri[uri.len() - 7..uri.len() - 4].parse::<usize>().unwrap()];
        let found: Vec<_> = file["items"].as_array().unwrap().iter().filter(|d| d["severity"].as_u64() < Some(3)).collect();
        let worst = found.iter().filter_map(|d| d["severity"].as_u64()).min();
        if worst != severity {
            wrong.push(format!("{code}: {worst:?} {:?}", found.iter().map(|d| &d["message"]).collect::<Vec<_>>()));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn what_overrides_is_used_where_the_overridden_is_called() {
    let code = "<?php
namespace App;
interface Named { public function name(): string; }
trait Naming { public function name(): string { return ''; } }
abstract class Base {
    protected int $size = 1;
    abstract protected function build(): int;
    protected static function make(): int { return 1; }
    public function run(): int { return $this->build() + static::make() + self::make() + $this->size; }
}
class One extends Base {
    protected int $size = 2;
    protected function build(): int { return 1; }
    protected static function make(): int { return parent::make(); }
}
class Two extends Base { protected function build(): int { return $this->build(); } }
class Both implements Named { use Naming; }
function show(Named $n): string { return $n->name(); }
class Rule { public function add(int $n): void {} public function lastOne(): int { return 1; } }
class Rules {
    /** @var callable(int): bool */
    private $rule;
    public function more(): void { if ($this->rule instanceof Rule) { $this->rule->add(1); } }
    public function last(Rule $r): int { return $r->lastone(); }
}
";
    let mut e = Engine::new("overrides", &[COMPOSER, ("src/a.php", code)]);
    e.open("src/a.php");
    e.check_all();
    let uri = e.uri("src/a.php");
    let lines: Vec<&str> = code.lines().collect();
    for (line, name, used) in [(3, "name", vec![17]), (11, "size", vec![8]), (12, "build", vec![8]), (13, "make", vec![8]), (18, "add", vec![22]), (18, "lastOne", vec![23])] {
        let at = json!({"line": line, "character": lines[line].find(name).unwrap()});
        let found = e.ask("textDocument/references", json!({"textDocument": {"uri": uri}, "position": at, "context": {"includeDeclaration": false}}));
        let found: Vec<_> = found.as_array().unwrap().iter().map(|r| r["range"]["start"]["line"].as_u64().unwrap()).collect();
        assert_eq!(found, used, "{}", lines[line]);
    }
}

#[test]
fn a_property_that_runs_code_is_read_as_often_as_before() {
    let code = "<?php
namespace App;
class Row {
    public int $plain = 1;
    public int $hooked { get => tick(); }
    public function __construct(public int $promoted) {}
    public function __get(string $n): int { return tick(); }
    public function plain(): int { $a = $this->plain; return $a + $a; }
    public function promoted(): int { $b = $this->promoted; return $b + $b; }
    public function hooked(): int { $c = $this->hooked; return $c + $c; }
    public function magic(): int { $d = $this->magic; return $d + $d; }
    public function once(): int { $e = $this->magic; return $e + 1; }
}
";
    let mut e = Engine::new("read-once", &[COMPOSER, ("src/Row.php", code)]);
    e.open("src/Row.php");
    e.check_all();
    for (variable, is_inlined) in [("$a", true), ("$b", true), ("$c", false), ("$d", false), ("$e", true)] {
        let (line, text) = code.lines().enumerate().find(|(_, l)| l.contains(&format!("{variable} ="))).unwrap();
        let at = json!({"line": line, "character": text.find(variable).unwrap()});
        let uri = e.uri("src/Row.php");
        let range = json!({"start": at, "end": at});
        let offered = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": range, "context": {"diagnostics": []}}));
        let is_offered = offered.as_array().unwrap().iter().any(|a| a["title"].as_str().unwrap().starts_with("Inline variable"));
        assert_eq!(is_offered, is_inlined, "{text}");
    }
}

#[test]
fn refactorings_change_every_usage_or_none() {
    let mut e = Engine::new("refactor", &[COMPOSER, ("src/Shape.php", SHAPES), ("src/uses.php", USES)]);
    e.open("src/Shape.php");
    // Waits until the project is read.
    e.check_all();
    let area = refactor(&mut e, "src/Shape.php", (3, 22), "Change signature", Some("bool $round = true, $w, $h"));
    let list = "bool $round, int $w, int $h = 1";
    let want = [
        format!("Shape.php:10: {list}"),
        format!("Shape.php:4: {list}"),
        format!("uses.php:10: {list}"),
        "uses.php:4: true, 2, 3".into(),
        "uses.php:5: true, 4".into(),
    ];
    assert_eq!(area.unwrap(), want);
    let loose = refactor(&mut e, "src/Shape.php", (6, 22), "Change signature", Some("int $a, int $b = 0")).unwrap_err();
    assert!(loose.contains("src/uses.php:7 may call it"), "{loose}");
    assert_eq!(refactor(&mut e, "src/Shape.php", (4, 22), "Safe delete", None).unwrap(), ["Shape.php:5: "]);
    let named = refactor(&mut e, "src/Shape.php", (5, 22), "Safe delete", None).unwrap_err();
    assert!(named.contains("src/uses.php:8"), "{named}");
    let over = refactor(&mut e, "src/Shape.php", (8, 8), "Override 'spare'", None).unwrap();
    assert!(over[0].contains("public function spare(): void") && over[0].contains("parent::spare();"), "{over:?}");
}

#[test]
fn change_signature_preserves_argument_order() {
    let code = r#"<?php
namespace App;
class Runner {
    public int $v = 1;
    public function f(int $a, int $b): int { return $a + $b; }
    public function g(int $a): int { return $a; }
    public function run(int $y): void {
        $this->f($this->x(), $this->y());
        $this->g($this->x());
        $this->g($this->v);
        $this->g($y);
    }
    private function x(): int { return 1; }
    private function y(): int { return 2; }
    private function make(): int { return 3; }
}
"#;
    let mut e = Engine::new("sig-order", &[COMPOSER, ("src/Runner.php", code)]);
    e.open("src/Runner.php");
    e.check_all();
    let swapped = refactor(&mut e, "src/Runner.php", (4, 20), "Change signature", Some("$b, $a")).unwrap();
    assert!(swapped.iter().any(|l| l.contains("a: $this->x(), b: $this->y()")), "{swapped:?}");
    let added = refactor(&mut e, "src/Runner.php", (5, 20), "Change signature", Some("int $n = $this->make(), $a")).unwrap();
    assert!(added.iter().any(|l| l.contains("a: $this->x(), n: $this->make()")), "{added:?}");
    assert!(added.iter().any(|l| l.contains("a: $this->v, n: $this->make()")), "{added:?}");
    assert!(added.iter().any(|l| l.contains("$this->make(), $y")), "{added:?}");
}

const PARTS: &str = r#"<?php
namespace App;
use App\Other\Item as Thing;
class Parts {
    private $list = [];
    public function add($item, ?Thing $old, array $counts): array {
        // <own parameter
        $item = strtolower($item);
        // own parameter>
        // <native types only
        if ($old === null) { $this->list[] = $item; }
        // native types only>
        // <array element
        $counts['n'] .= $item;
        // array element>
        return $counts;
    }
    public function find(array $keys): ?string {
        foreach ($keys as $key) {
            // <early null
            if (isset($this->list[$key])) { return $this->get($key); }
            // early null>
        }
        return 'none';
    }
    private function get($key): ?string { return $this->list[$key]; }
    public function stop(bool $now): void {
        // <no value
        if ($now) { $n = 2; }
        $this->list = [];
        return;
        // no value>
    }
    public function maybe(bool $now): bool {
        if ($now) { $n = 2; }
        // <maybe unset
        $set = isset($n);
        // maybe unset>
        return $set;
    }
    public function arrow(int $by): array {
        // <arrow function
        $all = array_map(fn($x) => $x * $by, $this->list);
        // arrow function>
        return $all;
    }
    public function page(): string {
        // <include
        $title = 'x';
        // include>
        return include 'page.php';
    }
}
"#;

#[test]
fn extracted_code_does_what_it_did() {
    let mut e = Engine::new("extract", &[COMPOSER, ("src/Parts.php", PARTS)]);
    e.open("src/Parts.php");
    e.check_all();
    let mut extract = |what: &str, name: &str| {
        let line = |mark: String| PARTS.lines().position(|l| l.trim() == mark).unwrap() as u32;
        let (first, last) = (line(format!("// <{what}")) + 1, line(format!("// {what}>")) - 1);
        let width = |n: u32| PARTS.lines().nth(n as usize).unwrap();
        let start = (first, (width(first).len() - width(first).trim_start().len()) as u32);
        refactor_range(&mut e, "src/Parts.php", start, (last, width(last).len() as u32), "Extract method", Some(name)).map(|edits| edits.join("\n"))
    };
    for (what, call, signature) in [
        ("own parameter", "$item = $this->part($item);", "private function part($item)"),
        ("native types only", "$this->part($item, $old);", "private function part($item, ?Thing $old): void"),
        ("array element", "$counts = $this->part($item, $counts);", "private function part($item, array $counts): array"),
        ("no value", "$this->part($now);\n        return;", "private function part(bool $now): void"),
        ("maybe unset", "$set = $this->part($n ?? null);", "private function part($n): bool"),
        ("arrow function", "$all = $this->part($by);", "private function part(int $by)"),
    ] {
        let edits = extract(what, "part").unwrap();
        assert!(edits.contains(call) && edits.contains(signature), "{what}:\n{edits}");
    }
    for (what, name, why) in [
        ("early null", "part", "may be null"),
        ("include", "part", "without their names"),
        ("own parameter", "get", "`get` is taken"),
        ("own parameter", "a-b", "no name in PHP"),
    ] {
        let refused = extract(what, name).unwrap_err();
        assert!(refused.contains(why), "{what}: {refused}");
    }
}

/// Every `is(…)` is given something of another class, so that the report tells its type.
const CLOSURES: &str = r#"<?php
namespace App;
final class Marker {}
class Ev { public string $name = ''; }
class Bus {
    public static function on(\Closure $c): void { $c(new Ev); }
    /** @template R
     * @param callable(Ev): R $c
     * @return list<R> */
    public function map(callable $c): array { return []; }
}
/** @param Marker $z */
function is($z): void {}
function closures(Bus $b, array $list): void {
    $o = null; Bus::on(function (Ev $e) use (&$o) { $o = $e; }); is($o); // null|App\Ev
    $n = 0; Bus::on(function () use (&$n): void { $n++; }); is($n); // int<0, max>
    $a = []; Bus::on(function (Ev $e) use (&$a): void { $a[] = $e; }); is($a[1]); // App\Ev
    $k = []; Bus::on(function (Ev $e) use (&$k): void { $k[$e->name] = $e; }); is($k); // array<string, App\Ev>
    $c = false; Bus::on(function () use (&$c): void { $c = true; }); is($c); // false|true
    $d = 1; $g = function () use (&$d): void { $d = 'later'; }; $g(); is($d); // 'later'
    $u = []; $push = fn ($v) => $u[] = $v; $push(1); is($u); // array{}
    $arr = ['q' => 1]; array_walk($arr, function (&$v) { $v = 'str'; }); is($arr); // array{q: mixed}
    $x = $b->map(fn ($e) => $e->name); is($x); // list<string>
    $m = [$b, 'map']; $y = $m(fn ($e) => 1); is($y); // list<mixed>
    $z = (fn (int ...$i) => $i)(1, 2); is($z); // list<int>
    $q = array_map(null, [1], ['a']); is($q); // non-empty-list<list{1, 'a'}>
    $r = array_reduce([new Ev], fn (?Ev $c, Ev $i) => $c ?? $i); is($r); // App\Ev
    $w = array_values(array_filter($list, static fn ($v): bool => $v instanceof Ev)); is($w); // list<App\Ev>
}
class Mail {
    /** @param mixed[] $a
     * @return static */
    public function __call(string $n, array $a) { return $this; }
    public function show(): void { if (method_exists($this, 'content')) { echo $this->content()->text; } }
}
class Reg { public function group(): void {} }
/** @method Reg prefix(string $p) */
class Router {
    protected function prefix(string $u): string { return $u; }
    /** @param mixed[] $a */
    public function __call(string $n, array $a): mixed { return new Reg; }
}
function route(Router $r): void { $r->prefix('x')->group(); }
trait One { public function one(): int { return 1; } }
trait Two { public function __call(string $n, array $a): mixed { return 1; } }
class Both { use One, Two { __call as macroCall; one as uno; } }
"#;

const PHPUNIT: &str = r#"<?php
namespace PHPUnit\Framework\MockObject;
interface Stub { public function method(string $name): object; }
interface MockObject extends Stub { public function expects(object $rule): object; }
"#;

const TEST_CASE: &str = r#"<?php
namespace PHPUnit\Framework;
abstract class TestCase {
    /** @template T of object
     * @param class-string<T> $c
     * @return T&MockObject\MockObject */
    protected function createMock(string $c): MockObject\MockObject {}
    /** @template T of object
     * @param class-string<T> $c
     * @return T&MockObject\Stub */
    protected static function createStub(string $c): MockObject\Stub {}
    protected function once(): object { return new \stdClass; }
    protected function setUp(): void {}
}
"#;

const MOCKS: &str = r#"<?php
namespace App;
use PHPUnit\Framework\MockObject\{MockObject, Stub};
use PHPUnit\Framework\TestCase;
class Reg { public function where(): static { return $this; } }
class Svc { public function __construct(private Reg $r) {} public function go(): Reg { return $this->r; } }
class SvcTest extends TestCase {
    private Reg $typed;
    /** @var Reg|MockObject */
    private $either;
    private MockObject $bare;
    private Reg&Stub $stub;
    private $untyped;
    /** @var Reg */
    private $doc;
    protected function setUp(): void {
        $this->typed = $this->createMock(Reg::class);
        $this->either = $this->createMock(Reg::class);
        $this->bare = $this->createMock(Reg::class);
        $this->stub = self::createStub(Reg::class);
        $this->untyped = $this->createMock(Reg::class);
        $this->doc = $this->createMock(Reg::class);
    }
    /** @return MockObject|Reg */
    private function made(): MockObject { return $this->createMock(Reg::class); }
    public function testIt(): void {
        $local = $this->createMock(Reg::class);
        foreach ([$this->typed, $this->either, $this->bare, $this->untyped, $this->doc, $local, $this->made()] as $_) {}
        $this->typed->expects($this->once())->method('where'); new Svc($this->typed); $this->typed->where();
        $this->either->expects($this->once())->method('where'); new Svc($this->either); $this->either->where();
        $this->bare->expects($this->once())->method('where'); new Svc($this->bare); $this->bare->where();
        $this->stub->method('where'); new Svc($this->stub); $this->stub->where();
        $this->untyped->expects($this->once())->method('where'); new Svc($this->untyped); $this->untyped->where();
        $this->doc->expects($this->once())->method('where'); new Svc($this->doc); $this->doc->where();
        $local->expects($this->once())->method('where'); new Svc($local); $local->where();
        $this->made()->expects($this->once())->method('where'); new Svc($this->made()); $this->made()->where();
        $local->nope();
        $this->either->nope();
    }
}
"#;

#[test]
fn values_keep_their_type_through_closures_and_mocks() {
    let library = "{\"packages\": [{\"name\": \"phpunit/phpunit\", \"version\": \"12.0.0\", \"install-path\": \"../phpunit/phpunit\", \"autoload\": {\"classmap\": [\"src/\"]}}]}";
    let mut e = Engine::new(
        "closures",
        &[
            COMPOSER,
            ("src/closures.php", CLOSURES),
            ("src/SvcTest.php", MOCKS),
            ("vendor/composer/installed.json", library),
            ("vendor/phpunit/phpunit/src/MockObject.php", PHPUNIT),
            ("vendor/phpunit/phpunit/src/TestCase.php", TEST_CASE),
        ],
    );
    let mut told = |path: &str| -> Vec<String> {
        e.open(path);
        let uri = e.uri(path);
        let r = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
        let mut all = [lines(&r["items"], 1), lines(&r["items"], 2)].concat();
        all.sort();
        all
    };
    let types: Vec<String> = CLOSURES
        .lines()
        .enumerate()
        .filter_map(|(n, l)| l.split_once("; // ").map(|(_, t)| format!("{}: Argument 1 ($z) expects App\\Marker, got {t}", n + 1)))
        .collect();
    assert_eq!(told("src/closures.php"), types);
    let mocks = told("src/SvcTest.php");
    let nope: Vec<_> = MOCKS.lines().enumerate().filter(|(_, l)| l.contains("nope()")).map(|(n, _)| format!("{}: Method nope() not found", n + 1)).collect();
    assert!(mocks.len() == nope.len() && mocks.iter().zip(&nope).all(|(m, n)| m.starts_with(n.as_str())), "{mocks:#?}");
}

const ORDER: &str = r#"<?php
namespace App;
interface Queue { public function take(): int; }
class Order {
    public int $n = 0;
    private array $list = [3, 1];
    public function next(): int { return ++$this->n; }
    public function twice(): int { return $this->next() * 2; }
    public function count(): int { return count($this->list); }
    public function name(): string { return strtoupper(trim('a')) . $this->count(); }
    public function log(string $s): int { echo $s; return 1; }
    private function tail(): int { return array_pop($this->list); }
    /** @param int[] $a */
    private static function sum(array $a): int { sort($a); $s = 0; foreach ($a as $i) { $s += $i; } return $s; }
    public function go(Queue $q): string {
        $a = $this->next() . '1' . $this->twice();
        $a = $this->next() . '2' . $this->count();
        $a = $this->count() . '3' . $this->next();
        $a = $this->count() . '4' . $this->name();
        $a = $this->next() . '5' . $this->n;
        $a = $this->name() . '6' . $this->n;
        $a = $q->take() . '7' . $this->n;
        $a = $this->log('x') . '8' . self::sum([2, 1]);
        $a = self::sum([2, 1]) . '9' . $this->count();
        $a = $this->tail() . '10' . $this->count();
        $a = [$this->next(), '11', array_map(fn ($i) => $this->log($i), [1])];
        $a = [new Order, '12', $this->next()];
        $a = [fn () => $this->next(), '13', $this->count()];
        $a = strlen('b') . '14' . $this->next();
        $a = [new \LogicException('e'), '15', $this->next()];
        $a = [new Late, '16', $this->next()];
        $a = [new Loud, '17', $this->next()];
        return $a;
    }
}
class Late extends \RuntimeException { private int $at = 3; }
class Loud extends Louder {}
class Louder { public function __construct() { echo 'made'; } }
"#;

#[test]
fn an_extracted_call_runs_no_earlier_than_it_did() {
    let mut e = Engine::new("order", &[COMPOSER, ("src/Order.php", ORDER)]);
    e.open("src/Order.php");
    let mut extract = |n: u32| {
        let mark = format!("'{n}'");
        let (line, text) = ORDER.lines().enumerate().find(|(_, l)| l.contains(&mark)).unwrap();
        let from = text.find(&mark).unwrap() + mark.len() + if text.contains(&format!("{mark}, ")) { 2 } else { 3 };
        let to = text.rfind(';').unwrap() - usize::from(text.contains("= ["));
        refactor_range(&mut e, "src/Order.php", (line as u32, from as u32), (line as u32, to as u32), "Extract variable", Some("v")).map(|edits| edits.join("\n"))
    };
    for (n, first) in [(1, "$this->next()"), (2, "$this->next()"), (3, "$this->count()"), (5, "$this->next()"), (7, "$q->take()"), (10, "$this->tail()"), (11, "$this->next()"), (17, "new Loud")] {
        let refused = extract(n).unwrap_err();
        assert!(refused.contains(&format!("extract `{first}` first")), "{n}: {refused}");
    }
    for n in [4, 6, 8, 9, 12, 13, 14, 15, 16] {
        assert!(extract(n).unwrap().contains("$v = "), "{n}");
    }
}

const VALUES: &str = r#"<?php
namespace App;
class Values {
    private $list = [1];
    const LAST = 9;
    public function next(): int { return count($this->list); }
    public function all($on) {
        $low = ($on and $this->list);
        $popped = array_pop($this->list) + 1;
        $maybe = $on ? $this->next() : 0;
        $texts = ['1' => 1, 'a' => "1 $on", 'b' => 1];
        $call = $this->list;
        $call(2);
        $name = 'computed';
        return [$this->computed(), $this->$name(), $low, $popped, $maybe, $texts];
    }
    private function computed(): int { return 4; }
    private function whole(int $n): int { return $n; }
    public function wholes(): array { return [$this->whole('5'), $this->whole(6)]; }
}
"#;

#[test]
fn small_refactorings_keep_what_the_code_does() {
    let mut e = Engine::new("values", &[COMPOSER, ("src/Values.php", VALUES)]);
    e.open("src/Values.php");
    e.check_all();
    // The place of `what`, which is on one line.
    let place = |what: &str| {
        let at = VALUES.find(what).unwrap();
        let line = VALUES[..at].matches('\n').count() as u32;
        let column = (at - VALUES[..at].rfind('\n').unwrap() - 1) as u32;
        ((line, column), (line, column + what.len() as u32))
    };
    let mut change = |from: (u32, u32), to: (u32, u32), title: &str, name: Option<&str>| {
        refactor_range(&mut e, "src/Values.php", from, to, title, name).map(|edits| edits.join("\n"))
    };

    let (from, to) = place("$on and $this->list");
    assert!(change(from, to, "Extract variable", Some("both")).unwrap().contains("$both = ($on and $this->list);"));
    let (from, to) = place("$this->list) + 1");
    let popped = change(from, (to.0, to.1 - 5), "Extract variable", Some("list")).unwrap_err();
    assert!(popped.contains("the call it is passed to changes it"), "{popped}");

    let (from, _) = place("1, 'a'");
    let ones = change(from, (from.0, from.1 + 1), "Extract constant (all", Some("ONE")).unwrap();
    assert_eq!(ones.matches("self::ONE").count(), 4, "{ones}");

    let (from, _) = place("$call = ");
    assert!(change(from, from, "Inline variable", None).unwrap().contains("($this->list)"));
    let (from, _) = place("computed(), ");
    let computed = change(from, from, "Inline all calls", None).unwrap_err();
    assert!(computed.contains("may call it"), "{computed}");

    let (from, _) = place("whole(6)");
    assert_eq!(change(from, from, "Inline call", None).unwrap().split(": ").last(), Some("6"));

    // Only `$on` decides whether the call runs, and `whole` makes '5' a number.
    let (next, next_end) = place("$this->next()");
    let (whole, _) = place("whole('5')");
    for (from, to, title) in [(next, next_end, "Extract variable"), (whole, whole, "Inline call")] {
        let uri = e.uri("src/Values.php");
        let range = json!({"start": {"line": from.0, "character": from.1}, "end": {"line": to.0, "character": to.1}});
        let offered = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": range, "context": {"diagnostics": []}}));
        assert!(!offered.to_string().contains(title), "{offered:#}");
    }
}

#[test]
fn a_variable_that_is_used_by_its_name_keeps_it() {
    let code = r#"<?php
function a() { $abc = 1; return compact('abc') + ["${abc}"]; }
function b() { $abc = 1; $b = 'abc'; return $$b; }
function c() { $abc = 1; return ${'abc'}; }
function d() { $abc = 1; return get_defined_vars(); }
function e() { global $abc; return $abc; }
function f(array $r) { $abc = 1; extract($r); return $abc; }
function g() { $abc = 1; $f = function () { $b = 'x'; return $$b; }; return $f() . $abc; }
"#;
    let mut e = Engine::new("byname", &[COMPOSER, ("src/a.php", code)]);
    e.open("src/a.php");
    let uri = e.uri("src/a.php");
    let mut told = Vec::new();
    for line in 1..8 {
        let at = code.lines().nth(line).unwrap().find("$abc").unwrap() + 1;
        let given = e.try_ask("textDocument/rename", json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": at}, "newName": "$new"}));
        told.push(given.map_or_else(|why| why, |edits| edits.to_string().matches("newText").count().to_string()));
    }
    for (line, why) in [(1, "line 3 can use `$abc`"), (2, "line 4 can use `$abc`"), (3, "line 5 can use `$abc`"), (4, "`$abc` is a global variable (line 6)")] {
        assert!(told[line].contains(why), "{told:#?}");
    }
    assert_eq!([&told[0], &told[5], &told[6]], ["3", "2", "2"], "{told:#?}");
}

#[test]
fn a_variable_becomes_a_property_wherever_it_is_named() {
    let code = r#"<?php
class Shop {
    public function a(): string {
        $x = 'strlen';
        $n = $x('a');
        return "$x and {$x}" . $n . $this->$x() . self::$x();
    }
    public static function b(): string {
        $y = 'strlen';
        return $y('a') . new $y();
    }
    public static function c(): string {
        $z = 'text';
        return "a $z";
    }
}
class Lost extends \Exception {
    protected $message = 'lost';
    protected $where = 'here'; private $p = 'where';
    private function d() { $n = $this->p; return $this->$n; }
}
"#;
    let mut e = Engine::new("property", &[COMPOSER, ("src/a.php", code)]);
    e.open("src/a.php");
    let mut edits = refactor(&mut e, "src/a.php", (3, 9), "Convert $x to instance", None).unwrap();
    edits.retain(|t| !t.contains("private"));
    assert_eq!(edits, ["a.php:4: $this->x", "a.php:5: ($this->x)", "a.php:6: $this->x", "a.php:6: {$this->x}", "a.php:6: {$this->x}", "a.php:6: {$this->x}"]);
    let mut edits = refactor(&mut e, "src/a.php", (8, 9), "Convert $y to static", None).unwrap();
    edits.retain(|t| !t.contains("private"));
    assert_eq!(edits, ["a.php:10: (self::$y)", "a.php:10: self::$y", "a.php:9: self::$y"]);
    assert!(!offers(&mut e, "src/a.php", (12, 9), (12, 9), "Convert $z to static"));
    let edits = refactor(&mut e, "src/a.php", (19, 28), "Inline variable $n", None).unwrap();
    assert!(edits.contains(&"a.php:20: {$this->p}".to_owned()), "{edits:?}");
    // The final one of `Exception`.
    assert!(!offers(&mut e, "src/a.php", (17, 16), (17, 16), "Generate getter"));
    assert!(offers(&mut e, "src/a.php", (17, 16), (17, 16), "Generate setter"));
    assert!(offers(&mut e, "src/a.php", (18, 16), (18, 16), "Generate getter"));
}

#[test]
fn a_change_in_one_file_reaches_the_others() {
    let class = |body: &str| format!("<?php\nnamespace App;\nclass Box {{\n    {body}\n}}\n");
    let user = "<?php\nnamespace App;\nclass User { function go(Box $b) { $b->make()->open(); } }\nclass Lid { function open() {} }\n";
    let (none, lid) = (class("function make() { return $this; }"), class("function make() { return new Lid; }"));
    let mut e = Engine::new("changes", &[COMPOSER, ("src/Box.php", &none), ("src/User.php", user)]);
    let all = |e: &mut Engine| e.ask("workspace/diagnostic", json!({"previousResultIds": []})).to_string();
    let one = |e: &mut Engine| {
        let uri = e.uri("src/User.php");
        e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}})).to_string()
    };
    assert!(all(&mut e).contains("open() not found"));
    e.change("src/Box.php", &lid);
    assert!(!all(&mut e).contains("not found"));
    // The same with both files open.
    e.open("src/Box.php");
    e.open("src/User.php");
    assert!(!one(&mut e).contains("not found"));
    e.edit("src/Box.php", &none);
    assert!(one(&mut e).contains("open() not found"));
    e.edit("src/Box.php", &class(""));
    assert!(one(&mut e).contains("make() not found"));
    e.edit("src/Box.php", &lid);
    assert!(!one(&mut e).contains("not found"));
}

#[test]
fn only_the_files_asked_for_are_checked() {
    let wrong = |name: &str| format!("<?php\nnamespace App;\nclass {name} {{ function go() {{ return new None; }} }}\n");
    let mut e = Engine::new("asked", &[COMPOSER, ("src/One.php", &wrong("One")), ("src/a b/Two.php", &wrong("Two")), ("src/Three.php", &wrong("Three"))]);
    assert_eq!(e.check_all().len(), 3);
    let files = [e.uri("src/One.php"), e.uri("src/a b/Two.php").replace(' ', "%20")];
    let r = e.ask("workspace/diagnostic", json!({"previousResultIds": [], "files": files}));
    let found = r["items"].as_array().unwrap();
    assert!(found.len() == 2 && found.iter().all(|f| f["items"].to_string().contains("None")), "{r}");
}

#[test]
fn a_change_in_an_included_file_reaches_the_page() {
    let page = "<?php\nrequire_once __DIR__ . '/setup.php';\n$box->open();\nrequire_once __DIR__ . '/late.php';\n$lid->shut();\n";
    let classes = "<?php\nnamespace App;\nclass Box {}\nclass Lid { function open() {} }\n";
    let (boxed, lid) = ("<?php\n$box = new App\\Box;\n", "<?php\n$box = new App\\Lid;\n");
    let mut e = Engine::new("includes", &[COMPOSER, ("src/Box.php", classes), ("src/Page.php", page), ("src/setup.php", boxed)]);
    let all = |e: &mut Engine| e.ask("workspace/diagnostic", json!({"previousResultIds": []})).to_string();
    assert!(all(&mut e).contains("open() not found") || all(&mut e).contains("'open' not found"));
    e.change("src/setup.php", lid);
    assert!(!all(&mut e).contains("open"));
    // The same with the page open, and then a file that was not there.
    e.open("src/Page.php");
    e.change("src/setup.php", boxed);
    assert!(e.errors("src/Page.php").iter().any(|l| l.contains("open")));
    e.change("src/setup.php", lid);
    assert!(!e.errors("src/Page.php").iter().any(|l| l.contains("open")));
    let late = e.root.join("src/late.php");
    std::fs::write(late, "<?php\n$lid = new App\\Lid;\n").unwrap();
    let uri = e.uri("src/late.php");
    e.send(json!({"jsonrpc": "2.0", "method": "workspace/didChangeWatchedFiles", "params": {"changes": [{"uri": uri, "type": 1}]}}));
    assert!(e.errors("src/Page.php").iter().any(|l| l.contains("shut")));
}

const MISSING: &str = r#"<?php
namespace App;
class Uses {
    public function go(Uses $other, \DateTime $now, callable $f) {
        $this->then = $f;
        $this->first($now, 2, $now->format('c'));
        if (!$other->second()) { static::third(); }
        $this->list[] = helper($now);
        echo self::LIMIT, $this->go(...);
        throw new Broken('x');
    }
}
"#;

#[test]
fn what_is_missing_can_be_created() {
    let mut e = Engine::new("create", &[COMPOSER, ("src/Uses.php", MISSING)]);
    e.open("src/Uses.php");
    let mut create = |name: &str| {
        let at = MISSING.find(name).unwrap();
        let line = MISSING[..at].matches('\n').count();
        let place = json!({"line": line, "character": at - MISSING[..at].rfind('\n').unwrap() - 1});
        let uri = e.uri("src/Uses.php");
        let offered = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": {"start": place, "end": place}, "context": {"diagnostics": []}}));
        offered.as_array().unwrap().iter().find(|a| a["title"].as_str().unwrap().starts_with("Create ")).map(|a| a["edit"].to_string())
    };
    let mut made = |name: &str, what: &str| {
        let edit = create(name).unwrap_or_else(|| panic!("{name} can't be created"));
        assert!(edit.contains(&json!(what).to_string().trim_matches('"').to_owned()), "{edit}");
    };
    made("first(", "private function first(\\DateTime $now, int $number, string $format): void");
    made("second(", "private function second(): bool");
    made("third(", "protected static function third(): void");
    made("list[", "private array $list = [];");
    made("then =", "private $then;");
    made("helper(", "function helper(\\DateTime $now)");
    made("LIMIT", "private const LIMIT = null;");
    made("Broken(", "class Broken extends \\RuntimeException");
    assert_eq!(create("format("), None);
    assert_eq!(create("go(..."), None);
}

#[test]
fn a_class_named_in_a_string_is_a_usage() {
    let run = r#"<?php
namespace App;
$a = ['App\Mail\Mailer', 'App\\Mail\\Mailer', "\App\Mail\Mailer", 'App\Nope\Mailer', '~\d\w~'];
call_user_func('App\Mail\Mailer::send');
"#;
    let mailer = "<?php\nnamespace App\\Mail;\nclass Mailer { static function send() {} }\n";
    let mut e = Engine::new("strings", &[COMPOSER, ("src/Mail/Mailer.php", mailer), ("src/run.php", run)]);
    assert!(e.check_all().iter().all(|(_, errors)| errors.is_empty()));
    e.open("src/Mail/Mailer.php");
    let uri = e.uri("src/Mail/Mailer.php");
    let at = json!({"textDocument": {"uri": uri}, "position": {"line": 2, "character": 8}});
    let mut ask = at.clone();
    ask["context"] = json!({"includeDeclaration": false});
    assert_eq!(e.ask("textDocument/references", ask).as_array().unwrap().len(), 4);
    let mut ask = at;
    ask["newName"] = json!("Post");
    let edit = e.ask("textDocument/rename", ask).to_string();
    for new in [r"App\\Mail\\Post", r"App\\\\Mail\\\\Post", r"\\\\App\\\\Mail\\\\Post"] {
        assert!(edit.contains(&format!("\"newText\":\"{new}\"")), "{new}: {edit}");
    }
    assert!(!edit.contains("Nope"));
}

#[test]
fn a_member_named_for_reflection_is_a_usage() {
    let code = r#"<?php
class Box {
    private array $list = [];
    const TOP = 1;
    public function open() {}
}
function look(Box $b) {
    method_exists($b, 'open'); method_exists('Box', 'open'); new ReflectionMethod(Box::class, 'open'); new \ReflectionMethod('Box::open');
    (new ReflectionClass($b))->getMethod('open'); (new ReflectionClass(Box::class))->hasMethod('open'); method_exists($b, 'shut');
    property_exists($b, 'list'); property_exists(Box::class, 'list'); new ReflectionProperty(Box::class, 'list'); (new ReflectionClass(Box::class))->getProperty('list');
    new ReflectionClassConstant(Box::class, 'TOP'); (new ReflectionClass(Box::class))->getConstant('TOP');
}
"#;
    let mut e = Engine::new("reflection", &[COMPOSER, ("src/a.php", code)]);
    assert_eq!(e.errors("src/a.php"), Vec::<String>::new());
    let uri = e.uri("src/a.php");
    for (line, name, new, count) in [(4, "open", "begin", 7), (2, "list", "rows", 5), (3, "TOP", "MAX", 3)] {
        let at = json!({"line": line, "character": code.lines().nth(line).unwrap().find(name).unwrap()});
        let edits = e.ask("textDocument/rename", json!({"textDocument": {"uri": uri}, "position": at, "newName": new}));
        assert_eq!(edits.to_string().matches(new).count(), count, "{name}: {edits:#}");
    }
}

/// It is a variable of the constructor and a property at once.
#[test]
fn a_promoted_parameter_is_renamed_as_both_from_everywhere() {
    let class = "<?php
namespace App;
class P {
    /** @param int $one the first */
    public function __construct(protected int $one, public readonly ?string $two = null) {
        echo $one + 1, \"$one\";
        $f = fn() => $one;
        $g = function() use ($one) { return $one; };
        $this->one = $one * 2;
        extract(compact('one'));
    }
    public function sum(int $other): int { return $this->one + $other; }
    public function mine(string $one): string { return $one; }
}
";
    let below = "<?php
namespace App;
class Q extends P {
    public function __construct(int $one) { parent::__construct(one: $one, two: 'x'); echo $this->one; }
}
";
    let mut e = Engine::new("promoted", &[COMPOSER, ("src/P.php", class), ("src/Q.php", below)]);
    e.open("src/P.php");
    e.open("src/Q.php");
    let places = [("src/P.php", 4, 47), ("src/P.php", 5, 14), ("src/P.php", 7, 30), ("src/P.php", 8, 16), ("src/P.php", 11, 58), ("src/Q.php", 3, 66), ("src/Q.php", 3, 99)];
    let mut all = Vec::new();
    for (file, line, character) in places {
        let at = json!({"textDocument": {"uri": e.uri(file)}, "position": {"line": line, "character": character}});
        let mut ask = at.clone();
        ask["context"] = json!({"includeDeclaration": false});
        let used = e.ask("textDocument/references", ask).as_array().map_or(0, Vec::len);
        let mut ask = at;
        ask["newName"] = json!("first");
        let edit = e.ask("textDocument/rename", ask);
        let mut spots: Vec<_> = edit["documentChanges"].as_array().into_iter().flatten().flat_map(|d| d["edits"].as_array().unwrap().iter().map(move |x| (d["textDocument"]["uri"].to_string(), x["range"]["start"]["line"].as_u64().unwrap(), x["range"]["start"]["character"].as_u64().unwrap(), x["newText"].to_string()))).collect();
        if let Some(changes) = edit["changes"].as_object() {
            spots.extend(changes.iter().flat_map(|(uri, edits)| edits.as_array().unwrap().iter().map(move |x| (uri.clone(), x["range"]["start"]["line"].as_u64().unwrap(), x["range"]["start"]["character"].as_u64().unwrap(), x["newText"].to_string()))));
        }
        spots.sort();
        all.push((used, spots));
    }
    assert!(all.iter().all(|a| *a == all[0]), "{all:#?}");
    assert_eq!((all[0].0, all[0].1.len()), (10, 13), "{:#?}", all[0]);
}

#[test]
fn a_property_gets_accessors_and_every_use_calls_them() {
    let class = "<?php\nnamespace App;\nclass P {\n    public int $x = 1;\n    public array $list = [];\n    function own(): int { return $this->x; }\n}\n";
    let user = "<?php\nnamespace App;\nfunction f(P $p, ?P $q) {\n    $p->x = $q?->x;\n    $p->x += 1 + 2;\n    return \"$p->x {$p->x}\";\n}\n";
    let other = "<?php\nnamespace App;\nfunction g(P $p) {\n    $p->list[] = 1;\n}\n";
    let mut e = Engine::new("encapsulate", &[COMPOSER, ("src/P.php", class), ("src/f.php", user), ("src/g.php", other)]);
    e.open("src/P.php");
    e.check_all();
    let x = refactor_range(&mut e, "src/P.php", (3, 16), (3, 16), "Encapsulate '$x'", None).unwrap().join("\n");
    for expected in [
        "P.php:4: private", "function getX(): int", "->setX(", "?->getX()", "->setX($p->getX() + (", "->getX()}",
    ] {
        assert!(x.contains(expected), "{expected} in {x}");
    }
    assert!(!x.contains("P.php:6:"), "{x}");
    let list = refactor_range(&mut e, "src/P.php", (4, 18), (4, 18), "Encapsulate '$list'", None).unwrap_err();
    assert!(list.contains("an element of it is written at src/g.php:4"), "{list}");
}

const REPORT: &str = "<?php
declare(strict_types=1);
namespace App;
use Countable;
use ArrayObject as Bag;
class Report implements Countable {
    private Bag $rows;
    private readonly int $made;
    // How many.
    private int $n = 0; // so far
    public function __construct() { $this->rows = new Bag(); $this->made = 1; }
    /** @return self */
    public function add(string $row): self { $this->rows[] = $row; $this->n++; return $this; }
    #[\\Override]
    public function count(): int { return $this->n; }
    private function secret(): int { return $this->made; }
    public function open(self $o): int { return $o->secret(); }
}
";

#[test]
fn members_go_to_a_new_superclass() {
    let mut e = Engine::new("superclass", &[COMPOSER, ("src/Report.php", REPORT), ("src/two.php", "<?php\nnamespace App;\nclass Two { public $a; }\nclass Three {}\n")]);
    e.open("src/Report.php");
    e.open("src/two.php");
    e.check_all();
    let title = "Extract a superclass with";
    let add = refactor_range(&mut e, "src/Report.php", (6, 0), (12, 95), title, None).unwrap().join("\n");
    for expected in ["use ArrayObject as Bag;\n\nabstract class", "protected readonly int $made", "@return Report */", "add(string $row): Report {"] {
        assert!(add.contains(expected) && !add.contains("Countable"), "{expected} in {add}");
    }
    let made = refactor_range(&mut e, "src/Report.php", (7, 0), (7, 40), title, None).unwrap_err();
    assert!(made.contains("line 11 writes `$made`"), "{made}");
    let rows = refactor_range(&mut e, "src/Report.php", (12, 0), (12, 95), title, None).unwrap_err();
    assert!(rows.contains("uses `$rows`, which would stay; select it too"), "{rows}");
    let count = refactor_range(&mut e, "src/Report.php", (8, 0), (14, 60), title, None).unwrap_err();
    assert!(count.contains("line 11 uses `$rows`"), "{count}");
    let secret = refactor_range(&mut e, "src/Report.php", (16, 0), (16, 70), title, None).unwrap_err();
    assert!(secret.contains("line 17 uses `secret()`, which only `Report` can"), "{secret}");
    let n = refactor_range(&mut e, "src/Report.php", (8, 0), (9, 35), title, Some("Counted")).unwrap().join("\n");
    let file = "Counted.php:1: <?php\n\ndeclare(strict_types=1);\n\nnamespace App;\n\nabstract class Counted\n{\n    // How many.\n    protected int $n = 0; // so far\n}";
    assert!(n.contains(file) && n.contains("Report.php:6:  extends Counted".replace("  ", " ").as_str()), "{n}");
    let empty = refactor_range(&mut e, "src/Report.php", (5, 8), (5, 8), "Extract an empty superclass", None).unwrap().join("\n");
    assert!(empty.contains("abstract class AbstractReport\n{\n}"), "{empty}");
    // Composer would not look for it by its name.
    let two = refactor_range(&mut e, "src/two.php", (2, 12), (2, 22), title, None).unwrap().join("\n");
    assert!(two.contains("two.php:3: abstract class AbstractTwo\n{\n    public $a;\n}"), "{two}");
}

const TICKET: &str = "<?php
declare(strict_types=1);
namespace App;

use Countable;
use DateTimeImmutable as Time;
use Throwable;

/** @template T of object */
class Ticket extends Base implements Countable
{
    public const OPEN = 'open';
    protected const LEVEL = 1;
    public $size = 3;

    public function __construct(private ?Throwable $why = null)
    {
    }

    /**
     * When it was made.
     *
     * @param T $by
     */
    final public function made(Time $now, self $other, string $state = self::OPEN, ?Throwable ...$more): ?self
    {
        $late = $now->getTimestamp() > 5;
        return $late ? $other : null;
    }

    public static function &all(): array { static $all = []; return $all; }

    public function count(): int
    {
        return $this->kept();
    }

    protected function kept(): int { return self::LEVEL + $this->size; }
    protected function closed(): int { return 2; }
    private function secret(): int { return 1; }
}
";
const TICKETS: &str = "<?php
namespace App;
class Late extends Ticket { protected function closed(): int { return 3; } }
function first(Ticket $t): string { return Ticket::OPEN . $t->size . count(Ticket::all()); }
function build(): Ticket { return new Ticket(); }
";

fn offers(e: &mut Engine, path: &str, start: (u32, u32), end: (u32, u32), title: &str) -> bool {
    let position = |at: (u32, u32)| json!({"line": at.0, "character": at.1});
    let range = json!({"start": position(start), "end": position(end)});
    let uri = e.uri(path);
    let offered = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": range, "context": {"diagnostics": []}}));
    offered.as_array().into_iter().flatten().any(|a| a["title"].as_str().unwrap().starts_with(title))
}

fn ticket(name: &str) -> Engine {
    let base = "<?php\nnamespace App;\nabstract class Base { protected function late(): int { return 1; } }\n";
    let kept = "<?php\nnamespace App;\ninterface Kept { public const A = 1; public function keep(): void; }\n";
    let mut e = Engine::new(name, &[COMPOSER, ("src/Ticket.php", TICKET), ("src/tickets.php", TICKETS), ("src/Base.php", base), ("src/Kept.php", kept)]);
    e.open("src/Ticket.php");
    e.open("src/tickets.php");
    e.open("src/Kept.php");
    e.check_all();
    e
}

#[test]
fn an_extracted_interface_says_what_the_class_does() {
    let mut e = ticket("interface");
    let made = refactor(&mut e, "src/Ticket.php", (9, 8), "Extract interface", None).unwrap().join("\n");
    for expected in [
        "TicketInterface.php:1: <?php\n\ndeclare(strict_types=1);\n\nnamespace App;\n\nuse DateTimeImmutable as Time;\nuse Throwable;\n\n/**\n * @template T of object\n */\ninterface TicketInterface\n{\n",
        "     * @param T $by\n     */\n    public function made(Time $now, Ticket $other, string $state = Ticket::OPEN, ?Throwable ...$more): ?Ticket;\n",
        "    public static function &all(): array;\n",
        "    public function count(): int;\n}",
        "Ticket.php:10: , TicketInterface",
    ] {
        assert!(made.contains(expected), "{expected} in {made}");
    }
    assert!(!made.contains("kept") && !made.contains("__construct"), "{made}");
    let taken = refactor(&mut e, "src/Ticket.php", (9, 8), "Extract interface", Some("Late")).unwrap_err();
    assert!(taken.contains("`Late` is taken"), "{taken}");
}

#[test]
fn whole_lines_can_be_extracted_and_get_a_free_name() {
    let mut e = ticket("whole_lines");
    // With the brace that ends the method, and from the one that starts it.
    let count = refactor_range(&mut e, "src/Ticket.php", (34, 0), (35, 5), "Extract method", None).unwrap().join("\n");
    assert!(count.contains("35: ") && count.contains("return $this->kept();") && !count.contains("36: "), "{count}");
    refactor_range(&mut e, "src/Ticket.php", (33, 0), (35, 5), "Extract method", None).unwrap();
    // From one method into the next.
    assert!(!offers(&mut e, "src/Ticket.php", (27, 0), (34, 29), "Extract method"));
    let late = refactor_range(&mut e, "src/Ticket.php", (26, 0), (26, 60), "Extract method", Some("late")).unwrap_err();
    assert!(late.contains("`late` is taken"), "{late}");
}

#[test]
fn nothing_gets_less_visible_than_its_uses_need() {
    let mut e = ticket("visibility");
    let mut make = |file: &str, line: u32, at: u32, title: &str| refactor(&mut e, file, (line, at), title, None);
    for (line, at, title, why) in [
        (11, 18, "Make protected", "it is used, or may be, at src/tickets.php:4"),
        (13, 13, "Make protected", "src/tickets.php:4"),
        (15, 21, "Make private", "src/tickets.php:"),
        (30, 28, "Make protected", "src/tickets.php:4"),
        (38, 25, "Make private", "src/tickets.php:3"),
        (38, 25, "Make public", "`Late` overrides it and is less visible"),
    ] {
        let told = make("src/Ticket.php", line, at, title).unwrap_err();
        assert!(told.contains(why), "{line} {title}: {told}");
    }
    assert_eq!(make("src/Ticket.php", 12, 20, "Make private").unwrap(), ["Ticket.php:13: private"]);
    assert_eq!(make("src/Ticket.php", 37, 25, "Make private").unwrap(), ["Ticket.php:38: private"]);
    assert_eq!(make("src/Ticket.php", 39, 22, "Make public").unwrap(), ["Ticket.php:40: public"]);
    assert!(!offers(&mut e, "src/Kept.php", (2, 50), (2, 50), "Make private"));
}

/// What a trait has is asked for by what its users implement and extend.
#[test]
fn a_trait_and_what_php_calls_by_itself_keep_what_they_are_needed_for() {
    let access = "<?php
namespace App;
trait Access {
    private array $kept = [];
    public function offsetGet(mixed $o): mixed { return $this->kept[$o]; }
    protected function part(): int { return 1; }
    public function free(): int { return 1; }
}
abstract class Whole { abstract protected function part(): int; public function __construct(public int $a) {} }
class User extends Whole implements \\ArrayAccess {
    use Access;
    public function offsetExists(mixed $o): bool { return true; }
    public function offsetSet(mixed $o, mixed $v): void {}
    public function offsetUnset(mixed $o): void {}
    public function __destruct() {}
}
class Failed extends \\Exception {
    private string $path = '';
    public static function at(string $m): static { return new static($m, 0, null); }
}
trait Alone {
    private int $size;
}
";
    let mut e = Engine::new("trait_users", &[COMPOSER, ("src/Access.php", access)]);
    e.open("src/Access.php");
    let mut refused = |line: u32, at: u32, title: &str| refactor(&mut e, "src/Access.php", (line, at), title, None).err();
    for (line, title) in [(4, "Make private"), (4, "Make protected"), (5, "Make private"), (14, "Make private"), (14, "Make protected")] {
        assert!(refused(line, 24, title).is_some(), "{line} {title}");
    }
    assert_eq!(refused(6, 22, "Make private"), None);
    let mut offered = |line: u32| offers(&mut e, "src/Access.php", (line, 20), (line, 20), "Generate constructor");
    assert_eq!([3, 17, 21].map(&mut offered), [false, false, true]);
}

#[test]
fn a_function_never_gets_the_name_of_a_keyword() {
    let mut e = Engine::new("keyword_names", &[COMPOSER, ("src/f.php", "<?php\nfunction f(array $a) {\n    if ($a) {\n        unset($_SERVER['a'], $_SERVER['b']);\n    }\n}\n")]);
    e.open("src/f.php");
    let made = refactor_range(&mut e, "src/f.php", (3, 8), (3, 44), "Extract function", None).unwrap().join("\n");
    assert!(made.contains("extracted()") && !made.contains("function unset"), "{made}");
}

const MEMBERS: &str = "<?php
namespace App;
abstract class Base {
    final public function run(int $x = 1): int { return $x + $this->step(); }
    protected function step(): int { return 2; }
    public function twice(): int { return $this->run(5) * 2; }
    public function plain(int $x): int { return $x * 10; }
    public static function of(self $b): string { return self::class . static::class; }
    public static function make(): string { return self::NAME . \\strlen('a'); }
    public const NAME = 'n';
}
class One extends Base { public $size = 3; }
class Two extends Base {
    public $k = 1;
    public function join(One $one, int $n): int { return $one->size + $this->k + $n; }
}
class Tools {}
function all(One $a, Two $b): string {
    return $b->join($a, 2) . Base::make() . call_user_func('App\\Base::make') . constant('App\\Base::NAME');
}
";

#[test]
fn members_move_with_their_usages_or_not_at_all() {
    let mut e = Engine::new("members", &[COMPOSER, ("src/members.php", MEMBERS)]);
    e.open("src/members.php");
    e.check_all();
    let at = |what: &str, skip: usize| {
        let at = MEMBERS.find(what).unwrap() + skip;
        let start = MEMBERS[..at].rfind('\n').unwrap() + 1;
        (MEMBERS[..at].matches('\n').count() as u32, (at - start) as u32)
    };
    let mut change = |from: (u32, u32), to: (u32, u32), title: &str, name: Option<&str>| {
        refactor_range(&mut e, "src/members.php", from, to, title, name).map(|edits| edits.join("\n"))
    };

    let run = at("run(int", 0);
    let pushed = change(run, run, "Push 'run'", None).unwrap();
    assert_eq!(pushed.matches("final public function run(int $x = 1): int { return $x + $this->step(); }").count(), 2, "{pushed}");
    assert!(pushed.contains("abstract public function run(int $x = 1): int;"), "{pushed}");

    let plain = at("plain(", 0);
    assert!(change(plain, plain, "Make 'plain' static", None).unwrap().ends_with(": static"));
    let ten = at("10;", 0);
    let introduced = change(ten, (ten.0, ten.1 + 2), "Introduce parameter", Some("factor")).unwrap();
    assert!(introduced.contains("int $x, int $factor = 10") && introduced.contains(": $factor"), "{introduced}");

    let make = at("make()", 0);
    let moved = change(make, make, "Move 'make' to another class", Some("Tools")).unwrap();
    assert!(moved.contains("return Base::NAME . \\strlen('a');"), "{moved}");
    assert!(moved.contains(": Tools\n") && moved.contains(": App\\Tools"), "{moved}");
    let name = at("NAME =", 0);
    let moved = change(name, name, "Move 'NAME' to another class", Some("Tools")).unwrap();
    assert_eq!(moved.matches(": Tools").count(), 1, "{moved}");
    assert!(moved.contains(": App\\Tools"), "{moved}");
    let of = at("of(self", 0);
    let late = change(of, of, "Move 'of' to another class", Some("Tools")).unwrap_err();
    assert!(late.contains("names `static`"), "{late}");

    let join = at("join(One", 0);
    let moved = change(join, join, "Move 'join' to 'One'", None).unwrap();
    assert!(moved.contains("join(Two $two, int $n): int { return $this->size + $two->k + $n; }"), "{moved}");
    assert!(moved.contains(": $a") && moved.contains(": $b"), "{moved}");
}

#[test]
fn what_a_new_version_breaks_is_told_with_its_usages() {
    let old = "<?php\nnamespace Acme;\ninterface Job { public function run(int $n); }\nclass Tool {\n    public function cut(string $a) {}\n    public function dig() {}\n}\n";
    let new = "<?php\nnamespace Acme;\ninterface Job { public function run(int $n): void; }\nclass Tool {\n    public function cut(string $a, int $deep) {}\n}\n";
    let used = "<?php\nnamespace App;\nclass Work implements \\Acme\\Job {\n    public function run(int $n) { (new \\Acme\\Tool)->cut('a'); }\n}\n";
    let package = r#"{"name": "acme/tool", "autoload": {"psr-4": {"Acme\\": "src/"}}}"#;
    let installed = r#"{"packages": [{"name": "acme/tool", "version": "1.0.0", "install-path": "../acme/tool", "autoload": {"psr-4": {"Acme\\": "src/"}}}]}"#;
    let files = [
        COMPOSER,
        ("src/Work.php", used),
        ("vendor/composer/installed.json", installed),
        ("vendor/acme/tool/composer.json", package),
        ("vendor/acme/tool/src/all.php", old),
        ("new/composer.json", package),
        ("new/src/all.php", new),
    ];
    let mut e = Engine::new("api-diff", &files);
    let root = e.root.display().to_string();
    let told = e.ask("semadex/task", json!({"task": "api-diff", "args": ["acme/tool", "new"], "cwd": root}));
    let row = |name: &str, what: &str, used: &[&str]| json!({"name": name, "what": what, "used_in": used});
    let callers = [row("Acme\\Tool::cut()", "needs one more argument, int $deep", &["src/Work.php:4"]), row("Acme\\Tool::dig()", "method is gone", &[])];
    assert_eq!(told["data"]["breaks_callers"], json!(callers), "{told}");
    assert_eq!(told["data"]["breaks_subclasses"], json!([row("Acme\\Job::run()", "returns void, was anything", &["src/Work.php:4"])]), "{told}");
}

#[test]
fn files_and_folders_move_with_what_names_them() {
    let doc = "<?php\nnamespace App\\Comment;\nclass Doc extends \\App\\Comment { const DATA = __DIR__ . '/../../data/x.json'; }\n";
    let page = "<?php\nnamespace App;\n\nuse App\\Comment\\Doc;\n\nclass Page {\n    function f(?Comment\\Doc $a, Doc $b): Comment { return new Comment\\Doc; }\n}\n";
    let files = [
        ("composer.json", "{\"autoload\": {\"psr-4\": {\"App\\\\\": \"src/\"}, \"files\": [\"lib/f.php\"]}, \"autoload-dev\": {\"psr-4\": {\"App\\\\\": \"tests/\"}}}"),
        ("lib/f.php", "<?php\nfunction f(): int { return 1; }\n"),
        ("data/x.json", "{}"),
        ("src/Comment.php", "<?php\nnamespace App;\nclass Comment {}\n"),
        ("src/Comment/Doc.php", doc),
        ("src/Page.php", page),
        ("tests/Comment/DocTest.php", "<?php\nnamespace App\\Comment;\nclass DocTest { function f(): Doc { return new Doc; } }\n"),
        ("index.php", "<?php\nrequire __DIR__ . '/lib/f.php';\nrequire dirname(__FILE__) . '/src/' . $x;\n"),
    ];
    let mut e = Engine::new("moves", &files);
    let mut moved = |from: &str, to: &str| {
        let (old, new) = (e.uri(from), e.uri(to));
        let edit = e.try_ask("workspace/willRenameFiles", json!({"files": [{"oldUri": old, "newUri": new}]}))?;
        let mut texts = std::collections::BTreeMap::new();
        for (uri, edits) in edit["changes"].as_object().into_iter().flatten() {
            let path = uri.rsplit_once("/moves/").unwrap().1.to_string();
            let text = files.iter().find(|(p, _)| *p == path).unwrap().1;
            let offset = |p: &Value| text.split_inclusive('\n').take(p["line"].as_u64().unwrap() as usize).map(str::len).sum::<usize>() + p["character"].as_u64().unwrap() as usize;
            let mut edits: Vec<_> = edits.as_array().unwrap().iter().map(|e| (offset(&e["range"]["start"]), offset(&e["range"]["end"]), e["newText"].as_str().unwrap())).collect();
            edits.sort();
            let mut new = text.to_string();
            edits.iter().rev().for_each(|(from, to, with)| new.replace_range(from..to, with));
            texts.insert(path, new);
        }
        Ok::<_, String>(texts)
    };

    // `Comment` is a class and a folder, and only one of the two folders of the namespace moves.
    let all = moved("src/Comment", "src/Text/Note").unwrap();
    assert_eq!(all["src/Comment/Doc.php"], doc.replace("namespace App\\Comment", "namespace App\\Text\\Note").replace("/../../data", "/../../../data"));
    assert_eq!(all["src/Page.php"], page.replace("Comment\\Doc", "Text\\Note\\Doc"));
    let test = &all["tests/Comment/DocTest.php"];
    assert!(test.contains("namespace App\\Comment;") && test.contains("use App\\Text\\Note\\Doc;"), "{test}");
    assert_eq!(all.len(), 3);

    let all = moved("src/Comment.php", "src/Text/Remark.php").unwrap();
    assert!(all["src/Comment.php"].contains("namespace App\\Text;\nclass Remark"), "{all:?}");
    assert!(all["src/Page.php"].contains("f(?Comment\\Doc $a, Doc $b): Remark"), "{all:?}");
    assert!(all["src/Comment/Doc.php"].contains("extends \\App\\Text\\Remark"), "{all:?}");

    let all = moved("lib", "src/lib").unwrap();
    assert!(all["composer.json"].contains("[\"src/lib/f.php\"]"), "{all:?}");
    assert!(all["index.php"].contains("__DIR__ . '/src/lib/f.php'"), "{all:?}");
    assert_eq!(all.len(), 2);

    assert!(moved("src/Page.php", "src/no-name/Page.php").unwrap_err().contains("is no namespace"));
}

#[test]
fn code_that_can_not_do_what_it_was_written_for_is_told() {
    // Each line has the code that is reported for it, or none.
    let list = [
        ("$x = ['a' => 1, 'b' => 2, 'a' => 3];", "duplicate_array_key"),
        ("$x = [1 => 1, '1' => 2];", "duplicate_array_key"),
        ("$x = [1 => 1, '01' => 2, '1.5' => 3, $a => 4, f() => 5, f() => 6];", ""),
        (r#"$x = ["\xFE" => 1, "\xFF" => 2, "\xFE\xFF" => 3];"#, ""),
        ("if ($a === 'a b') {} elseif ($a === 'a b') {}", "duplicate_condition"),
        ("if ($a === ' ') {} elseif ($a === '') {} elseif (f($a)) {} elseif (f($a)) {}", ""),
        ("if ($a === 1) {} elseif ($a = f()) {} elseif ($a === 1) {}", ""),
        ("switch ($a) { case 'x': break; case 'y': break; case 'x': break; }", "duplicate_case"),
        ("$x = match ($a) { 1, 2 => 1, 2 => 2, default => 3 };", "duplicate_case"),
        ("$x = $a - $a;", "same_operands"),
        ("$x = $a !== $a || f() === f() || $a + $a;", ""),
        ("if ($a = 5) {}", "assignment_in_condition"),
        ("if ($b && $a = null) {}", "assignment_in_condition"),
        ("if (($a = 5) && $b) {} if ($a = f()) {} f() || $a = 5;", ""),
        ("$a = $a;", "self_assignment"),
        ("$x = 5 / 0;", "division_by_zero"),
        ("$a + 1;", "no_effect"),
        ("trim($a);", "no_effect"),
        ("f() or die(); $a and f(); $a ?: f(); $x = f() or die();", ""),
        ("$x = $a and $b;", "weak_operator"),
        ("if ($a); f();", "empty_if"),
        ("foreach ($p as &$v) {} foreach ($p as $v) {}", "reference_after_loop"),
        ("foreach ($p as &$v) {} unset($v); foreach ($p as $v) {}", ""),
        ("$x = sprintf('%s %s', 'a');", "format_argument_count"),
        ("$x = sprintf('%s', 'a', 'b');", "format_argument_count"),
        ("$x = sprintf('50% off');", "format_argument_count"),
        ("$x = sprintf('50% y');", "invalid_format"),
        ("$x = sprintf('%s %s', ...$p) . sprintf($a) . sprintf('%2$s', 1, 2);", ""),
        ("$x = preg_match('/(a/', $a);", "invalid_regex"),
        ("$x = preg_match('/[(]a\\/b/i', $a);", ""),
        ("try { f(); } finally { return; }", "return_in_finally"),
        ("$x = $a ? 1 : 1;", "same_branches"),
        ("$x = $a ? ' ' : '';", ""),
        ("$x = $a == 'x' || 'y';", "constant_condition"),
        ("$x = count($p) >= 0;", "constant_condition"),
        ("$x = !$a == 3;", "negated_operand"),
        ("$a =- 1;", "mistyped_operator"),
        ("$a = -1; $a = - 1; $a =-1;", ""),
        ("new \\RuntimeException('x');", "exception_not_thrown"),
        ("new \\ArrayObject([]);", ""),
        ("$x = date('Y-m-d H:m:s');", "month_as_minutes"),
        ("$x = explode('', $a);", "empty_separator"),
        ("for ($i = 0; $i < 3; $i++) { for ($i = 0; $i < 3; $i++) {} }", "loop_variable_reused"),
        ("for ($i = 0; $i < 3; $i++) { $g = function () { for ($i = 0; $i < 3; $i++) {} }; }", ""),
        ("$x = $this;", "this_without_object"),
        ("$x = strpos($a, 'b') ? 1 : 2;", "position_as_condition"),
        ("#[OnMethod] function g1() {}", "invalid_attribute"),
        ("#[Plain] function g2() {}", "invalid_attribute"),
        ("$x = new class { #[OnMethod] #[Anywhere] function m() { return $this; } };", ""),
    ];
    let mut text = "<?php\n#[Attribute(Attribute::TARGET_METHOD)] class OnMethod {}\n#[Attribute] class Anywhere {}\nclass Plain {}\nfunction f() { return rand(); }\n".to_owned();
    let first = text.lines().count();
    for (i, (code, _)) in list.iter().enumerate() {
        text += &format!("function t{i}($a, $b, array $p) {{ {code} }}\n");
    }
    let mut e = Engine::new("bugs", &[("composer.json", r#"{"require": {"php": ">=8.2"}}"#), ("a.php", &text)]);
    e.open("a.php");
    let uri = e.uri("a.php");
    let report = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    for (i, (code, expected)) in list.iter().enumerate() {
        let found: Vec<_> = report["items"].as_array().unwrap().iter()
            .filter(|d| d["range"]["start"]["line"] == json!(first + i))
            .filter_map(|d| d["code"].as_str())
            .filter(|c| !["unused_variable", "unused_parameter", "unreachable_code"].contains(c))
            .collect();
        let expected: Vec<_> = Some(*expected).into_iter().filter(|c| !c.is_empty()).collect();
        assert_eq!(found, expected, "{code}");
    }
}

/// The versions that CI tries are in its workflow.
#[test]
fn coverage_tells_what_no_test_runs() {
    let mut e = Engine::new("coverage", &[COMPOSER]);
    if runner::install(&e.root).is_none() {
        return;
    }
    let root = e.root.display().to_string();
    let told = e.ask("semadex/task", json!({"task": "coverage", "args": [], "cwd": root}));
    let data = &told["data"];
    assert_eq!(data["files"][0]["file"], "src/Cart.php", "{told:#}");
    assert_eq!(data["files"][0]["never_ran"], json!([[9, 9]]), "{told:#}");
    assert!(told["ok"] == true && data["tests_passed"] == true && data["files"].as_array().unwrap().len() == 1, "{told:#}");
    // Only the tests that can get there.
    let told = e.ask("semadex/task", json!({"task": "coverage", "args": ["src/Cart.php"], "cwd": root}));
    assert_eq!(told["data"]["files"][0]["never_ran"], json!([[9, 9]]), "{told:#}");
    assert!(told["text"].as_str().unwrap().contains("only the 1 tests"), "{told:#}");
}

/// The versions that CI tries are in its workflow.
#[test]
fn some_tests_can_be_run() {
    let mut e = Engine::new("some-tests", &[COMPOSER]);
    if runner::install(&e.root).is_none() {
        return;
    }
    let root = e.root.clone();
    let mut run = |args: &[&str]| e.try_ask("semadex/task", json!({"task": "tests", "args": args, "cwd": root}));
    let told = run(&["tests/CartTest.php"]).unwrap();
    assert!(told["ok"] == true && told["data"]["ran"] == 1, "{told:#}");
    let cart = root.join("src/Cart.php");
    std::fs::write(&cart, runner::CART.replace("array_sum($this->prices)", "4")).unwrap();
    e.change("src/Cart.php", &runner::CART.replace("array_sum($this->prices)", "4"));
    let mut run = |args: &[&str]| e.try_ask("semadex/task", json!({"task": "tests", "args": args, "cwd": root}));
    let told = run(&["--affected", "src/Cart.php:15"]).unwrap();
    let failed = &told["data"]["failed"][0];
    assert!(told["ok"] == false && failed["at"].as_str().unwrap().starts_with("tests/CartTest.php:"), "{told:#}");
    assert!(failed["message"].as_str().unwrap().contains("4 is identical to 3"), "{told:#}");
    assert!(run(&["NoSuchTest"]).unwrap_err().contains("no such test"));
}

const SHOP: &[(&str, &str)] = &[
    ("composer.json", r#"{"name": "a/b", "type": "project", "autoload": {"psr-4": {"App\\": "src/"}}, "autoload-dev": {"psr-4": {"Tests\\": "tests/"}}}"#),
    ("index.php", "<?php\nrequire 'vendor/autoload.php';\necho (new App\\Cart(new App\\Flat()))->total(3);\necho call_user_func([new App\\Hooks(), 'on' . $argv[1]]);\n"),
    (
        "src/Cart.php",
        "<?php\nnamespace App;\nclass Cart {\n    private int $left = 0;\n    public function __construct(private Rate $rate) {}\n    public function total(int $n): int { return $this->rate->of($n) + self::BASE; }\n    const BASE = 1;\n    const OLD = 2;\n    public function forgotten(): int { return $this->alone(); }\n    private function alone(): int { return 1; }\n    public function count(): int { return 1; }\n}\n",
    ),
    ("src/Rate.php", "<?php\nnamespace App;\ninterface Rate { public function of(int $n): int; }\n"),
    ("src/Flat.php", "<?php\nnamespace App;\nclass Flat implements Rate {\n    public function of(int $n): int { return $n * 2; }\n}\n"),
    ("src/Hooks.php", "<?php\nnamespace App;\nclass Hooks {\n    public function onStart(): string { return 'a'; }\n    public function never(): string { return 'b'; }\n}\n"),
    ("src/Lost.php", "<?php\nnamespace App;\nclass Lost {\n    public function lose(): void {}\n}\n"),
    (
        "tests/CartTest.php",
        "<?php\nnamespace Tests;\nuse App\\{Cart, Flat, Rate};\nclass CartTest extends \\PHPUnit\\Framework\\TestCase {\n    public function testTotal(): void { $this->assertSame(7, (new Cart(new Flat()))->total(3)); }\n    /** @dataProvider numbers */\n    public function testCount(int $n): void { $this->assertSame($n, (new Cart($this->createMock(Rate::class)))->count()); }\n    public static function numbers(): array { return [[1]]; }\n}\n",
    ),
];

fn names(list: &Value) -> Vec<&str> {
    let mut all: Vec<&str> = list.as_array().unwrap().iter().map(|x| x["name"].as_str().unwrap()).collect();
    all.sort();
    all
}

#[test]
fn unused_code_is_found() {
    let mut e = Engine::new("unused", SHOP);
    let root = e.root.display().to_string();
    let told = e.ask("semadex/task", json!({"task": "unused", "args": [], "cwd": root}));
    let data = &told["data"];
    assert_eq!(names(&data["unused"]), ["App\\Cart::$left", "App\\Cart::OLD", "App\\Cart::alone", "App\\Cart::forgotten", "App\\Hooks::never", "App\\Lost"], "{told:#}");
    assert_eq!(names(&data["only_tests"]), ["App\\Cart::count"], "{told:#}");
    assert_eq!(names(&data["unsure"]), ["App\\Hooks::onStart"], "{told:#}");
    let told = e.ask("semadex/task", json!({"task": "unused", "args": ["src/Lost.php"], "cwd": root}));
    assert_eq!(names(&told["data"]["unused"]), ["App\\Lost"], "{told:#}");

    // What a library offers is for others.
    std::fs::write(e.root.join("composer.json"), SHOP[0].1.replace("\"project\"", "\"library\"")).unwrap();
    let told = e.ask("semadex/task", json!({"task": "unused", "args": [], "cwd": root}));
    assert_eq!(names(&told["data"]["unused"]), ["App\\Cart::$left"], "{told:#}");
    assert!(told["text"].as_str().unwrap().contains("--public"), "{told:#}");
    let told = e.ask("semadex/task", json!({"task": "unused", "args": ["--public"], "cwd": root}));
    assert!(names(&told["data"]["unused"]).contains(&"App\\Lost"), "{told:#}");
}

/// The places marked `// here` are where something bad can get, those marked `// no` are where it can't.
const PAGES: &[(&str, &str)] = &[
    (
        "composer.json",
        r##"{"require":{"php":">=8.1"},"autoload":{"psr-4":{"App\\":"src/"}}}
"##,
    ),
    (
        "index.php",
        r##"<?php
$db = new mysqli('localhost', 'u', 'p', 'd');
$id = $_GET['id'];
$db->query("SELECT * FROM t WHERE id = $id");            // here
$n = (int) $_GET['n'];
$db->query("SELECT * FROM t WHERE id = $n");             // no
if (!is_numeric($_GET['m'])) { die('bad'); }
$db->query("SELECT * FROM t WHERE id = " . $_GET['m']);  // no
echo "Hello " . $_GET['name'];                           // here
echo htmlspecialchars($_GET['name']);                    // no
$page = $_GET['page'] ?? 'home';
if (in_array($page, ['home', 'about'], true)) {
    include "pages/$page.php";                           // no
}
include "pages/$page.php";                               // here
$users = new App\Users($db);
$users->find($_POST['name']);                            //
$users->safe($_POST['name']);                            // no
header('Location: ' . $_GET['to']);                      // here
header('Location: /x?y=' . $_GET['to']);                 // no
$to = BASE . '/?a=' . $_GET['to'];
header("Location: $to");                                 // no
$to = 'https://' . $_GET['to'] . '/';
header("Location: $to");                                 // here
header('Location: ' . $_SERVER['REQUEST_URI']);          // no
switch ($_GET['s']) {
    case 'a': $o = $_GET['s']; break;
    default: $o = 'b';
}
echo $o;                                                 // no
foreach ($_POST['all'] as $k => $v) {
    echo "<li>$v</li>";                                  // here
}
exec('ls ' . escapeshellarg($_GET['dir']));              // no
exec('ls ' . $_GET['dir']);                              // here
move_uploaded_file($_FILES['f']['tmp_name'], '/up/' . $_FILES['f']['name']); // here
call_user_func($_FILES['f']['handler']);                 // no
unlink('/cache/' . $_SERVER['HTTP_HOST']);               // no
move_uploaded_file($_FILES['f']['tmp_name'], '/up/' . basename($_FILES['f']['name'])); // no
$title = $_GET['title'];
require 'view.php';                                      //
$ids = array_map('intval', $_GET['ids']);
$db->query('DELETE FROM t WHERE id IN (' . implode(',', $ids) . ')'); // no
$s = array_map(fn($x) => "'$x'", $_GET['ids']);
$db->query('DELETE FROM t WHERE id IN (' . implode(',', $s) . ')'); // here
$o = unserialize($_COOKIE['c']);                         // here
$st = $db->prepare('SELECT ?'); $st->bind_param('s', $_GET['q']); // no
echo $_SERVER['DOCUMENT_ROOT'], $_SERVER['HTTP_REFERER']; // here
echo clean($_GET['z']), dirty($_GET['z']);               // here
function clean(string $x): string { return htmlspecialchars($x); }
function dirty(string $x): string { return trim($x); }
printf('%d %s', $_GET['a'], htmlspecialchars($_GET['b']));  // no
"##,
    ),
    (
        "view.php",
        r##"<h1><?= $title // here ?></h1>
<p><?= htmlspecialchars($title) ?></p>
"##,
    ),
    (
        "src/Users.php",
        r##"<?php
namespace App;
class Users {
    private string $last = '';
    public function __construct(private \mysqli $db) {}
    public function find(string $name): ?array {
        $this->last = $name;
        return $this->run("SELECT * FROM users WHERE name = '$name'");
    }
    public function safe(string $name): ?array {
        $name = $this->db->real_escape_string($name);
        return $this->run("SELECT * FROM users WHERE name = '$name'");
    }
    private function run(string $sql): ?array {
        return $this->db->query($sql)->fetch_all(); // here
    }
    public function show(): void {
        echo $this->last;   // here
    }
}
"##,
    ),
];

#[test]
fn what_a_visitor_sends_is_followed() {
    let mut e = Engine::new("tainted", PAGES);
    let root = e.root.clone();
    let mut told = |args: &[&str]| e.ask("semadex/task", json!({"task": "tainted", "args": args, "cwd": root}));
    let places = |told: &Value| -> Vec<(String, u64)> {
        let mut all: Vec<_> = told["data"]["found"].as_array().unwrap().iter().map(|f| (f["file"].as_str().unwrap().to_owned(), f["line"].as_u64().unwrap())).collect();
        all.sort();
        all.dedup();
        all
    };
    let mut expected: Vec<(String, u64)> = Vec::new();
    for (name, text) in PAGES {
        let lines = text.lines().zip(1..).filter(|(l, _)| l.contains("// here"));
        expected.extend(lines.map(|(_, n)| ((*name).to_owned(), n)));
    }
    expected.sort();
    let all = told(&["--kept"]);
    assert_eq!(places(&all), expected, "{all:#}");
    let text = all["text"].as_str().unwrap();
    assert!(text.contains("src/Users.php:15: SQL injection: $_POST['name'] gets into"), "{text}");
    let redirects = told(&["--only", "redirect"]);
    assert_eq!(redirects["data"]["found"].as_array().unwrap().len(), 2, "{redirects:#}");
    let view = told(&["view.php"]);
    assert_eq!(places(&view), [("view.php".to_owned(), 1)], "{view:#}");
}

#[test]
fn affected_tests_are_found() {
    let mut e = Engine::new("affected", SHOP);
    let root = e.root.clone();
    let mut affected = |args: &[&str]| e.try_ask("semadex/task", json!({"task": "affected-tests", "args": args, "cwd": root}));
    let tests = |told: &Value| -> Vec<String> {
        let files = told["data"]["files"].as_array().unwrap();
        files.iter().flat_map(|f| names(&f["tests"])).map(|n| n.rsplit("::").next().unwrap().to_owned()).collect()
    };
    // Only an interface connects them.
    assert_eq!(tests(&affected(&["src/Flat.php"]).unwrap()), ["testTotal"]);
    assert!(tests(&affected(&["src/Lost.php"]).unwrap()).is_empty());
    // One method of it, and lines of two.
    assert_eq!(tests(&affected(&["src/Cart.php"]).unwrap()), ["testCount", "testTotal"]);
    assert_eq!(tests(&affected(&["src/Cart.php:11"]).unwrap()), ["testCount"]);
    assert_eq!(tests(&affected(&["src/Cart.php:6-11"]).unwrap()), ["testCount", "testTotal"]);
    assert!(affected(&["src/Cart.php:99"]).unwrap_err().contains("no such line"));

    let git = |args: &[&str]| {
        let done = Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@example.com"]).args(args).current_dir(&root).output().unwrap();
        assert!(done.status.success(), "{done:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "a"]);
    let told = affected(&[]).unwrap_err();
    assert!(told.contains("no PHP file changed since HEAD"), "{told}");
    let change = |file: &str, from: &str, to: &str| {
        let text = std::fs::read_to_string(root.join(file)).unwrap();
        assert!(text.contains(from));
        std::fs::write(root.join(file), text.replace(from, to)).unwrap();
    };
    change("src/Cart.php", "count(): int { return 1; }", "count(): int { return 2; }");
    let told = affected(&[]).unwrap();
    assert_eq!(tests(&told), ["testCount"], "{told:#}");
    assert_eq!(told["data"]["changed"], json!(["App\\Cart::count"]), "{told:#}");
    git(&["commit", "-qam", "b"]);
    change("tests/CartTest.php", "[[1]]", "[[2]]");
    let told = affected(&[]).unwrap();
    assert_eq!(told["data"]["changed"], json!(["Tests\\CartTest::numbers"]), "{told:#}");
    assert!(tests(&told).contains(&"testCount".to_owned()), "{told:#}");
    change("src/Flat.php", "$n * 2", "$n * 3");
    assert_eq!(tests(&affected(&["--since", "HEAD~1"]).unwrap()), ["testCount", "testTotal"]);
}

#[test]
fn tests_of_pest_can_be_affected() {
    let pest = "<?php\nuse App\\{Cart, Flat};\nbeforeEach(fn () => $this->cart = new Cart(new Flat()));\nit('totals', function () { expect(total(3))->toBe(7); });\ntest('nothing', function () { expect(1)->toBe(1); });\nfunction total(int $n): int { return (new Cart(new Flat()))->total($n); }\n";
    let own = |f: &&(&'static str, &'static str)| f.0 != "tests/CartTest.php" && f.0 != "index.php";
    let mut files: Vec<(&str, &str)> = SHOP.iter().filter(own).copied().collect();
    files.push(("tests/CartPest.php", pest));
    files.push(("tests/OtherTest.php", "<?php\ntest('alone', function () { expect(1)->toBe(1); });\n"));
    let mut e = Engine::new("affected_pest", &files);
    let root = e.root.display().to_string();
    let told = e.ask("semadex/task", json!({"task": "affected-tests", "args": ["src/Flat.php"], "cwd": root}));
    let text = told["text"].as_str().unwrap();
    assert!(text.contains("totals") && !text.contains("alone"), "{told:#}");
}

#[test]
fn code_is_found_and_replaced_by_its_shape() {
    let helpers = "<?php\nnamespace App\\Text;\nfunction count($a): int { return 1; }\nclass Str { public static function has(string $a, string $b): bool { return true; } }\n";
    let cart = r#"<?php
namespace App\Shop;
use App\Text\Str;
use App\Log as Journal;
class Cart {
    public array $items = [];
    public function total(): int { return 1; }
    public function a(Order $o, self $c, $unknown): void {
        if (count( $this->items /* all */) === 0 && \count($o->total() ? [1] : []) === 0) {
            // why
            Journal::add("{$c->total()} $o->id");
        }
        $o->total(); $c->total(); $unknown->total();
        !(strpos($o->id, 'x') !== false);
    }
}
class Order extends Cart { public string $id = ''; }
"#;
    let list = "<?php\nnamespace App\\Text;\nfunction b(array $x) { return count($x) === 0; }\nif (strpos('a', 'b') !== false) { }\n";
    let files = [COMPOSER, ("src/Text/helpers.php", helpers), ("src/Shop/Cart.php", cart), ("src/Text/list.php", list), ("src/Log.php", "<?php\nnamespace App;\nclass Log { public static function add(string $s): void {} }\n")];
    let mut e = Engine::new("shape", &files);
    let root = e.root.display().to_string();
    let mut run = |task: &str, args: &[&str]| e.try_ask("semadex/task", json!({"task": task, "args": args, "cwd": root})).unwrap_or_else(|why| json!(why));
    let texts = |told: &Value| told["data"]["matches"].as_array().unwrap_or_else(|| panic!("{told:#}")).iter().map(|m| m["text"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    let news = |told: &Value| told["data"]["matches"].as_array().unwrap_or_else(|| panic!("{told:#}")).iter().map(|m| m["new"].as_str().unwrap().to_owned()).collect::<Vec<_>>();

    // `count` is another function in `App\Text`.
    let told = run("find", &["count($a) === 0"]).to_string();
    assert!(told.contains("means several things") && told.contains(r"\\App\\Text\\count: 1 place"), "{told}");
    let told = run("find", &["\\count($a) === 0"]);
    assert_eq!(texts(&told), ["count( $this->items /* all */) === 0", "\\count($o->total() ? [1] : []) === 0"], "{told:#}");
    let told = run("find", &["count($a) === 0", "--at", "src/Text/list.php"]);
    assert_eq!(texts(&told), ["count($x) === 0"], "{told:#}");
    // An alias, and a class by its last name.
    assert_eq!(texts(&run("find", &["Log::add($a)"])), ["Journal::add(\"{$c->total()} $o->id\")"]);

    let told = run("find", &["$a->total()", "--type", "a=Order"]);
    assert_eq!(texts(&told), ["$o->total()", "$o->total()"], "{told:#}");
    assert_eq!(told["data"]["class_unknown"], json!(["src/Shop/Cart.php:13"]), "{told:#}");
    assert_eq!(texts(&run("find", &["$a->total()", "--type", "a=App\\Shop\\Cart"])).len(), 4);

    // Parentheses where they are needed, a full name where the short one means something else, and
    // nothing in a text.
    let told = run("replace", &["strpos($a, $b) !== false", "Str::has($a, $b)"]);
    assert_eq!(news(&told), ["Str::has($o->id, 'x')", "Str::has('a', 'b')"], "{told:#}");
    let told = run("replace", &["$a->total()", "Order::sum($a) ?: 1", "src/Shop"]);
    assert_eq!(news(&told), ["(Order::sum($o) ?: 1)", "Order::sum($o) ?: 1", "Order::sum($c) ?: 1", "Order::sum($unknown) ?: 1"], "{told:#}");
    assert_eq!(told["data"]["left"][0]["text"], "$c->total()", "{told:#}");
    let told = run("replace", &["$a === 0", "Log::add($a)", "src/Text/list.php"]);
    assert_eq!(news(&told), ["\\App\\Log::add(count($x))"], "{told:#}");
    let told = run("replace", &["count($a) === 0", "\\count($a) < 1", "--at", "src/Shop/Cart.php"]);
    assert_eq!(told["data"]["left"][0]["why"], "a comment in it would be lost", "{told:#}");

    for (args, why) in [
        (vec!["$a", "1"], "a placeholder alone"),
        (vec!["f($a)", "g($b)"], "is not in the pattern"),
        (vec!["f($a)", "g($a);"], "statements by statements"),
        (vec!["f($a", "1"], "neither an expression"),
        (vec!["f($a)", "Nowhere::x($a)"], "no class Nowhere"),
        (vec!["f($a)", "1", "--type", "a=Order"], "only known where"),
    ] {
        let told = run("replace", &args).to_string();
        assert!(told.contains(why), "{args:?}: {told}");
    }

    let told = run("replace", &["if ($c) { ...$x; }", "if (!!$c) { ...$x; }", "src/Shop", "--apply"]);
    assert_eq!((&told["data"]["applied"], &told["data"]["new_errors"]), (&json!(true), &json!([])), "{told:#}");
    let now = std::fs::read_to_string(format!("{root}/src/Shop/Cart.php")).unwrap();
    assert!(now.contains("=== 0)) {\n            // why\n            Journal::add(") && now.contains("$o->id\");\n        }\n"), "{now}");
}

#[test]
fn dependencies_and_cycles_are_told() {
    let installed = r#"{"packages": [
        {"name": "acme/log", "type": "library", "autoload": {"psr-4": {"Acme\\Log\\": "src/"}}, "install-path": "../acme/log"},
        {"name": "acme/clock", "type": "library", "autoload": {"psr-4": {"Acme\\Clock\\": ""}}, "install-path": "../acme/clock"},
        {"name": "acme/idle", "type": "library", "autoload": {"psr-4": {"Acme\\Idle\\": ""}}, "install-path": "../acme/idle"}]}"#;
    let mut e = Engine::new(
        "dependencies",
        &[
            ("composer.json", r#"{"name": "a/b", "type": "project", "require": {"php": ">=8", "acme/log": "*", "acme/idle": "*"}, "autoload": {"psr-4": {"App\\": "src/"}}}"#),
            ("vendor/composer/installed.json", installed),
            ("vendor/acme/log/src/Log.php", "<?php\nnamespace Acme\\Log;\nclass Log {}\n"),
            ("vendor/acme/clock/Clock.php", "<?php\nnamespace Acme\\Clock;\nclass Clock {}\n"),
            ("vendor/acme/idle/Idle.php", "<?php\nnamespace Acme\\Idle;\nclass Idle {}\n"),
            ("src/Shop/Cart.php", "<?php\nnamespace App\\Shop;\nuse Acme\\Log\\Log;\nuse App\\Mail\\Mailer;\nuse App\\Money\\Price;\nclass Cart {\n    public function a(Mailer $m, Log $l): Price { return new Price(add(1)); }\n}\n"),
            ("src/Shop/helpers.php", "<?php\nfunction add(int $n): int { return strlen('a') + $n; }\n"),
            ("src/Mail/Mailer.php", "<?php\nnamespace App\\Mail;\nuse App\\Shop\\Cart;\nuse Acme\\Clock\\Clock;\nclass Mailer {\n    /** @param \\App\\Money\\Price $p */\n    public function b($p): ?Cart { new Clock(); new Cart(); return null; }\n}\n"),
            ("src/Money/Price.php", "<?php\nnamespace App\\Money;\nclass Price { public function __construct(public int $n) { add($n); } }\n"),
        ],
    );
    let root = e.root.display().to_string();
    let told = e.ask("semadex/task", json!({"task": "dependencies", "args": [], "cwd": root}));
    let data = &told["data"];
    let group = |name: &str| data["groups"].as_array().unwrap().iter().find(|g| g["name"] == name).unwrap_or_else(|| panic!("{name}: {told:#}"));
    assert_eq!(group("App\\Shop")["files"], 2, "{told:#}");
    assert_eq!(
        group("App\\Shop")["uses"],
        json!([{"name": "App\\Money", "count": 2, "first": "src/Shop/Cart.php:7"}, {"name": "App\\Mail", "count": 1, "first": "src/Shop/Cart.php:7"}]),
        "{told:#}"
    );
    assert_eq!(group("App\\Mail")["uses"], json!([{"name": "App\\Shop", "count": 2, "first": "src/Mail/Mailer.php:7"}]), "{told:#}");
    // The function lies beside `Cart`.
    let rarest: Vec<&Value> = data["cycles"].as_array().unwrap().iter().map(|c| &c["rarest"]).collect();
    assert_eq!(
        rarest,
        [
            &json!({"from": "App\\Money", "to": "App\\Shop", "places": ["src/Money/Price.php:3 add"]}),
            &json!({"from": "App\\Shop", "to": "App\\Mail", "places": ["src/Shop/Cart.php:7 App\\Mail\\Mailer"]})
        ],
        "{told:#}"
    );
    assert_eq!(data["composer"]["not_required"], json!([{"name": "acme/clock", "in_require_dev": false, "first": "src/Mail/Mailer.php:7", "uses": "Acme\\Clock\\Clock"}]), "{told:#}");
    assert_eq!(data["composer"]["not_named"], json!([{"name": "acme/idle", "tests_name_it": false}]), "{told:#}");
    for about in ["App\\Mail", "src/Mail"] {
        let told = e.ask("semadex/task", json!({"task": "dependencies", "args": [about], "cwd": root}));
        assert_eq!(told["data"]["used_by"], json!([{"name": "App\\Shop", "count": 1, "places": [{"at": "src/Shop/Cart.php:7", "name": "App\\Mail\\Mailer"}]}]), "{told:#}");
    }
    let told = e.try_ask("semadex/task", json!({"task": "dependencies", "args": ["App\\Nope"], "cwd": root})).unwrap_err();
    assert!(told.contains("no namespace, file or folder"), "{told}");
}

#[test]
fn the_name_that_was_meant_is_offered() {
    let code = "<?php
namespace App;
class Item { public int $price = 1; private int $secret = 1; }
class Cart {
    const MAX_ITEMS = 5;
    private static int $made = 0;
    public function total(): int { return 1; }
    public function run(array $items): void {
        array_colum($items, 'x');
        $this->totl();
        echo self::MAX_ITEM, self::$mad, $itmes;
        $i = new Itme();
        echo (new Item)->pric, (new Item)->secre;
        new \\DateTim();
        implode(seperator: ',', array: []);
        echo PHP_INT_MXA;
        nothing_like_it();
    }
}
";
    let mut e = Engine::new("meant", &[COMPOSER, ("src/Cart.php", code)]);
    e.open("src/Cart.php");
    let uri = e.uri("src/Cart.php");
    let found = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}));
    let mut all = Vec::new();
    for d in found["items"].as_array().unwrap().iter().filter(|d| d["code"].as_str().unwrap().starts_with("unknown_")) {
        let offered = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": d["range"], "context": {"diagnostics": [d], "only": ["quickfix"]}}));
        let first = offered.as_array().into_iter().flatten().next();
        let new = first.and_then(|a| a["edit"]["changes"][&uri][0]["newText"].as_str()).filter(|_| first.unwrap()["title"].as_str().unwrap().starts_with("Change to"));
        all.push(format!("{} {}", d["range"]["start"]["line"].as_u64().unwrap() + 1, new.unwrap_or("-")));
    }
    let want = [
        "9 array_column", "10 total", "11 MAX_ITEMS", "11 $made", "11 $items", "12 Item", "13 price", "13 -", "14 \\DateTime", "15 separator", "16 PHP_INT_MAX", "17 -",
    ];
    assert_eq!(all, want, "{found:#}");
    let told = lines(&found["items"], 1);
    assert!(told.contains(&"9: Function array_colum() not found, did you mean `array_column()`?".to_owned()), "{told:#?}");
}

#[test]
fn what_is_written_for_a_parent_fits_it() {
    let parent = "<?php
namespace App;
use App\\Deep\\Thing as Other;
class P {
    private const Q = 5;
    protected $code = 1;
    public function __construct(private self|null $a, \\Countable&\\Traversable $b, array $c = [Other::A]) {}
    protected function same(self $x, \\Throwable $t, int $q = self::Q): self|bool { return true; }
    public function &ref(array &$list): array { return $list; }
}
interface I { public function take(self $x, ?Other $o, array $z = [Other::A, \\PHP_INT_MAX]): static; }
";
    let child = "<?php
namespace App\\Deep;
use App\\{I, P};
class Thing extends P implements I {
    const A = 1;
}
class More extends P {
    protected $code = 2;
    private string $name;
    /** @var ?\\Countable */
    private $list = null;
}
";
    let mut e = Engine::new("fits", &[COMPOSER, ("src/P.php", parent), ("src/Deep/Thing.php", child)]);
    e.open("src/P.php");
    e.open("src/Deep/Thing.php");
    let mut take = |line: u32, title: &str| refactor(&mut e, "src/Deep/Thing.php", (line, 8), title, None).unwrap().join("\n");
    let same = take(3, "Override 'same'");
    assert!(same.contains("protected function same(P $x, \\Throwable $t, int $q = 5): P|bool"), "{same}");
    let by_ref = take(3, "Override 'ref'");
    assert!(by_ref.contains("public function &ref(array &$list): array"), "{by_ref}");
    let take_it = take(3, "Implement");
    assert!(take_it.contains("public function take(I $x, ?Thing $o, array $z = [Thing::A, \\PHP_INT_MAX]): static"), "{take_it}");
    let made = take(8, "Generate constructor");
    assert!(
        made.contains("__construct(P|null $a, \\Countable&\\Traversable $b, string $name, array $c = [Thing::A], ?\\Countable $list = null)") && made.contains("parent::__construct($a, $b, $c);"),
        "{made}"
    );
    // Property hooks came with PHP 8.4.
    assert!(!offers(&mut e, "src/Deep/Thing.php", (8, 24), (8, 24), "Generate get hook"));
}

#[test]
fn what_php_brings_can_be_asked_for_by_name() {
    let text = "<?php\nclass Bag implements Countable, JsonSerializable {\n    public function count(): int { return 1; }\n    public function jsonSerialize(): mixed { return []; }\n}\necho count(array_map(null, [new Bag()]));\n$day = new DateTimeImmutable();\n$day = $day->modify('+1 day');\nfunction all(): array { return array_map(null, [1]); }\n";
    let mut e = Engine::new("built_in", &[COMPOSER, ("src/a.php", text)]);
    e.open("src/a.php");
    e.check_all();
    let find = |e: &mut Engine, query: &str| {
        let all = e.ask("workspace/symbol", json!({"query": query}));
        all.as_array().unwrap().iter().find(|x| x["name"] == query).unwrap_or_else(|| panic!("{query} in {all:#}"))["location"].clone()
    };
    let at = |place: &Value| json!({"textDocument": {"uri": place["uri"]}, "position": place["range"]["start"]});
    for (name, said) in [("array_map", "callback"), ("Countable", "interface Countable"), ("PHP_EOL", "PHP_EOL"), ("DateTimeImmutable", "class DateTimeImmutable")] {
        let place = find(&mut e, name);
        e.send(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": place["uri"], "languageId": "php", "version": 1, "text": "<?php"}}}));
        let hover = e.ask("textDocument/hover", at(&place));
        assert!(hover["contents"]["value"].as_str().is_some_and(|t| t.contains(said)), "{name} at {place}: {hover:#}");
    }
    let place = find(&mut e, "DateTimeImmutable");
    let outline = e.ask("textDocument/documentSymbol", json!({"textDocument": {"uri": place["uri"]}}));
    let class = outline.as_array().unwrap().iter().find(|c| c["name"] == "DateTimeImmutable").unwrap();
    let modify = class["children"].as_array().unwrap().iter().find(|m| m["name"] == "modify").unwrap();
    let place = json!({"uri": place["uri"], "range": modify["selectionRange"]});
    let hover = e.ask("textDocument/hover", at(&place));
    assert!(hover["contents"]["value"].as_str().is_some_and(|t| t.contains("modify(")), "{hover:#}");

    let mut asked = at(&place);
    asked["context"] = json!({"includeDeclaration": true});
    let used = e.ask("textDocument/references", asked);
    let places = |v: &Value| v.as_array().unwrap().iter().map(|l| (l["uri"].as_str().unwrap().rsplit('/').next().unwrap().to_owned(), l["range"]["start"]["line"].as_u64().unwrap())).collect::<Vec<_>>();
    assert_eq!(places(&used), [("a.php".to_owned(), 7)], "{used:#}");
    // From its uses in the project.
    for (line, character, found) in [(5, 12, "array_map"), (6, 12, "DateTimeImmutable"), (7, 14, "modify"), (1, 22, "Countable")] {
        let there = e.ask("textDocument/definition", json!({"textDocument": {"uri": e.uri("src/a.php")}, "position": {"line": line, "character": character}}))[0].clone();
        let file = there["uri"]
            .as_str()
            .unwrap_or_else(|| panic!("{found}: {there:#}"))
            .parse::<tower_lsp_server::gen_lsp_types::Uri>()
            .unwrap()
            .to_file_path()
            .unwrap();
        let text = std::fs::read_to_string(file).unwrap();
        let start = &there["range"]["start"];
        let rest = &text.lines().nth(start["line"].as_u64().unwrap() as usize).unwrap()[start["character"].as_u64().unwrap() as usize..];
        assert!(rest.starts_with(found), "{found}: {rest}");
    }
    let of_function = find(&mut e, "array_map");
    let item = e.ask("textDocument/prepareCallHierarchy", at(&of_function))[0].clone();
    assert_eq!(item["name"], "array_map");
    let callers = e.ask("callHierarchy/incomingCalls", json!({"item": item}));
    assert!(callers.as_array().unwrap().iter().any(|c| c["from"]["name"] == "all"), "{callers:#}");
    let place = find(&mut e, "JsonSerializable");
    assert_eq!(places(&e.ask("textDocument/implementation", at(&place))), [("a.php".to_owned(), 1)]);
    let item = e.ask("textDocument/prepareTypeHierarchy", at(&place))[0].clone();
    assert_eq!(item["uri"], place["uri"]);
    let below = e.ask("typeHierarchy/subtypes", json!({"item": item}));
    assert!(names(&below).contains(&"Bag"), "{below:#}");
    let told = e.try_ask("textDocument/rename", json!({"textDocument": {"uri": place["uri"]}, "position": place["range"]["start"], "newName": "Other"})).unwrap_err();
    assert!(told.contains("a part of PHP"), "{told}");
    assert!(e.errors("src/a.php").is_empty());
}

#[test]
fn what_the_project_does_not_declare_keeps_its_name() {
    let code = r#"<?php
interface Shown { public function show(): string; }
class Magic { public function __call($n, $a) { return $n; } }
function own(Magic $m, $any): string { return strtoupper('a') . PHP_EOL . $m->ghost() . $any->show(); }
echo (new ArrayObject([]))->count(), \Gone\f(), Gone::X;
echo (new class implements Shown { public function show(): string { return 'a'; } })->SHOW();
$all = 0; $by = 2;
$add = function (int $i) use (&$all, $by) { $all += $i * $by; $by = 1; };
$add(3); echo $all, (fn() => $by)();
"#;
    let mut e = Engine::new("notown", &[COMPOSER, ("src/a.php", code)]);
    e.open("src/a.php");
    let uri = e.uri("src/a.php");
    let mut rename = |line: usize, word: &str, to: &str| {
        let at = code.lines().nth(line).unwrap().find(word).unwrap() + 1;
        let place = json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": at}, "newName": to});
        let given = e.try_ask("textDocument/rename", place);
        given.map_or_else(|why| why, |edits| edits.to_string().matches("newText").count().to_string())
    };
    for (line, word, why) in [
        (3, "strtoupper", "PHP has it built in"),
        (3, "PHP_EOL", "PHP has it built in"),
        (3, "ghost", "was not renamed"),
        (4, "ArrayObject", "PHP has it built in"),
        (4, "count", "PHP has it built in"),
        (4, "f()", "not declared in this project"),
        (4, "X", "was not renamed"),
    ] {
        let told = rename(line, word, "zz");
        assert!(told.contains(why), "{word}: {told}");
    }
    // A closure's variable is the one outside, wherever the rename starts.
    let last = |line: usize, word: &str| code.lines().nth(line).unwrap()[..].find(word).unwrap();
    assert!(last(7, "$by") > 0);
    for (line, word, count) in [(6, "$all", "4"), (7, "$all", "4"), (6, "$by", "5"), (7, "$by;", "5"), (7, "$by)", "5"), (8, "$by", "5")] {
        assert_eq!(rename(line, word, "$new"), count, "{line} {word}");
    }
    assert_eq!(rename(1, "show", "zz"), "3", "the call in other letters too");
    e.ask("textDocument/hover", json!({"textDocument": {"uri": uri}, "position": {"line": 1, "character": 42}}));
    let notes = e.notes.join("\n");
    assert!(notes.contains("may be uses of `show` too") && notes.contains("src/a.php:4"), "{notes}");
}

#[test]
fn a_rename_of_what_overrides_starts_at_the_top() {
    let code = r#"<?php
class A { const K = 1; public $p = 1; public static $s = 1; function m() { return static::K . static::$s . $this->p; } }
class B extends A { const K = 2; public $p = 2; public static $s = 2; function m() { return parent::m() . self::K . $this->p; } }
class C extends A { const K = 3; public $p = 3; public static $s = 3; function m() { return 5; } }
function f(A $a, B $b, C $c) { return $a->m() . $b->m() . $c->m() . $a->p . $b->p . B::K . C::K . B::$s; }
class E extends Exception { protected $message = 'x'; }
function tag($x) { return compact('x'); }
echo array_map('tag', [1]), tag(2), 'tag';
function g($l) { extract($l); return $found; }
"#;
    let mut e = Engine::new("toprename", &[COMPOSER, ("src/a.php", code)]);
    e.open("src/a.php");
    let uri = e.uri("src/a.php");
    let mut rename = |line: usize, word: &str, to: &str| {
        let at = code.lines().nth(line).unwrap().find(word).unwrap() + word.len() - 1;
        let place = json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": at}, "newName": to});
        e.try_ask("textDocument/rename", place).map(|edits| edits.to_string().matches("newText").count())
    };
    for (word, count) in [("const K", 7), ("public $p", 7), ("static $s", 5), ("function m", 7)] {
        let to = if word.contains('$') { "$zz" } else { "zz" };
        assert_eq!([1, 2, 3].map(|line| rename(line, word, to)), [Ok(count), Ok(count), Ok(count)], "{word}");
    }
    assert!(rename(5, "$message", "$zz").unwrap_err().contains("overrides `Exception::$message`"));
    assert!(rename(8, "$found", "$zz").unwrap_err().contains("`extract()` on line 9"));
    assert_eq!(rename(6, "$x", "$zz"), Ok(2));
    assert_eq!(rename(6, "function tag", "zz"), Ok(3));
    // Notes are independent LSP messages. Read another response before checking them.
    e.ask("textDocument/hover", json!({"textDocument": {"uri": uri}, "position": {"line": 6, "character": 9}}));
    let notes = e.notes.join("\n");
    for told in ["it overrides `A::K`", "`compact()` on line 7 now makes an array with another key", "`tag` also stands in strings, which were not changed and may mean it: src/a.php:8"] {
        assert!(notes.contains(told), "{told}: {notes}");
    }
}

#[test]
fn a_namespace_moves_its_folder_and_composer_json() {
    let price = "<?php\nnamespace Shop\\Model;\ninterface Priced { const FREE = 0; }\n";
    let book = "<?php
namespace Shop\\Model;
class Book implements Priced {
    public function __construct(private int $price = self::FREE) {}
    public static function free(): static { return new static(); }
    public function kind(Kind $k): string { return $k->name . $this->price; }
    public function price(): int { return $this->price; }
}
enum Kind { case Paper; }
class Note extends Book { public function a(): int { return $this->price() + self::FREE; } }
";
    let mut e = Engine::new("spaces", &[
        ("composer.json", r#"{"autoload": {"psr-4": {"Shop\\": "src/"}}, "scripts": {"x": "Shop\\Model\\Book::free"}}"#),
        ("src/Model/Priced.php", price),
        ("src/Model/Book.php", book),
        ("main.php", "<?php\nuse Shop\\Model\\Book;\n$log = [];\n$one = Book::free();\necho count($log);\nfunction f() { global $log; $log[] = 1; }\n"),
    ]);
    let file = e.uri("src/Model/Book.php");
    e.open("src/Model/Book.php");
    let at = |line: usize, word: &str| json!({"line": line, "character": book.lines().nth(line).unwrap().find(word).unwrap()});
    // `self::FREE` is the constant of the interface, not the method `free()`.
    let declared = e.ask("textDocument/definition", json!({"textDocument": {"uri": file}, "position": at(3, "FREE")}));
    assert!(declared.to_string().contains("Priced.php"), "{declared}");
    let mut rename = |place: Value, to: &str| {
        let edit = e.ask("textDocument/rename", json!({"textDocument": {"uri": file}, "position": place, "newName": to}));
        if let Some(steps) = edit["documentChanges"].as_array() {
            steps.clone()
        } else {
            edit["changes"].as_object().into_iter().flatten().map(|(uri, edits)| {
                json!({"textDocument": {"uri": uri}, "edits": edits})
            }).collect()
        }
    };
    let steps = rename(at(1, "Model"), "Item");
    assert_eq!(steps.last().unwrap()["kind"], "rename", "{steps:?}");
    assert!(steps[..steps.len() - 1].iter().all(|s| s["edits"].is_array() && !s.to_string().contains("src/Item")), "{steps:?}");
    let steps = rename(at(1, "Shop"), "Store");
    let composer = steps.iter().find(|s| s.to_string().contains("composer.json")).expect("composer.json changes");
    assert_eq!(composer["edits"].as_array().unwrap().len(), 2, "{composer}");
    rename(at(8, "Paper"), "Print");
    e.ask("textDocument/hover", json!({"textDocument": {"uri": file}, "position": at(8, "Paper")}));
    let notes = e.notes.join("\n");
    assert!(notes.contains("run `composer dump-autoload`") && notes.contains("read here: src/Model/Book.php:6"), "{notes}");
    // A function takes this one by `global`, so its value can't stand in its place.
    e.open("main.php");
    let (at, uri) = (json!({"line": 2, "character": 0}), e.uri("main.php"));
    let offered = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": {"start": at, "end": at}, "context": {"diagnostics": []}}));
    assert!(!offered.to_string().contains("Inline variable"), "{offered}");
}

#[test]
fn refactorings_respect_private_properties_readonly_classes_and_function_imports() {
    let source = r#"<?php
namespace Shop;
class Book { private int $price = 1; public function price(): int { return $this->price; } }
readonly class Item { public function count(): int { $total = 1; return $total; } }
function a() { return 1; }
function b() { return 2; }
class Visible { public function run(): int { return 1; } }
"#;
    let calls = r#"<?php
namespace App;
use function Shop\{a, b};
function total(\Shop\Book $book, $unknown) { return $book->price() + $unknown->run(); }
a();
\Shop\a();
\Shop\b();
"#;
    let mut e = Engine::new("safe_refactors", &[COMPOSER, ("src/Shop.php", source), ("src/Calls.php", calls)]);
    e.open("src/Shop.php");
    e.open("src/Calls.php");
    let place = |text: &str, line: u32, name: &str| (line, text.lines().nth(line as usize).unwrap().find(name).unwrap() as u32);
    let at = place(calls, 3, "price()");
    assert!(!offers(&mut e, "src/Calls.php", at, at, "Inline call"));
    let at = place(source, 3, "$total");
    assert!(!offers(&mut e, "src/Shop.php", at, at, "Convert $total"));
    let at = place(calls, 4, "a()");
    assert!(!offers(&mut e, "src/Calls.php", at, at, "Create function"));
    let at = place(calls, 5, "a()");
    let single = refactor(&mut e, "src/Calls.php", at, "Import function", None).unwrap();
    assert_eq!(single, ["Calls.php:6: a"]);
    let all = refactor(&mut e, "src/Calls.php", at, "Import all qualified", None).unwrap();
    assert!(all.iter().any(|e| e == "Calls.php:6: a") && all.iter().any(|e| e == "Calls.php:7: b")
        && all.iter().all(|e| !e.contains("use function")), "{all:?}");
    let at = place(source, 6, "run()");
    for title in ["Make protected", "Make private"] {
        let told = refactor(&mut e, "src/Shop.php", at, title, None).unwrap_err();
        assert!(told.contains("src/Calls.php:4"), "{told}");
    }
}

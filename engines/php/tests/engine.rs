//! Talks to the built engine the way the core does.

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
        let mut e = Engine { child, to, from, root, next: 0 };
        let uri = e.uri("");
        e.ask("initialize", json!({"processId": null, "rootUri": uri, "workspaceFolders": [{"uri": uri, "name": "x"}],
            "capabilities": {"window": {"workDoneProgress": true}, "textDocument": {"diagnostic": {},
                "codeAction": {"codeActionLiteralSupport": {"codeActionKind": {"valueSet": []}}, "dataSupport": true, "resolveSupport": {"properties": ["edit"]}}, "documentSymbol": {"hierarchicalDocumentSymbolSupport": true}}}}));
        e.send(json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}));
        e
    }

    fn uri(&self, path: &str) -> String {
        format!("file://{}", self.root.join(path).display()).trim_end_matches('/').to_owned()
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
        self.send(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": uri, "languageId": "php", "version": 1, "text": text}}}));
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
const REFUSED: [&str; 27] = [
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
];

#[test]
fn what_php_refuses_is_an_error() {
    let files: Vec<(String, String)> = REFUSED.iter().enumerate().map(|(i, code)| (format!("src/c{i:02}.php"), format!("<?php\nnamespace N{i};\nuse Countable;\n{code}\n"))).collect();
    let mut all: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    all.push(COMPOSER);
    let mut e = Engine::new("refused", &all);
    let missed: Vec<_> = e.check_all().into_iter().filter(|(_, errors)| errors.is_empty()).map(|(p, _)| REFUSED[p[5..7].parse::<usize>().unwrap()]).collect();
    assert!(missed.is_empty(), "{missed:#?}");
    assert_eq!(e.check_all().len(), REFUSED.len());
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
    let uri = e.uri(path);
    let at = json!({"line": at.0, "character": at.1});
    let offered = e.ask("textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": {"start": at, "end": at}, "context": {"diagnostics": []}}));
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

//! Finds the code that a stack trace speaks of. The trace is only text, from any language and often
//! from another machine, so paths are matched by their end with the files of the project.

use crate::error::{Error, Result};
use crate::session;
use crate::text;
use crate::workspace::Workspace;
use regex_lite::{Captures, Regex};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Frames by language. The first that matches a line counts.
const FRAMES: &[&str] = &[
    // Java and Kotlin: at app//com.acme.Cart$Line.total(Cart.java:12)
    r"^\s*(?:at\s+)?(?:[\w.@\-]*/)*(?P<class>[\w$.]+)\.(?P<name>[\w$<>\-]+)\((?P<file>[\w$\-]+\.\w+):(?P<line>\d+)\)",
    r"^\s*at\s+(?:[\w.@\-]*/)*(?P<class>[\w$.]+)\.(?P<name>[\w$<>\-]+)\((?:Native Method|Unknown Source|[\w$\-]+\.\w+)\)",
    // Python: File "app/cart.py", line 12, in total
    r#"^[\s|]*File "(?P<file>[^"]+)", line (?P<line>\d+)(?:, in (?P<name>.+))?"#,
    // PHP: #0 /app/src/Cart.php(12): Cart->total()
    r"^\s*#\d+ (?P<file>.+?)\((?P<line>\d+)\): (?P<name>[^(]+)",
    r"^\s*#\d+ \[internal function\]",
    // JavaScript: at async Cart.total (file:///app/cart.js:12:5), at /app/cart.js:12:5, and Rust: at ./src/cart.rs:12:5
    r"^\s*at (?:async )?(?P<name>.+?) \((?P<file>.+?):(?P<line>\d+):(?P<col>\d+)\)",
    r"^\s*at (?:async )?(?P<file>.+?):(?P<line>\d+)(?::(?P<col>\d+))?\s*$",
    // C#: at Acme.Cart.Total() in /app/Cart.cs:line 12
    r"^\s*at (?P<name>.+?)\(.*\) in (?P<file>.+?):line (?P<line>\d+)",
    // Firefox and Safari: total@http://localhost/src/cart.js:12:5
    r"^(?P<name>[^\s@]*)@(?P<file>\S+?):(?P<line>\d+):(?P<col>\d+)$",
    // Go: the function is on the line before
    r"^\s+(?P<file>\S.*\.(?:go|s)):(?P<line>\d+)(?: \+0x[0-9a-f]+)?$",
];

/// Any other place in a line, such as `panicked at src/cart.rs:12:5` or `in /app/Cart.php on line 12`.
const ELSEWHERE: &str = r#"(?P<file>(?:[A-Za-z]:)?[^\s:()'"`<>\[\]]+\.\w+)(?::|\(| on line )(?P<line>\d+)(?:[:,](?P<col>\d+))?"#;
/// The function that Go and Rust print above the place.
const ABOVE: &str = r"^(?:\s*\d+:\s+(?:0x[0-9a-f]+ - )?(?P<rust>\S.*)|(?:created by )?(?P<go>[\w./\-~]+\.[^\s]+?)(?:\([^()]*\))?(?: in goroutine \d+)?)$";

/// Folders that only hold code of others.
pub const LIBRARIES: &[&str] = &["node_modules", "site-packages", "dist-packages", "vendor", ".cargo", "rustc", "rustlib", ".pub-cache"];

struct Frame {
    file: String,
    class: Option<String>,
    name: Option<String>,
    line: usize,
    col: Option<usize>,
}

/// What one line of a trace holds: places, and whether it is a frame at all.
struct Reader {
    frames: Vec<Regex>,
    elsewhere: Regex,
    above: Regex,
}

impl Reader {
    fn new() -> Reader {
        let made = |r: &&str| Regex::new(r).expect("a fixed pattern");
        Reader { frames: FRAMES.iter().map(made).collect(), elsewhere: made(&ELSEWHERE), above: made(&ABOVE) }
    }

    /// Whether a line is a frame, and the places it names. `before` is the line above it.
    fn read(&self, line: &str, before: &str) -> (bool, Vec<Frame>) {
        for r in &self.frames {
            let Some(c) = r.captures(line) else { continue };
            let Some(mut f) = frame(&c) else { return (true, Vec::new()) };
            if f.name.is_none() {
                f.name = self.above.captures(before).and_then(|c| c.name("rust").or(c.name("go"))).map(|m| m.as_str().to_owned());
            }
            return (true, vec![f]);
        }
        (false, self.elsewhere.captures_iter(line).filter_map(|c| frame(&c)).collect())
    }
}

fn frame(c: &Captures) -> Option<Frame> {
    let get = |k: &str| c.name(k).map(|m| m.as_str().trim().to_owned()).filter(|s| !s.is_empty());
    let (class, name) = (get("class"), get("name"));
    let short = class.as_deref().map(|c| c.rsplit('.').next().unwrap_or(c));
    let name = match (short, name) {
        (Some(c), Some(n)) => Some(format!("{c}.{n}")),
        (_, n) => n,
    };
    Some(Frame { file: get("file")?, line: get("line")?.parse().ok()?, col: get("col").and_then(|c| c.parse().ok()), class, name })
}

/// `file:///app/a.ts?t=1`, `http://localhost:3000/src/a.ts` and `webpack://shop/./src/a.ts` as paths.
fn plain(file: &str) -> String {
    if let Some(p) = text::path_of(file) {
        return crate::platform::slash(&p);
    }
    let file = match file.split_once("://") {
        Some((_, rest)) => rest.split_once('/').map_or("", |(_, path)| path).split('?').next().unwrap_or(""),
        None => file,
    };
    file.replace('\\', "/")
}

fn parts(path: &str) -> Vec<&str> {
    path.split('/').filter(|p| !p.is_empty() && *p != ".").collect()
}

fn of_library(path: &str) -> bool {
    let parts = parts(path);
    let python = |w: &[&str]| w[0] == "lib" && w[1].starts_with("python");
    parts.iter().any(|p| LIBRARIES.contains(p) || p.contains("@v") || p.starts_with('<')) || path.starts_with("node:") || path.starts_with("/usr/") || parts.windows(2).any(python)
}

struct Finder<'a> {
    ws: &'a Workspace,
    cwd: &'a Path,
    files: Vec<PathBuf>,
    texts: HashMap<PathBuf, Option<String>>,
    maps: HashMap<PathBuf, Option<Map>>,
}

impl Finder<'_> {
    fn text(&mut self, p: &Path) -> Option<&str> {
        self.texts.entry(p.to_owned()).or_insert_with(|| session::read(p).ok()).as_deref()
    }

    /// The files a frame may mean. Several only when nothing tells them apart.
    fn files_of(&mut self, f: &Frame) -> Vec<PathBuf> {
        if let Some(class) = &f.class {
            let package = class.rsplit_once('.').map_or("", |(p, _)| p);
            let same: Vec<PathBuf> = self.files.iter().filter(|p| p.file_name().is_some_and(|n| *n == *f.file)).cloned().collect();
            return same.into_iter().filter(|p| self.text(p).is_some_and(|t| package_of(t) == package)).collect();
        }
        let given = plain(&f.file);
        if given.is_empty() || of_library(&given) {
            return Vec::new();
        }
        let direct = [Path::new(&given).to_owned(), self.cwd.join(&given), self.ws.root.join(&given)];
        let direct = direct.iter().filter_map(|p| crate::platform::canonical(p).ok()).find(|p| p.is_file() && p.starts_with(&self.ws.root));
        if let Some(p) = direct {
            let ours = !of_library(&self.ws.shown(&p)) && (self.files.contains(&p) || self.map(&p).is_some());
            return if ours { vec![p] } else { Vec::new() };
        }
        // Go trims paths to begin with the name of the module.
        let modules: Vec<PathBuf> = self.files.iter().filter(|p| given.ends_with(".go") && p.ends_with("go.mod")).cloned().collect();
        let trimmed = modules.iter().find_map(|m| {
            let module = self.text(m)?.lines().find_map(|l| l.strip_prefix("module "))?.trim().to_owned();
            Some(m.with_file_name(given.strip_prefix(&module)?.strip_prefix('/')?)).filter(|p| p.is_file())
        });
        if let Some(p) = trimmed {
            return vec![p];
        }
        // Built files are not among those of the project, but may lead there.
        let given = parts(&given);
        let built = (0..given.len()).map(|i| self.ws.root.join(given[i..].join("/"))).find(|p| p.is_file());
        if let Some(p) = built.filter(|p| !self.files.contains(p))
            && self.map(&p).is_some()
        {
            return vec![p];
        }
        // `/app/src/a.py` in a container, `github.com/acme/shop/main.go` from a trimmed build.
        let whole = crate::platform::is_absolute_any(&f.file) || f.file.contains("://") || given[0].contains('.');
        let mut best = (0, Vec::new());
        for p in &self.files {
            let shown = self.ws.shown(p);
            let own = parts(&shown);
            let n = own.iter().rev().zip(given.iter().rev()).take_while(|(a, b)| a == b).count();
            let enough = n == given.len() || n >= 2 || (n == own.len() && whole);
            if enough && n > best.0 {
                best = (n, vec![p.clone()]);
            } else if enough && n == best.0 {
                best.1.push(p.clone());
            }
        }
        best.1
    }

    /// The source map of a built JavaScript file.
    fn map(&mut self, p: &Path) -> Option<&Map> {
        if !self.maps.contains_key(p) {
            let js = p.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e, "js" | "mjs" | "cjs"));
            let read = || Map::read(&PathBuf::from(format!("{}.map", p.display())));
            self.maps.insert(p.to_owned(), js.then(read).flatten());
        }
        self.maps[p].as_ref()
    }
}

fn package_of(text: &str) -> String {
    let line = text.lines().find_map(|l| l.trim_start().strip_prefix("package "));
    let name = line.map_or("", |l| l.split([';', '/']).next().unwrap_or(""));
    name.chars().filter(|c| !c.is_whitespace() && *c != '`').collect()
}

pub fn find(ws: &Workspace, trace: &str, cwd: &Path, limit: usize) -> Result<Value> {
    let reader = Reader::new();
    let mut finder = Finder { ws, cwd, files: session::walk(&ws.root, |_| true), texts: HashMap::new(), maps: HashMap::new() };
    let mut items: Vec<Value> = Vec::new();
    let (mut others, mut before) = (0, "");
    for line in trace.lines() {
        let (is_frame, frames) = reader.read(line, before);
        before = line;
        let mut ours = false;
        for f in frames {
            let mut found = finder.files_of(&f).into_iter();
            let Some(mut path) = found.next() else { continue };
            ours = true;
            let (mut line, mut col) = (f.line, f.col);
            let source = finder.map(&path).and_then(|m| m.source(line, col.unwrap_or(1)));
            if let Some((p, l, c)) = source {
                (path, line, col) = (p, l, col.map(|_| c));
            }
            let code = finder.text(&path).and_then(|t| text::line(t, line.saturating_sub(1))).map(|l| l.trim().to_owned());
            let mut item = json!({"path": ws.shown(&path), "line": line});
            // The headline names the place of the first frame, and a recursion one place many times.
            let known = items.iter_mut().find(|i| i["path"] == item["path"] && i["line"] == item["line"]);
            let new = known.is_none();
            let to = known.unwrap_or(&mut item);
            if let Some(c) = col.filter(|_| to.get("col").is_none()) {
                to["col"] = json!(c);
            }
            if let Some(n) = f.name.filter(|_| to.get("function").is_none()) {
                to["function"] = json!(n);
            }
            if !new {
                continue;
            }
            match code {
                Some(c) => item["text"] = json!(c),
                // Kotlin gives inlined code lines of its own; otherwise the file is not the one that ran.
                None => item["missing"] = json!(true),
            }
            let also: Vec<String> = found.map(|p| ws.shown(&p)).collect();
            if !also.is_empty() {
                item["or"] = json!(also);
            }
            items.push(item);
        }
        others += usize::from(is_frame && !ours);
    }
    if items.is_empty() {
        let why = if others > 0 { format!("this trace has no call in code of this project, only {others} elsewhere") } else { "no place in this text is in a file of this project".into() };
        return Err(Error::not_found(why));
    }
    let total = items.len();
    items.truncate(limit);
    Ok(json!({"items": items, "total": total, "others": others}))
}

/// A source map: for each line of the built file, where its parts come from.
struct Map {
    sources: Vec<PathBuf>,
    /// Column, source, line and column there, all from 0.
    lines: Vec<Vec<[i64; 4]>>,
}

impl Map {
    fn read(p: &Path) -> Option<Map> {
        let v: Value = serde_json::from_str(&session::read(p).ok()?).ok()?;
        let base = p.parent()?.join(v["sourceRoot"].as_str().unwrap_or(""));
        let source = |s: &Value| crate::platform::canonical(&base.join(plain(s.as_str().unwrap_or("")))).unwrap_or_default();
        let sources = v["sources"].as_array()?.iter().map(source).collect();
        let mut at = [0; 4];
        let mut lines = Vec::new();
        for line in v["mappings"].as_str()?.split(';') {
            at[0] = 0;
            let mut own = Vec::new();
            for segment in line.split(',').filter(|s| !s.is_empty()) {
                let by = numbers(segment)?;
                at.iter_mut().zip(&by).for_each(|(a, b)| *a += b);
                if by.len() >= 4 {
                    own.push(at);
                }
            }
            lines.push(own);
        }
        Some(Map { sources, lines })
    }

    /// Line and column count from 1, here and in the answer.
    fn source(&self, line: usize, col: usize) -> Option<(PathBuf, usize, usize)> {
        let own = self.lines.get(line.checked_sub(1)?)?;
        let [_, source, l, c] = own.iter().rev().find(|s| s[0] < col as i64).or(own.first())?;
        let path = self.sources.get(usize::try_from(*source).ok()?).filter(|p| p.is_file())?;
        Some((path.clone(), usize::try_from(*l).ok()? + 1, usize::try_from(*c).ok()? + 1))
    }
}

/// The numbers of a segment: base 64, five bits at a time, the lowest bit is the sign.
fn numbers(segment: &str) -> Option<Vec<i64>> {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut out, mut n, mut shift) = (Vec::new(), 0i64, 0);
    for b in segment.bytes() {
        let d = DIGITS.iter().position(|x| *x == b)? as i64;
        n |= (d & 31).checked_shl(shift).filter(|_| shift < 60)?;
        shift += 5;
        if d & 32 == 0 {
            out.push(if n & 1 == 1 { -(n >> 1) } else { n >> 1 });
            (n, shift) = (0, 0);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `path:line function` of each place found; `+N` for calls elsewhere.
    fn found(files: &[(&str, &str)], trace: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonical(dir.path()).unwrap();
        for (name, text) in files {
            let p = root.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let ws = Workspace::new(root.clone(), None);
        let v = match find(&ws, trace, &root, 50) {
            Ok(v) => v,
            Err(e) => return vec![e.message],
        };
        let mut out: Vec<String> = v["items"].as_array().unwrap().iter().map(|i| format!("{}:{} {}", i["path"].as_str().unwrap(), i["line"], i["function"].as_str().unwrap_or("-"))).collect();
        if v["others"] != json!(0) {
            out.push(format!("+{}", v["others"]));
        }
        out
    }

    #[test]
    fn java_and_kotlin_go_by_package() {
        let files = [("a/src/Cart.java", "package com.acme;\nclass Cart {}"), ("b/src/Cart.java", "package com.other;\n"), ("k/Pay.kt", "@file:JvmName(\"P\")\n\npackage com.acme.pay\n")];
        let trace = "Exception in thread \"main\" java.lang.IllegalStateException: no\n\tat com.acme.Cart$Line.total(Cart.java:2)\n\tat java.base/java.util.ArrayList.forEach(ArrayList.java:1596)\n\tat app//com.acme.pay.PayKt.pay$default(Pay.kt:3)\n\tat java.base/jdk.internal.Foo.invoke0(Native Method)\nCaused by: java.io.IOException\n\tat com.acme.Cart.<init>(Cart.java:1)\n\t... 12 more\n";
        assert_eq!(found(&files, trace), ["a/src/Cart.java:2 Cart$Line.total", "k/Pay.kt:3 PayKt.pay$default", "a/src/Cart.java:1 Cart.<init>", "+2"]);
    }

    #[test]
    fn python_and_php_from_a_container() {
        let files = [("shop/cart.py", "a\nb\n"), ("main.py", "x\n"), ("src/Cart.php", "<?php\n\n")];
        let trace = "Traceback (most recent call last):\n  File \"/app/main.py\", line 1, in <module>\n    x\n  File \"/usr/lib/python3.12/json/main.py\", line 9, in loads\n  File \"/app/shop/cart.py\", line 2, in total\nKeyError: 'a'\n";
        assert_eq!(found(&files, trace), ["main.py:1 <module>", "shop/cart.py:2 total", "+1"]);
        let trace = "PHP Fatal error:  Uncaught Exception: no in /var/www/src/Cart.php:2\nStack trace:\n#0 /var/www/vendor/acme/x/src/Cart.php(9): Acme\\X->run()\n#1 /var/www/src/Cart.php(1): Shop\\Cart->total(5)\n#2 {main}\n  thrown in /var/www/src/Cart.php on line 2\n";
        assert_eq!(found(&files, trace), ["src/Cart.php:2 -", "src/Cart.php:1 Shop\\Cart->total", "+1"]);
    }

    #[test]
    fn go_and_rust_name_the_function_above() {
        let files = [("main.go", "a\n"), ("pkg/cart/cart.go", "a\nb\n"), ("src/main.rs", "a\nb\n")];
        let trace = "panic: no\n\ngoroutine 1 [running]:\ngithub.com/acme/shop/pkg/cart.(*Cart).Total(0x0, {0x1, 0x2})\n\t/ci/shop/pkg/cart/cart.go:2 +0x1d\nmain.main()\n\tgithub.com/acme/shop/main.go:1 +0x25\nruntime.main()\n\t/usr/local/go/src/runtime/proc.go:283 +0x28b\n";
        assert_eq!(found(&files, trace), ["pkg/cart/cart.go:2 github.com/acme/shop/pkg/cart.(*Cart).Total", "main.go:1 main.main", "+1"]);
        let trace = "thread 'main' panicked at src/main.rs:2:5:\nno\nstack backtrace:\n   0: std::panicking::begin_panic\n             at /rustc/90b35a/library/std/src/panicking.rs:697:5\n   1: shop::main\n             at ./src/main.rs:2:5\n";
        assert_eq!(found(&files, trace), ["src/main.rs:2 shop::main", "+1"]);
        assert_eq!(found(&[("go.mod", "module shop\n"), ("main.go", "a\n")], "main.main()\n\tshop/main.go:1 +0x25\n\tio/main.go:1 +0x25\n"), ["main.go:1 main.main", "+1"]);
    }

    #[test]
    fn javascript_goes_through_its_source_map() {
        let map = r#"{"version":3,"sources":["../src/cart.ts"],"mappings":"AAAA;AACA,IAAI"}"#;
        let files = [("src/cart.ts", "a\n    b\n"), (".gitignore", "dist\n"), ("dist/cart.js", "a\nb\n"), ("dist/cart.js.map", map), ("web/a.js", "x\n"), ("node_modules/x/a.js", "x\n")];
        let trace = "/srv/dist/cart.js:2\n    throw new Error()\n    ^\n\nError: no\n    at Cart.total (/srv/dist/cart.js:2:7)\n    at async file:///srv/web/a.js:1:1\n    at x (/srv/node_modules/x/a.js:1:1)\n    at node:internal/main/run_main:12:5\n";
        assert_eq!(found(&files, trace), ["src/cart.ts:2 Cart.total", "web/a.js:1 -", "+2"]);
        assert_eq!(found(&files, "total@http://localhost:3000/web/a.js?t=1:1:4\n"), ["web/a.js:1 total"]);
    }

    #[test]
    fn a_trace_from_elsewhere_finds_nothing() {
        assert_eq!(found(&[("a.py", "")], "  File \"/usr/lib/python3/a.py\", line 1, in f\n"), ["this trace has no call in code of this project, only 1 elsewhere"]);
        assert_eq!(found(&[("a.py", "")], "it broke"), ["no place in this text is in a file of this project"]);
    }
}

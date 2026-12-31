//! `run profile`: where a program spends its time, measured by Xdebug.

use crate::process::{Scratch, finish};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// The core waits ten minutes.
const LIMIT: Duration = Duration::from_secs(580);
const PRINTED: usize = 20;
/// Xdebug counts in units of 10 ns.
const PER_MS: f64 = 100_000.0;

#[derive(Default)]
struct Function {
    name: String,
    file: String,
    /// Where its body starts, or for one of PHP's own nothing.
    line: u32,
    calls: u64,
    own: u64,
    /// With what it calls, calls of itself aside.
    all: u64,
    /// The time of its calls, by the line they are on.
    lines: HashMap<u32, u64>,
}

#[derive(Default)]
struct Profile {
    functions: Vec<Function>,
    known: HashMap<(String, String), usize>,
    total: u64,
}

impl Profile {
    fn function(&mut self, file: &str, name: &str) -> usize {
        let key = (file.to_owned(), name.to_owned());
        *self.known.entry(key).or_insert_with(|| {
            self.functions.push(Function { name: name.to_owned(), file: file.to_owned(), ..Function::default() });
            self.functions.len() - 1
        })
    }

    /// Adds one file of Xdebug's: a block for each call of a function, its own time first and then
    /// its calls. Names are written once and have a number after that.
    fn add(&mut self, from: impl BufRead) -> std::io::Result<()> {
        let mut names: [HashMap<String, String>; 2] = Default::default();
        let mut name = |which: usize, text: &str| -> String {
            let (number, rest) = text.split_once(' ').unwrap_or((text, ""));
            if rest.is_empty() {
                return names[which].get(number).cloned().unwrap_or_else(|| text.to_owned());
            }
            names[which].insert(number.to_owned(), rest.to_owned());
            rest.to_owned()
        };
        let (mut file, mut called_file) = (String::new(), String::new());
        let mut here: Option<usize> = None;
        // The function that the next cost is a call of.
        let mut callee: Option<usize> = None;
        for bytes in from.split(b'\n') {
            let bytes = bytes?;
            let raw = String::from_utf8_lossy(&bytes);
            let line = raw.trim_end_matches('\r');
            if let Some(f) = line.strip_prefix("fl=") {
                file = name(0, f);
                called_file.clone_from(&file);
            } else if let Some(f) = line.strip_prefix("fn=") {
                let f = name(1, f);
                let at = self.function(&file, &f);
                self.functions[at].calls += 1;
                (here, callee) = (Some(at), None);
            } else if let Some(f) = line.strip_prefix("cfl=").or(line.strip_prefix("cfi=")) {
                called_file = name(0, f);
            } else if let Some(f) = line.strip_prefix("cfn=") {
                let f = name(1, f);
                callee = Some(self.function(&called_file, &f));
            } else if line.starts_with(|c: char| c.is_ascii_digit()) {
                let mut numbers = line.split(' ').map(|n| n.parse::<u64>().unwrap_or(0));
                let (at, time) = (numbers.next().unwrap_or(0) as u32, numbers.next().unwrap_or(0));
                let Some(here) = here else { continue };
                let f = &mut self.functions[here];
                match callee.take() {
                    Some(called) => {
                        if called != here {
                            f.all += time;
                        }
                        *f.lines.entry(at).or_default() += time;
                    }
                    None => {
                        f.own += time;
                        f.all += time;
                        f.line = at;
                        self.total += time;
                    }
                }
            }
        }
        Ok(())
    }
}

/// The settings that load Xdebug, if the project's PHP doesn't.
fn loading(cwd: &Path, end: Instant) -> Result<&'static str, String> {
    const ASK: &str = r#"echo "\n@", json_encode([PHP_VERSION, phpversion("xdebug"), ini_get("extension_dir"), PHP_BINARY]);"#;
    let mut c = Command::new("php");
    c.env("XDEBUG_MODE", "off").args(["-r", ASK]).current_dir(cwd);
    let said = finish(c, end)?;
    let v: Value = said.out.rsplit("\n@").next().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
    let word = |n: usize| v[n].as_str().unwrap_or("");
    match word(1) {
        _ if word(0).is_empty() => Err(format!("php does not run: {}", said.err.lines().next().unwrap_or(""))),
        "" => crate::process::xdebug_directive(word(2)).ok_or_else(|| {
            format!(
                "profiling needs the PHP extension Xdebug 3, and {} (PHP {}) has none; `pecl install xdebug` or the package php-xdebug adds it",
                word(3),
                word(0)
            )
        }),
        old if old.starts_with("2.") => Err(format!("profiling needs Xdebug 3, and {} has {old}", word(3))),
        _ => Ok(""),
    }
}

pub fn run(args: &[String], cwd: &Path) -> Result<Value, String> {
    let (first, rest) = args.split_first().ok_or("name a script or a command, such as `bin/import.php users.csv` or `vendor/bin/phpunit --filter Cart`")?;
    let end = Instant::now() + LIMIT;
    let dir = Scratch::new()?;
    let ini = dir.0.join("ini");
    let out = dir.0.join("out");
    let settings = format!(
        "{}xdebug.mode=profile\nxdebug.start_with_request=yes\nxdebug.use_compression=0\nxdebug.output_dir=\"{}\"\nxdebug.profiler_output_name=cachegrind.%p.%r\n",
        loading(cwd, end)?,
        crate::process::slash(&out)
    );
    std::fs::create_dir(&ini)
        .and_then(|()| std::fs::create_dir(&out))
        .and_then(|()| std::fs::write(ini.join("semadex.ini"), settings))
        .map_err(|e| e.to_string())?;

    let mut c = if cwd.join(first).is_file() && first.ends_with(".php") {
        let mut c = Command::new("php");
        c.arg(first);
        c
    } else if first.contains(['/', '\\']) {
        crate::process::command(cwd.join(first))
    } else {
        crate::process::command(first)
    };
    // An empty part stands for the folder PHP was built with.
    let before = std::env::var("PHP_INI_SCAN_DIR").unwrap_or_default();
    c.args(rest).current_dir(cwd).env("PHP_INI_SCAN_DIR", crate::process::ini_scan_dir(&before, &ini));
    c.env("XDEBUG_MODE", "profile").env_remove("XDEBUG_CONFIG");
    // These start themselves again without Xdebug, and nothing would be measured.
    for tool in ["COMPOSER", "PHP_CS_FIXER", "PSALM", "PHPSTAN", "RECTOR"] {
        c.env(format!("{tool}_ALLOW_XDEBUG"), "1");
    }
    let said = finish(c, end)?;

    let mut profile = Profile::default();
    for entry in std::fs::read_dir(&out).map_err(|e| e.to_string())?.flatten() {
        let file = std::fs::File::open(entry.path()).map_err(|e| e.to_string())?;
        profile.add(BufReader::new(file)).map_err(|e| format!("the measurements could not be read: {e}"))?;
    }
    if profile.functions.is_empty() {
        let all = format!("{}\n{}", said.out.trim(), said.err.trim());
        let last: Vec<&str> = all.lines().filter(|l| !l.trim().is_empty()).collect();
        return Err(format!("no PHP was measured:\n{}", last[last.len().saturating_sub(20)..].join("\n")));
    }
    Ok(told(&profile, cwd, said.ok, &format!("{}{}", said.out, said.err)))
}

/// A name without the paths that Xdebug puts into it: `require::/p/a.php`, `App\{closure:/p/a.php:3-5}`.
fn short(name: &str) -> String {
    let name = name.strip_prefix("php::").unwrap_or(name);
    if let Some((what, rest)) = name.split_once("::")
        && (rest.starts_with('/') || rest.starts_with('\\') || rest.as_bytes().get(1) == Some(&b':'))
    {
        return what.to_owned();
    }
    match name.split_once("{closure:") {
        Some((before, _)) => format!("{before}{{closure}}"),
        None => name.to_owned(),
    }
}

fn told(profile: &Profile, root: &Path, ok: bool, out: &str) -> Value {
    let root = crate::process::canonical(root);
    let shown = |f: &str| {
        let p = Path::new(f);
        p.strip_prefix(&root).map_or_else(|_| f.to_owned(), crate::process::slash)
    };
    let ms = |t: u64| (t as f64 / PER_MS * 100.0).round() / 100.0;
    let share = |t: u64| format!("{:.1}%", t as f64 * 100.0 / profile.total.max(1) as f64);
    let place = |f: &Function| if f.file == "php:internal" { String::new() } else { format!("  {}:{}", shown(&f.file), f.line) };
    let name = |f: &Function| short(&f.name);
    // Functions that call each other are counted in each other.
    let with_calls = |f: &Function| f.all.min(profile.total);

    let mut text = vec![format!("{:.1} ms measured; Xdebug slows PHP down, small functions most, so only the shares count", ms(profile.total))];
    let mut table = |title: &str, by: &dyn Fn(&Function) -> u64, keep: &dyn Fn(&Function) -> bool| {
        let mut list: Vec<&Function> = profile.functions.iter().filter(|f| keep(f) && by(f) > 0).collect();
        list.sort_by_key(|f| (std::cmp::Reverse(by(f)), f.name.clone()));
        text.push(format!("\n{title}"));
        for f in list.iter().take(PRINTED).take_while(|f| by(f) * 1000 >= profile.total) {
            let times = if f.calls == 1 { "once".to_owned() } else { format!("{} calls", f.calls) };
            text.push(format!("{:>6}  {:>9.2} ms  {:>12}  {}{}", share(by(f)), ms(by(f)), times, name(f), place(f)));
        }
    };
    table("In the function itself:", &|f| f.own, &|_| true);
    table("With what it calls:", &with_calls, &|f| f.file != "php:internal" && f.name != "{main}");

    let mut lines: Vec<(&Function, u32, u64)> = profile
        .functions
        .iter()
        .filter(|f| f.file != "php:internal" && !f.file.replace('\\', "/").contains("/vendor/"))
        .flat_map(|f| f.lines.iter().map(move |(l, t)| (f, *l, *t)))
        .collect();
    lines.sort_by_key(|(f, l, t)| (std::cmp::Reverse(*t), f.file.clone(), *l));
    text.push("\nLines whose calls take longest, outside vendor:".into());
    for (f, line, time) in lines.iter().take(PRINTED / 2).take_while(|l| l.2 * 100 >= profile.total) {
        text.push(format!("{:>6}  {:>9.2} ms  {}:{line}  in {}", share((*time).min(profile.total)), ms(*time), shown(&f.file), name(f)));
    }
    if !ok {
        let last: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
        text.push(format!("\nThe program failed:\n{}", last[last.len().saturating_sub(10)..].join("\n")));
    }

    let mut all: Vec<&Function> = profile.functions.iter().collect();
    all.sort_by_key(|f| (std::cmp::Reverse(f.own), f.name.clone()));
    let data: Vec<Value> = all
        .iter()
        .map(|f| {
            let at = (f.file != "php:internal").then(|| json!({"file": shown(&f.file), "line": f.line}));
            json!({"name": name(f), "at": at, "calls": f.calls, "own_ms": ms(f.own), "ms": ms(with_calls(f))})
        })
        .collect();
    json!({"ok": ok, "text": text.join("\n"), "data": {"ms": ms(profile.total), "functions": data}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_add_up_and_a_call_of_itself_counts_once() {
        let text = "version: 1\nevents: Time_(10ns) Memory_(bytes)\n\nfl=(1) php:internal\nfn=(1) php::strlen\n3 10 0\n\n\
            fl=(2) /p/a.php\nfn=(2) rec\n4 5 0\n\nfl=(2)\nfn=(2)\n4 7 0\ncfl=(2)\ncfn=(2)\ncalls=1 0 0\n4 5 0\ncfl=(1)\ncfn=(1)\ncalls=1 0 0\n5 10 0\n\n\
            fl=(2)\nfn=(3) {main}\n1 100 0\ncfl=(2)\ncfn=(2)\ncalls=1 0 0\n9 22 0\n\nsummary: 122 0\n";
        let mut p = Profile::default();
        p.add(text.as_bytes()).unwrap();
        assert_eq!(p.total, 122);
        let of = |name: &str| p.functions.iter().find(|f| f.name == name).unwrap();
        assert_eq!((of("rec").calls, of("rec").own, of("rec").all), (2, 12, 22));
        assert_eq!((of("{main}").all, of("{main}").lines[&9]), (122, 22));
        assert_eq!(["require::/p/a.php", "App\\{closure:/p/a.php:3-5}", "php::max", "A::b"].map(short), ["require", "App\\{closure}", "max", "A::b"]);
        assert_eq!((of("php::strlen").file.as_str(), of("php::strlen").own), ("php:internal", 10));
    }
}

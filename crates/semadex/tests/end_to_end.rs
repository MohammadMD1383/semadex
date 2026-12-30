//! The real program, daemon included, on the toy engine from `examples/`.

use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn toy_engine_bin() -> PathBuf {
    let exe = Path::new(env!("CARGO_BIN_EXE_semadex"))
        .parent()
        .unwrap()
        .join("examples")
        .join(format!("toy_engine{}", std::env::consts::EXE_SUFFIX));
    assert!(exe.exists(), "`cargo test` builds {}", exe.display());
    semadex::platform::canonical(&exe).unwrap_or(exe)
}

fn toy_debugger_bin() -> PathBuf {
    let exe = toy_engine_bin().with_file_name(format!("toy_debugger{}", std::env::consts::EXE_SUFFIX));
    assert!(exe.exists(), "`cargo test` builds {}", exe.display());
    exe
}

fn toml_str(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

fn wait_for_file(path: &Path, limit: Duration) {
    let begin = Instant::now();
    while !path.exists() {
        assert!(begin.elapsed() < limit, "timed out waiting for marker {}", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn kill_pid(pid: u32, force: bool) {
    #[cfg(unix)]
    {
        let sig = if force { "-9" } else { "-TERM" };
        assert!(Command::new("kill").args([sig, &pid.to_string()]).status().unwrap().success());
    }
    #[cfg(windows)]
    {
        let _ = force;
        assert!(
            Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        );
    }
}

fn copy_executable(src: &Path, dst: &Path) {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    #[cfg(unix)]
    {
        // Not copied by this process: what other tests start meanwhile would keep it open, "text file busy".
        assert!(Command::new("cp").arg(src).arg(dst).status().unwrap().success());
    }
    #[cfg(windows)]
    {
        std::fs::copy(src, dst).unwrap();
    }
}

fn sha256_hex(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap();
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn write_tar_gz(archive: &Path, root_name: &str, src_dir: &Path) {
    let file = std::fs::File::create(archive).unwrap();
    let gz = GzEncoder::new(file, Compression::default());
    let mut tar = tar::Builder::new(gz);
    tar.append_dir_all(root_name, src_dir).unwrap();
    tar.finish().unwrap();
}

fn write_zip(archive: &Path, root_name: &str, src_dir: &Path) {
    fn add_dir(zip: &mut zip::ZipWriter<std::fs::File>, base: &Path, prefix: &str) {
        for entry in std::fs::read_dir(base).unwrap().flatten() {
            let path = entry.path();
            let name = format!("{prefix}/{}", entry.file_name().to_string_lossy());
            if path.is_dir() {
                add_dir(zip, &path, &name);
            } else {
                let opts = zip::write::SimpleFileOptions::default();
                #[cfg(unix)]
                let opts = {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
                    opts.unix_permissions(mode & 0o777)
                };
                zip.start_file(name, opts).unwrap();
                zip.write_all(&std::fs::read(&path).unwrap()).unwrap();
            }
        }
    }
    let file = std::fs::File::create(archive).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    add_dir(&mut zip, src_dir, root_name);
    zip.finish().unwrap();
}

struct Project {
    dir: tempfile::TempDir,
    root: PathBuf,
}

impl Project {
    fn new() -> Project {
        Self::named("project")
    }

    fn named(folder: &str) -> Project {
        let dir = tempfile::tempdir().unwrap();
        let base = semadex::platform::canonical(dir.path()).unwrap();
        let engine = toy_engine_bin();
        let debugger = toy_debugger_bin();
        let engine_s = toml_str(&engine.display().to_string());
        let debugger_s = toml_str(&debugger.display().to_string());
        let plugin = base.join("plugins").join("toy");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::create_dir_all(base.join("run")).unwrap();
        let manifest = format!(
            r#"schema = 1
id = "toy"
name = "Toy"
version = "1"
[[engine]]
id = "toy"
command = [{engine_s}]
languages = {{ toy = "toy" }}
roots = ["toy.root"]
background-progress = ["toy/"]
[[task]]
name = "verify"
command = [{engine_s}, "--tool", "lines", "3", "a.toy:2: bad"]
problems = ['^(?P<file>\S+):(?P<line>\d+): (?P<message>.+)$']

[[task]]
name = "test"
command = [{engine_s}, "--tool", "lines", "0", "a.toy:1:E7: failed", " left: 1", "right: 2", "a.toy:2:E8: failed", "", "the end"]
problems = ['^(?P<file>\S+):(?P<line>\d+):(?P<code>\w+): (?P<message>.+)$']
details = 5

[[task]]
name = "{{script}}"
scripts = "scripts.json"
command = [{engine_s}, "--tool", "echo", "running", "{{script}}"]
show = true

[[task]]
name = "ask"
engine = "toy"
about = "WORDS: asks the engine"

[[debugger]]
id = "toy"
command = [{debugger_s}]
programs = ["toy"]
launch = {{ words = "{{args}}", folder = "{{cwd}}" }}
attach = {{ process = "{{pid}}", folder = "{{cwd}}" }}
"#
        );
        std::fs::write(plugin.join("plugin.toml"), manifest).unwrap();
        let root = base.join(folder);
        std::fs::create_dir_all(&root).unwrap();
        let p = Project { dir, root };
        p.write("toy.root", "");
        p.write("a.toy", "def one\nuse two\n");
        p.write("b.toy", "def two\nuse one\n");
        p
    }

    fn write(&self, name: &str, text: &str) {
        let p = self.root.join(name);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, text).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.root.join(name)).unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_semadex"));
        // On macOS the folder for temporary files is behind a link.
        let base = semadex::platform::canonical(self.dir.path()).unwrap();
        c.args(args).current_dir(&self.root);
        c.env("SEMADEX_PLUGIN_PATH", base.join("plugins")).env("XDG_RUNTIME_DIR", base.join("run"));
        c.env("XDG_DATA_HOME", base.join("none")).env("XDG_CACHE_HOME", base.join("cache"));
        c.env("HOME", base.join("home")).env("USERPROFILE", base.join("home")).env("LOCALAPPDATA", base.join("local"));
        c.env_remove("CLAUDE_CONFIG_DIR").env_remove("CODEX_HOME").env_remove("COPILOT_HOME").env_remove("CI");
        c
    }

    /// Exit code, stdout and stderr.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let o = self.command(args).output().unwrap();
        let s = |b: Vec<u8>| String::from_utf8(b).unwrap();
        (o.status.code().unwrap(), s(o.stdout), s(o.stderr))
    }

    fn ok(&self, args: &[&str]) -> String {
        let (code, out, err) = self.run(args);
        assert_eq!(code, 0, "{args:?}: {out}{err}");
        out
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = self.command(&["stop"]).output();
    }
}

#[test]
fn queries_answer_in_text_json_and_yaml() {
    let p = Project::new();
    assert_eq!(p.ok(&["outline", "a.toy"]), "1 function one\n");
    assert_eq!(p.ok(&["def", "a.toy:2:two"]), "b.toy:1:5  def two\n");
    assert_eq!(p.ok(&["refs", "one"]), "b.toy\n  2:5  use one\n");
    assert_eq!(p.ok(&["refs", "a.toy:one"]), "b.toy\n  2:5  use one\n");
    assert_eq!(p.ok(&["refs", "a.toy#one", "--yaml"]).lines().next(), Some("items:"));
    let v: Value = serde_json::from_str(&p.ok(&["search", "o", "--json", "--limit", "1"])).unwrap();
    assert_eq!((v["total"].clone(), v["items"].as_array().unwrap().len()), (json!(2), 1));
}

#[test]
fn an_engine_that_reads_the_project_late_gets_a_file_first() {
    let p = Project::new();
    let plugin = p.dir.path().join("plugins/toy/plugin.toml");
    let text = std::fs::read_to_string(&plugin).unwrap();
    std::fs::write(&plugin, text.replace("roots =", "env = { TOY_LATE = '1' }\nopen-first = true\nopen-changed = true\nrestart = ['made/words.toy']\nroots =")).unwrap();
    assert_eq!(p.ok(&["def", "one"]), "a.toy:1:5  def one\n");
    // What a build writes is read by a new engine, also where git would ignore it.
    assert_eq!(p.run(&["def", "three"]).0, 1);
    std::fs::create_dir(p.root.join("made")).unwrap();
    p.write(".gitignore", "made\n");
    p.write("made/words.toy", "def three\n");
    assert_eq!(p.ok(&["def", "three"]), "made/words.toy:1:5  def three\n");
    p.write("made/words.toy", "def four\n");
    assert_eq!(p.ok(&["def", "four"]), "made/words.toy:1:5  def four\n");
    // It is told of changes by opening the file, and starts again when one is gone.
    p.write("b.toy", "def two\ndef five\n");
    assert_eq!(p.ok(&["def", "five"]), "b.toy:2:5  def five\n");
    std::fs::remove_file(p.root.join("b.toy")).unwrap();
    assert_eq!(p.run(&["def", "five"]).0, 1);
}

#[test]
fn a_definition_does_not_lead_back_to_its_declaration() {
    let p = Project::new();
    p.write("a.toy", "def pair\n");
    p.write("b.toy", "def pair\nuse one\n");
    assert_eq!(p.ok(&["def", "a.toy:1:pair"]), "a.toy:1:5  def pair\n");
    assert_eq!(p.ok(&["def", "b.toy#pair"]), "b.toy:1:5  def pair\n");
}

#[test]
fn an_answer_says_what_it_leaves_out() {
    let p = Project::new();
    p.write("c.toy", "def far\nuse far\ndef farther\n");
    for _ in 0..2 {
        assert_eq!(p.ok(&["refs", "far"]), "c.toy\n  2:5  use far\nnote: the moon was not searched\n");
    }
    assert!(p.run(&["refs", "farther"]).2.contains("is not used\nnote: the moon was not searched"));
    assert!(!p.ok(&["refs", "one"]).contains("note"));
}

#[test]
fn libraries_are_found_by_name() {
    let p = Project::new();
    let lib = p.root.with_file_name("lib");
    std::fs::create_dir(&lib).unwrap();
    std::fs::write(lib.join("base.toy"), "def Base\ndef Base::hello\ndef x::Same\n").unwrap();
    std::fs::write(lib.join("other.toy"), "def y::Same\ndef onePlus\n").unwrap();
    p.write("child.toy", "def Child < Base\ndef Child::own\n");
    let base = semadex::platform::slash(&lib.join("base.toy"));
    // The project comes first, and a library only where it has the very name.
    assert_eq!(p.ok(&["search", "one"]), "a.toy:1:5  function one\n");
    assert_eq!(p.ok(&["find", "one"]), "a.toy:1:5  function one\n", "a name agents try first");
    assert_eq!(p.ok(&["search", "one", "--libraries"]).lines().count(), 2);
    assert_eq!(p.ok(&["search", "Base"]), format!("{base}:1:5  function Base\n{base}:2:5  function Base::hello\n"));
    assert_eq!(p.ok(&["outline", "Base"]), format!("{base}\n1 function Base\n"));
    assert_eq!(p.ok(&["body", "Base#hello"]), format!("{base}:2-2\ndef Base::hello\n"));
    // An inherited member is found where it is declared.
    assert_eq!(p.ok(&["body", "Child#hello"]), format!("{base}:2-2\ndef Base::hello\n"));
    assert_eq!(p.ok(&["outline", "Child", "--inherited"]), format!("child.toy\n1 function Child\n{base}\n1 function Base\n"));
    let (code, _, err) = p.run(&["outline", "Same"]);
    assert_eq!((code, err.lines().skip(1).collect::<Vec<_>>()), (2, vec!["  x.Same", "  y.Same"]));
}

#[test]
fn a_name_that_is_a_little_wrong_gets_a_hint() {
    let p = Project::new();
    p.write("c.toy", "def compute_total\n");
    let (code, _, err) = p.run(&["refs", "compute_totl"]);
    assert_eq!(code, 1);
    assert!(err.starts_with("no symbol `compute_totl`; did you mean one of these?\n  c.toy:1:compute_total"), "{err}");
    let (_, _, err) = p.run(&["refs", "unrelated"]);
    assert!(err.contains("`semadex search` finds partial names"), "{err}");
    let (code, _, err) = p.run(&["ask", "a"]);
    assert_eq!((code, err.as_str()), (3, "`ask` is a task: semadex run ask\n"));
}

#[test]
fn the_projects_own_symbol_goes_before_one_of_a_library_in_its_folder() {
    let p = Project::new();
    std::fs::create_dir_all(p.root.join("vendor")).unwrap();
    p.write("vendor/x.toy", "def one\ndef other\n");
    assert!(p.ok(&["def", "one"]).starts_with("a.toy:1:"));
    assert!(p.ok(&["def", "other"]).starts_with("vendor/x.toy:2:"));
}

#[test]
fn exit_codes_are_the_contract() {
    let p = Project::new();
    p.write("c.toy", "def two\n");
    p.write("x.other", "");
    assert_eq!(p.run(&["def", "nothing"]).0, 1);
    let (code, _, err) = p.run(&["def", "two"]);
    assert_eq!(code, 2);
    assert!(err.contains("  b.toy:1:two\n  c.toy:1:two\n"), "{err}");
    assert_eq!(p.run(&["frobnicate"]).0, 3);
    assert_eq!(p.run(&["def", "a.toy:9:x"]).0, 3);
    assert_eq!(p.run(&["outline", "x.other"]).0, 4);
    assert_eq!(p.run(&["doc", "one"]).0, 4);
}

#[test]
fn edits_made_by_other_tools_are_seen_at_once() {
    let p = Project::new();
    assert_eq!(p.run(&["check", "--all"]).0, 0);
    p.write("b.toy", "def three\n");
    let (code, out, _) = p.run(&["check", "--all"]);
    assert_eq!(code, 1);
    assert!(out.starts_with("a.toy:2:5: error: `two` is not declared [unknown]\n") && out.contains("\n1 error in 2 files"), "{out}");
    assert_eq!(p.run(&["check", "--all", "--fail-on", "warning"]).0, 1);
    p.write("new.toy", "def two\n");
    assert_eq!(p.run(&["check", "a.toy"]).0, 0);
    std::fs::remove_file(p.root.join("new.toy")).unwrap();
    assert_eq!(p.run(&["check", "a.toy"]).0, 1);
}

#[test]
fn a_large_check_finds_what_single_checks_find() {
    let p = Project::new();
    for i in 0..30 {
        p.write(&format!("n{i}.toy"), &format!("def n{i}\nuse missing{i}\n"));
    }
    p.write("unlisted.toy", "use nothing\n");
    let (code, out, _) = p.run(&["check", "--all"]);
    assert_eq!(code, 1);
    assert!(out.contains("unlisted.toy:1:5: error: `nothing` is not declared"), "{out}");
    assert!(out.contains("n7.toy:2:5: error: `missing7` is not declared"), "{out}");
    assert!(out.contains("\n31 errors in 33 files; certain errors only, `semadex verify`"), "{out}");
    // The engine only says that nothing changed.
    assert_eq!(p.run(&["check", "--all"]).1, out);
    p.write("n7.toy", "def n7\nuse n8\n");
    let (_, out, _) = p.run(&["check", "--all"]);
    assert!(!out.contains("missing7") && out.contains("missing8"), "{out}");
    assert!(out.contains("\n30 errors in 33 files;"), "{out}");
}

#[test]
fn a_check_also_tells_of_the_settings_a_file_is_under() {
    let p = Project::new();
    p.write("toy.settings", "x\n");
    let (code, out, _) = p.run(&["check", "a.toy"]);
    assert_eq!(code, 1);
    assert!(out.starts_with("toy.settings:1:1: error: this must be empty\n") && out.contains("1 error in 1 file"), "{out}");
    for i in 0..30 {
        p.write(&format!("n{i}.toy"), "");
    }
    let (_, out, _) = p.run(&["check", "--all"]);
    assert!(out.starts_with("toy.settings:1:1: error: this must be empty\n") && out.contains("\n1 error in 32 files"), "{out}");
}

#[test]
fn a_rename_is_shown_first_and_written_on_request() {
    let p = Project::new();
    let out = p.ok(&["rename", "one", "uno"]);
    assert!(out.contains("-def one\n+def uno\n") && out.contains("-use one\n+use uno\n"), "{out}");
    assert_eq!(p.read("a.toy"), "def one\nuse two\n");
    p.ok(&["rename", "one", "uno", "--apply"]);
    assert_eq!(p.read("b.toy"), "def two\nuse uno\n");
    assert_eq!(p.ok(&["refs", "uno"]), "b.toy\n  2:5  use uno\n");
}

#[test]
fn a_refactoring_takes_a_range_and_a_name() {
    let p = Project::new();
    assert_eq!(p.ok(&["fixes", "a.toy:1-2"]), "1  Extract\n-  Inline: nothing is declared here\n");
    let out = p.ok(&["fixes", "a.toy:1:def one", "--pick", "1", "--name", "whole"]);
    assert!(out.contains("-def one\n+def whole\n"), "{out}");
    let out = p.ok(&["fixes", "a.toy:1:1-2:8", "--pick", "1", "--apply"]);
    // The other file used what is gone.
    assert!(out.starts_with("changed a.toy\n1 new error:\nb.toy:2:"), "{out}");
    assert_eq!(p.read("a.toy"), "def part\n");
    assert_eq!(p.run(&["fixes", "b.toy:2-1"]).0, 3);
}

#[test]
fn a_problem_says_which_fix_to_take() {
    let p = Project::new();
    p.write("a.toy", "def one\nuse two\nuse gone\n");
    let (_, out, _) = p.run(&["check", "a.toy"]);
    assert!(out.starts_with("a.toy:3:5: error: `gone` is not declared [unknown]\n  fix 1: Declare it\nTo take a fix: fixes a.toy:3:5 with pick 1 and apply\n"), "{out}");
    let v: Value = serde_json::from_str(&p.run(&["check", "a.toy", "--json"]).1).unwrap();
    assert_eq!(v["items"][0]["fixes"], json!([{"n": 1, "title": "Declare it"}]));
    p.ok(&["fixes", "a.toy:3:5", "--pick", "1", "--apply"]);
    assert_eq!(p.read("a.toy"), "def one\nuse two\nuse def it\n");
}

#[test]
fn a_declaration_has_a_history() {
    let p = Project::new();
    let git = |args: &[&str]| {
        let who = ["-C", p.root.to_str().unwrap(), "-c", "user.name=Dana", "-c", "user.email=d@example.com", "-c", "commit.gpgsign=false"];
        assert!(Command::new("git").args(who).args(args).output().unwrap().status.success());
    };
    git(&["init", "-q"]);
    git(&["add", "a.toy"]);
    git(&["commit", "-qm", "Add one"]);
    let shown = p.ok(&["history", "one", "--patch"]);
    assert!(shown.starts_with("a.toy\n  ") && shown.contains(" Dana  Add one\n@@ -0,0 +1") && shown.contains("+def one"), "{shown}");
    let (code, _, err) = p.run(&["history", "two"]);
    assert!(code == 1 && err.contains("not in any commit"), "{err}");
}

#[test]
fn results_name_their_project() {
    let p = Project::new();
    let projects = |args: &[&str]| -> Vec<Value> {
        let v: Value = serde_json::from_str(&p.ok(args)).unwrap();
        v["items"].as_array().unwrap().iter().map(|i| i["project"].clone()).collect()
    };
    assert_eq!(projects(&["refs", "one", "--json"]), [Value::Null]);
    std::fs::create_dir_all(p.root.join("packages/x/src")).unwrap();
    p.write("packages/x/toy.root", "");
    p.write("packages/x/src/c.toy", "use one\n");
    assert_eq!(projects(&["refs", "one", "--json"]), [json!("."), json!("packages/x")]);
}

#[test]
fn a_value_is_followed_through_the_project() {
    let p = Project::new();
    p.write("a.toy", "def one\nuse one = 5\n");
    assert_eq!(p.ok(&["flow", "one", "--from"]), "It comes from:\n  a.toy:2:11  assigned: a constant `5`  | use one = 5\n");
    p.write("b.toy", "use one\n");
    assert_eq!(p.ok(&["flow", "one", "--to"]), "It goes to:\n  b.toy:1:5  computed with  | use one\n");
}

#[test]
fn duplicated_code_is_found() {
    let p = Project::new();
    let code = "def add ( a b ) { use a use b\n call c ( 1 2 )\n call d ( 3 4 )\n call e ( 5 6 )\n call f\n}\n";
    p.write("a.toy", code);
    p.write("b.toy", &format!("def z\n\n{code}"));
    assert_eq!(p.ok(&["run", "duplicates", "--tokens", "20"]), "6 lines, 2 times:\n  a.toy:1-6\n  b.toy:3-8\n");
    assert_eq!(p.ok(&["run", "duplicates"]), "no code repeats\n");
}

#[test]
fn the_project_chooses_its_checks() {
    let p = Project::new();
    p.write("a.toy", "use nothing\n");
    p.write("b.toy", "use nothing\n");
    p.write("semadex.toml", "[checks]\nunknown = \"warning\"\n[[folder]]\npaths = [\"b.toy\"]\nchecks = { \"toy:*\" = \"off\" }\n");
    let shown = p.ok(&["check", "--all"]);
    assert!(shown.starts_with("a.toy:1:5: warning: `nothing` is not declared [unknown]") && shown.contains("\n1 turned off in semadex.toml"), "{shown}");
    p.write("semadex.toml", "[checks]\nunknown = \"loud\"\n");
    let (code, _, err) = p.run(&["check", "--all"]);
    assert!(code == 3 && err.contains("semadex.toml"), "{err}");
}

#[test]
fn a_stack_trace_leads_to_its_code() {
    let p = Project::new();
    p.write("trace.txt", "no\n  at one (/ci/project/a.toy:2:5)\n  at x (node:internal/x:3:1)\n");
    let shown = "a.toy:2:5  use two  in one\n1 call in code from elsewhere left out\n";
    assert_eq!(p.ok(&["trace", "trace.txt"]), shown);
    let o = p.command(&["trace"]).stdin(std::fs::File::open(p.root.join("trace.txt")).unwrap()).output().unwrap();
    assert_eq!(String::from_utf8(o.stdout).unwrap(), shown);
    assert_eq!(p.run(&["trace", "b.toy"]).0, 1);
}

#[test]
fn a_macro_is_expanded() {
    let p = Project::new();
    assert_eq!(p.ok(&["expand", "a.toy:2:two"]), "two two\n");
    p.write("c.toy", "\n");
    assert_eq!(p.run(&["expand", "c.toy:1:1"]).0, 1);
}

#[test]
fn completing_a_draft_leaves_no_trace() {
    let p = Project::new();
    assert_eq!(p.ok(&["complete", "a.toy:1:1", "--expr", "def draft\nuse dr"]), "function draft\n");
    assert_eq!(p.run(&["def", "draft"]).0, 1);
    assert_eq!(p.read("a.toy"), "def one\nuse two\n");
}

#[test]
fn a_task_reports_its_problems() {
    let p = Project::new();
    let (code, out, _) = p.run(&["verify"]);
    assert_eq!(code, 1);
    assert!(out.starts_with("a.toy:2: error: bad\nverify failed with exit code 3"), "{out}");
    let out = p.ok(&["run", "test"]);
    assert!(out.starts_with("a.toy:1: error: failed\n left: 1\nright: 2 [E7]\na.toy:2: error: failed [E8]\ntest ok"), "{out}");
}

#[test]
fn the_scripts_of_a_project_are_tasks() {
    let p = Project::new();
    p.write("scripts.json", r#"{"scripts": {"verify": "a", "e2e:fast": "b"}}"#);
    // A plugin's own `verify` comes before the script of that name.
    let tasks = p.ok(&["tasks"]);
    assert!(
        tasks.starts_with("verify  ")
            && tasks.contains("--tool lines 3 a.toy:2: bad\n")
            && tasks.contains("\ne2e:fast  ")
            && tasks.contains("--tool echo running e2e:fast\nask  WORDS: asks the engine\nduplicates  "),
        "{tasks}"
    );
    assert_eq!(tasks.matches("verify").count(), 1);
    assert!(p.ok(&["run", "e2e:fast", "--", "now"]).starts_with("running e2e:fast now\ne2e:fast ok in "));
    std::fs::create_dir_all(p.root.join("packages/a")).unwrap();
    p.write("packages/a/scripts.json", r#"{"scripts": {"unit": "c"}}"#);
    let all = p.ok(&["tasks"]);
    assert!(all.ends_with("\nIn folders, run as `packages/a:unit`:\npackages/a  unit\n"), "{all}");
    assert!(p.ok(&["run", "packages/a:unit"]).starts_with("running unit\npackages/a:unit ok in "));
    // Problems are read from where the task ran.
    assert!(p.run(&["run", "packages/a:verify"]).1.starts_with("packages/a/a.toy:2: error: bad\n"));
    assert!(p.run(&["run", "packages/a:none"]).2.contains("tasks here: verify, test, unit"));
}

#[test]
fn an_engine_does_a_task_of_its_own() {
    let p = Project::new();
    assert_eq!(p.ok(&["run", "ask", "--", "a", "b"]), "a b\n");
    let answer: Value = serde_json::from_str(&p.ok(&["run", "ask", "--json", "--", "a"])).unwrap();
    assert_eq!(answer["data"]["words"], serde_json::json!(["a"]));
    let answer: Value = serde_json::from_str(&p.ok(&["run", "ask", "a", "--json"])).unwrap();
    assert_eq!((&answer["text"], &answer["task"]), (&json!("a"), &json!("ask")));
    assert!(p.ok(&["run", "ask", "a", "--yaml"]).contains("text: a\n"));
    assert_eq!(p.ok(&["run", "ask", "a", "--", "--json"]), "a -- --json\n");
    assert_eq!(p.run(&["run", "ask"]).0, 1);
    // What it wants to have written is written, and checked.
    let said = p.ok(&["run", "ask", "--", "write", "a.toy", "use nowhere"]);
    assert!(said.starts_with("write a.toy use nowhere\n1 new error:\na.toy:1:5: error: "), "{said}");
    assert!(p.read("a.toy").starts_with("use nowhere\n"));
}

#[test]
fn a_task_of_two_languages_goes_to_the_one_with_a_project() {
    let p = Project::new();
    // Before `toy` in the order of plugins, and without a project here.
    let other = p.dir.path().join("plugins/other");
    std::fs::create_dir_all(&other).unwrap();
    let tool = toml_str(&toy_engine_bin().display().to_string());
    let engine = format!(
        "command = [{tool}, \"--tool\", \"false\"]\nlanguages = {{ other = \"other\" }}\nroots = [\"other.toml\"]"
    );
    let manifest = format!(
        "schema = 1\nid = \"other\"\nname = \"Other\"\nversion = \"1\"\n[[engine]]\nid = \"other\"\n{engine}\n[[task]]\nname = \"ask\"\nengine = \"other\"\n"
    );
    std::fs::write(other.join("plugin.toml"), manifest).unwrap();
    assert_eq!(p.ok(&["run", "ask", "--", "a"]), "a\n");
    // Both only have one further down.
    std::fs::create_dir(p.root.join("a")).unwrap();
    p.write("a/other.toml", "");
    std::fs::rename(p.root.join("toy.root"), p.root.join("a/toy.root")).unwrap();
    assert_eq!(p.ok(&["run", "ask", "--", "a"]), "a\n");
    std::fs::rename(p.root.join("a/toy.root"), p.root.join("toy.root")).unwrap();
    p.write("other.toml", "");
    let tasks = p.ok(&["tasks"]);
    assert!(tasks.starts_with("ask") && tasks.contains("toy:ask  WORDS"), "{tasks}");
    assert_eq!(p.ok(&["run", "toy:ask", "--", "a"]), "a\n");
    assert_ne!(p.run(&["run", "ask", "--", "a"]).0, 0);
}

#[test]
fn a_file_that_cannot_be_formatted_does_not_stop_the_others() {
    let p = Project::new();
    p.write("a.toy", "def   one\n");
    p.write("b.toy", "def  broken\n");
    p.write("c.toy", "def   two\n");
    let (code, out, _) = p.run(&["format", "a.toy", "b.toy", "c.toy", "--apply"]);
    assert_eq!((code, out.as_str()), (1, "not formatted: b.toy: it is broken\nchanged a.toy\nchanged c.toy\n"));
    assert_eq!((p.read("a.toy"), p.read("c.toy")), ("def one\n".into(), "def two\n".into()));
    let (code, _, err) = p.run(&["format", "b.toy"]);
    assert_eq!((code, err.contains("b.toy: it is broken")), (3, true), "{err}");
}

#[test]
fn formatting_what_changed_leaves_the_other_lines() {
    let p = Project::new();
    p.write("a.toy", "def   one\ndef   two\ndef   three\ndef   four\n");
    let git = |args: &[&str]| {
        let who = ["-c", "user.name=Toy", "-c", "user.email=toy@localhost", "-c", "commit.gpgsign=false"];
        assert!(Command::new("git").args(who).args(args).current_dir(&p.root).output().unwrap().status.success());
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "one"]);
    p.write("a.toy", "def   one\ndef   zwei\ndef   four\ndef   five\n");
    p.write("new.toy", "def   six\n");
    p.ok(&["format", "--changed", "--apply"]);
    assert_eq!(p.read("a.toy"), "def   one\ndef zwei\ndef   four\ndef five\n");
    assert_eq!(p.read("new.toy"), "def six\n");
}

#[test]
fn a_variable_is_found_without_its_dollar_sign() {
    let p = Project::new();
    p.write("a.toy", "def $one\ndef two\nuse $one\n");
    let refs = p.ok(&["refs", "a.toy:1:$one"]);
    assert_eq!(p.ok(&["refs", "a.toy:1:one"]), refs);
    let (code, _, err) = p.run(&["refs", "a.toy:2:one"]);
    assert_eq!((code, err.contains("`one` is not on a.toy:2")), (1, true), "{err}");
}

#[test]
fn usages_that_the_engine_does_not_know_are_told() {
    let p = Project::new();
    p.write("a.toy", "def method1\ndef plain1\ndef method2\n");
    p.write("b.toy", "use method1\nany.method1\nany.plain1\n// any.method1\nimport any.method1\n");
    let note = "because the type before `.method1` is unknown there: b.toy:2\n";
    let refs = p.ok(&["refs", "a.toy:1:method1"]);
    assert!(refs.contains("1:5  use method1\n") && refs.ends_with(&format!("note: not counted, {note}")), "{refs}");
    let renamed = p.ok(&["rename", "a.toy:1:method1", "other"]);
    assert!(renamed.contains(&format!("note: not changed, {note}")), "{renamed}");
    // It has no dot in front where it is used, or nobody says its name.
    for name in ["2:plain1", "3:method2"] {
        let (_, out, err) = p.run(&["refs", &format!("a.toy:{name}")]);
        assert!(!(out + &err).contains("unknown there"));
    }
}

#[test]
fn a_rename_to_a_name_that_is_taken_is_refused() {
    let p = Project::new();
    p.write("a.toy", "def one\ndef three\n");
    p.write("b.toy", "def two\nuse one\nuse two\n");
    let (code, out, err) = p.run(&["rename", "a.toy:1:one", "two", "--apply"]);
    assert_eq!(code, 3, "{out}{err}");
    assert!(err.contains("nothing was changed: the name `two` is taken. `"), "{err}");
    assert_eq!(p.read("b.toy"), "def two\nuse one\nuse two\n");
    // The engine is back at what the files say, and another file's names are no matter.
    assert!(p.ok(&["refs", "a.toy:1:one"]).contains("b.toy\n  2:5"));
    p.ok(&["rename", "a.toy:2:three", "two2", "--apply"]);
    p.ok(&["rename", "a.toy:1:one", "four", "--apply"]);
    assert_eq!(p.read("b.toy"), "def two\nuse four\nuse two\n");
}

#[test]
fn another_worktree_inside_the_project_is_left_alone() {
    let p = Project::new();
    p.write("a.toy", "def one\n");
    p.write("b.toy", "use one\n");
    let git = |args: &[&str]| {
        let who = ["-c", "user.name=Toy", "-c", "user.email=toy@localhost", "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"];
        assert!(Command::new("git").args(who).args(args).current_dir(&p.root).output().unwrap().status.success());
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "one"]);
    git(&["worktree", "add", "-q", "trees/fix"]);
    let refs = p.ok(&["refs", "a.toy:1:one"]);
    assert!(refs.contains("b.toy") && !refs.contains("trees"), "{refs}");
    p.ok(&["rename", "a.toy:1:one", "two", "--apply"]);
    assert_eq!((p.read("b.toy"), p.read("trees/fix/b.toy")), ("use two\n".into(), "use one\n".into()));
    for at in ["trees/fix/a.toy:1:one", "trees/fix/a.toy#one", "trees/fix/a.toy:one"] {
        let (code, _, err) = p.run(&["refs", at]);
        assert_eq!(code, 3);
        assert!(err.contains("is in another worktree of this repository; ask in that one: `-C "), "{err}");
    }
    let there = p.ok(&["-C", "trees/fix", "refs", "a.toy:1:one"]);
    assert!(there.contains("b.toy"), "{there}");
}

#[test]
fn a_task_of_a_language_that_is_not_here_is_refused() {
    let p = Project::new();
    for file in ["toy.root", "a.toy", "b.toy"] {
        std::fs::remove_file(p.root.join(file)).unwrap();
    }
    for name in ["ask", "toy:ask"] {
        let (code, _, err) = p.run(&["run", name, "--", "a"]);
        assert_eq!(code, 1);
        assert!(err.contains("is for Toy, and there is none of it here"), "{err}");
    }
    p.write("a.toy", "");
    assert_eq!(p.ok(&["run", "ask", "--", "a"]), "a\n");
    std::fs::remove_file(p.root.join("a.toy")).unwrap();
    let manifest = p.dir.path().join("plugins/toy/plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(manifest, text.replace("engine = \"toy\"", "engine = \"toy\"\nanywhere = true")).unwrap();
    assert_eq!(p.ok(&["run", "ask", "--", "a"]), "a\n");
}

#[test]
fn a_wait_can_be_limited() {
    let p = Project::new();
    let (code, _, err) = p.run(&["run", "ask", "--within", "1", "--", "slowly"]);
    assert_eq!(code, 7);
    assert!(err.contains("ask again later"), "{err}");
    // The engine was not stopped by that.
    assert_eq!(p.ok(&["run", "ask", "--within", "20", "--", "a"]), "a\n");

    // Who waits for an engine that is still loading hears how far it is.
    p.write("c.toy", "def late\nuse late\n");
    let (code, _, err) = p.run(&["refs", "late", "--within", "1"]);
    assert_eq!(code, 7);
    assert!(err.contains("(Indexing: 1 of 2)"), "{err}");
    assert!(p.ok(&["status"]).contains("loading: \"Indexing: 1 of 2\""));
    assert!(p.ok(&["refs", "late"]).contains("c.toy"));
    assert!(!p.ok(&["status"]).contains("loading"));
}

#[test]
fn a_change_that_makes_the_engine_load_again_is_waited_for() {
    let p = Project::new();
    p.ok(&["check", "a.toy"]);
    std::thread::sleep(std::time::Duration::from_millis(300)); // quiet for long enough to count as ready
    p.write("slow.toy", "def slowly\nuse slowly\n");
    assert!(p.ok(&["refs", "slowly"]).contains("slow.toy"));
}

#[test]
fn a_program_is_debugged() {
    let p = Project::new();
    p.write("c.toy", "one\ntwo\nthree\nfour\n");
    let stopped = |at: usize, why: &str, code: &str, text: &str| format!("stopped at c.toy:{at} in main ({why})\n{code}Locals:\n  line = {text}\nCalls:\n  1. main  c.toy:{at}\n");
    let code = |at: usize| ["one", "two", "three", "four"].iter().enumerate().map(|(i, l)| format!("{} {:>4}  {l}\n", if i + 1 == at { '>' } else { ' ' }, i + 1)).collect::<String>();
    let first = p.ok(&["debug", "start", "--at", "c.toy:2", "--at", "c.toy:3 log line", "--", "toy", "c.toy"]);
    assert_eq!(first, format!("| ran one\n{}", stopped(2, "breakpoint", &code(2), "two")));
    assert_eq!(p.ok(&["debug", "eval", "x"]), "x at 2\n");
    // The program stays while other questions are asked.
    assert_eq!(p.ok(&["def", "one"]), "a.toy:1:5  def one\n");
    let next = p.ok(&["debug", "next"]);
    assert_eq!(next, format!("c.toy:3  line = three\n| ran two\n{}", stopped(3, "step", &code(3), "three")));
    assert_eq!(p.ok(&["debug", "clear", "c.toy:3"]), "breakpoint c.toy:2: reached\n");
    assert_eq!(p.ok(&["debug", "clear"]), "no breakpoints are left\n");
    assert_eq!(p.ok(&["debug", "continue"]), "| ran three\n| ran four\nended with exit code 0\n");
    let (code, _, err) = p.run(&["debug", "next"]);
    assert_eq!((code, err.contains("debug start")), (1, true), "{err}");
    let missed = p.ok(&["debug", "start", "--at", "a.toy:1", "--", "toy", "c.toy"]);
    assert!(missed.ends_with("ended with exit code 0\nbreakpoint a.toy:1: not reached\n"), "{missed}");
    assert_eq!(p.run(&["debug", "start", "--", "perl", "x"]).0, 4);
    assert_eq!(p.run(&["debug", "start", "--at", "c.toy:99", "--", "toy", "c.toy"]).0, 3);
}

#[test]
fn a_program_that_runs_already_is_debugged_and_let_go() {
    let p = Project::new();
    p.write("c.toy", "one\ntwo\nthree\n");
    let stop = p.ok(&["debug", "attach", "42", "--at", "c.toy:2"]);
    assert!(stop.starts_with("| ran one of 42\nstopped at c.toy:2 in main (breakpoint)\n"), "{stop}");
    assert_eq!(p.ok(&["debug", "stop"]), "let go; the program runs on\n");
    assert!(p.root.join("c.toy.runs-on").exists());
    // Another language could join as well, so without a breakpoint the program's name tells.
    let other = p.dir.path().join("plugins/other");
    std::fs::create_dir_all(&other).unwrap();
    let tool = toml_str(&toy_engine_bin().display().to_string());
    let manifest = |programs: &str| {
        format!(
            "schema = 1\nid = \"other\"\nname = \"Other\"\nversion = \"1\"\n[[debugger]]\nid = \"other\"\ncommand = [{tool}, \"--tool\", \"false\"]\nprograms = [{programs}]\nfiles = [\"other\"]\nlaunch = {{}}\nattach = {{}}\n"
        )
    };
    let mut runs = Command::new(toy_engine_bin()).args(["--tool", "sleep", "60"]).spawn().unwrap();
    let pid = runs.id().to_string();
    std::fs::write(other.join("plugin.toml"), manifest("")).unwrap();
    assert!(p.run(&["debug", "attach", &pid]).2.contains("give a breakpoint"));
    std::fs::write(other.join("plugin.toml"), manifest("\"toy_engine\"")).unwrap();
    let why = p.run(&["debug", "attach", &pid]).2;
    assert!(!why.contains("give a breakpoint"), "{why}");
    runs.kill().unwrap();
    runs.wait().unwrap();
    assert!(p.ok(&["debug", "start", "--at", "c.toy:2", "--", "toy", "c.toy"]).contains("c.toy:2"));
    p.write("c.toy.runs-on", "still there");
    p.ok(&["debug", "stop"]);
    assert_eq!(p.read("c.toy.runs-on"), "still there");
    // The reason comes at once, not when the wait for the debugger ends.
    let asked = std::time::Instant::now();
    let (code, _, err) = p.run(&["debug", "attach", "404", "--at", "c.toy:2"]);
    assert_eq!((code, err.contains("no such toy")), (1, true), "{err}");
    assert!(asked.elapsed().as_secs() < 15, "{:?}", asked.elapsed());
}

#[test]
fn a_running_program_can_be_paused_and_stopped() {
    let p = Project::new();
    p.write("c.toy", "sleep\ntwo\nsleep\nfour\n");
    let start = p.ok(&["debug", "start", "--timeout", "1", "--", "toy", "c.toy"]);
    assert_eq!(start, "| ran sleep\nstill running; `debug wait` waits on, `debug pause` stops it\n");
    assert_eq!(p.run(&["debug", "next"]).0, 3);
    assert!(p.ok(&["debug", "pause"]).starts_with("stopped at c.toy:2 in main (pause)\n"));
    // Stopping ends it even while someone waits for it.
    let begin = std::time::Instant::now();
    let waiting = p.command(&["debug", "continue", "--timeout", "60"]).stdout(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(p.ok(&["debug", "stop"]), "stopped by you\n");
    waiting.wait_with_output().unwrap();
    assert!(begin.elapsed().as_secs() < 20);
}

#[test]
fn a_killed_engine_is_started_again() {
    let p = Project::new();
    p.ok(&["def", "one"]);
    let v: Value = serde_json::from_str(&p.ok(&["status", "--json"])).unwrap();
    let pid = v["engines"][0]["pid"].as_u64().unwrap() as u32;
    kill_pid(pid, true);
    let begin = Instant::now();
    while semadex::platform::process_alive(pid) {
        assert!(begin.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    }
    p.ok(&["def", "one"]);
}

#[test]
fn stop_ends_an_engine_that_is_at_work() {
    let p = Project::new();
    p.ok(&["def", "one"]);
    let v: Value = serde_json::from_str(&p.ok(&["status", "--json"])).unwrap();
    let daemon_pid = v["pid"].as_u64().unwrap() as u32;
    let pid = v["engines"][0]["pid"].as_u64().unwrap() as u32;
    assert!(semadex::platform::process_alive(pid));
    // Synchronize via a marker written by the engine once the request is in flight (no fixed sleep).
    let marker = p.dir.path().join("in-flight.started");
    let asked = p
        .command(&["run", "ask", "--", "wait", marker.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_file(&marker, Duration::from_secs(15));
    p.ok(&["stop"]);
    let begin = Instant::now();
    while semadex::platform::process_alive(pid) {
        assert!(begin.elapsed() < Duration::from_secs(10), "engine {pid} still alive after stop");
        std::thread::sleep(Duration::from_millis(10));
    }
    // It doesn't start everything again.
    let asked = asked.wait_with_output().unwrap();
    assert!(!asked.status.success());
    let stderr = String::from_utf8(asked.stderr).unwrap();
    assert!(stderr.contains("stopped by `semadex stop`"), "{stderr}");
    assert_eq!(p.ok(&["stop"]), "nothing was running\n");
    // Stopping and restarting the daemon works cleanly and produces a new daemon PID.
    assert_eq!(p.ok(&["refs", "one"]), "b.toy\n  2:5  use one\n");
    let v2: Value = serde_json::from_str(&p.ok(&["status", "--json"])).unwrap();
    let restarted_pid = v2["pid"].as_u64().unwrap() as u32;
    assert_ne!(restarted_pid, daemon_pid);
}

#[test]
fn an_engine_that_is_not_installed_leaves_the_others_working() {
    let p = Project::new();
    let dir = p.dir.path().join("plugins/absent");
    std::fs::create_dir(&dir).unwrap();
    let manifest = "schema = 1\nid = 'absent'\nname = 'Absent'\nversion = '1'\n[[engine]]\nid = 'absent'\ncommand = ['{plugin}/none']\nlanguages = { zzz = 'zzz' }\n";
    std::fs::write(dir.join("plugin.toml"), manifest).unwrap();
    p.write("stray.zzz", "");
    assert_eq!(p.ok(&["def", "one"]), "a.toy:1:5  def one\n");
    assert!(p.ok(&["search", "one"]).contains("\nnote: could not start engine `absent`"));
    let (code, _, err) = p.run(&["def", "nothing"]);
    assert_eq!(code, 1);
    assert!(err.contains("could not start engine `absent`"), "{err}");
    assert!(p.ok(&["check", "--all"]).contains("1 file has no working plugin"));
    // One that can't be read is named, too.
    std::fs::write(dir.join("plugin.toml"), manifest.replace("schema = 1", "schema = 1\nnews = 2")).unwrap();
    p.ok(&["stop"]);
    let (_, _, err) = p.run(&["outline", "stray.zzz"]);
    assert!(err.contains("a plugin can't be read") && err.contains("unknown field `news`"), "{err}");
}

#[test]
fn a_long_outline_counts_what_functions_have_inside() {
    let p = Project::new();
    let text = |n: usize| "def big\n".to_owned() + &(1..n).map(|i| format!("def f{i}\n")).collect::<String>();
    p.write("short.toy", &text(3));
    assert_eq!(p.ok(&["outline", "short.toy"]).lines().count(), 3 + 2);
    p.write("long.toy", &text(80));
    let out = p.ok(&["outline", "long.toy"]);
    assert_eq!((out.lines().next(), out.lines().count()), (Some("1 function big  (+79 inside)"), 80));
    assert_eq!(p.ok(&["outline", "long.toy", "--limit", "0"]).lines().count(), 80 + 79);
    assert_eq!(p.ok(&["outline", "./long.toy#big"]).lines().count(), 1 + 79);
}

#[test]
fn many_first_queries_share_one_daemon() {
    let p = Project::new();
    let all: Vec<_> = (0..8).map(|_| p.command(&["status", "--json"]).stdout(Stdio::piped()).spawn().unwrap()).collect();
    let pids: std::collections::BTreeSet<String> = all
        .into_iter()
        .map(|c| serde_json::from_slice::<Value>(&c.wait_with_output().unwrap().stdout).unwrap()["pid"].to_string())
        .collect();
    assert_eq!(pids.len(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn an_upgrade_ends_the_old_daemon_and_running_mcp_servers_go_on() {
    let p = Project::new();
    let exe = p.dir.path().join("semadex");
    let install = || {
        // Not by this process: programs that other tests start meanwhile would hold the file open for writing, and it
        // could not be run.
        assert!(Command::new("cp").arg(env!("CARGO_BIN_EXE_semadex")).arg(exe.with_extension("new")).status().unwrap().success());
        std::fs::rename(exe.with_extension("new"), &exe).unwrap();
    };
    install();
    let like = p.command(&["mcp"]);
    let mut c = Command::new(&exe);
    c.args(like.get_args()).current_dir(&p.root).envs(like.get_envs().filter_map(|(k, v)| Some((k, v?))));
    // Engines are looked at every quarter of this.
    let mut c = c.env("SEMADEX_IDLE_SECS", "8").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut input = c.stdin.take().unwrap();
    let mut output = std::io::BufRead::lines(std::io::BufReader::new(c.stdout.take().unwrap()));
    let mut ask = || {
        let arguments = json!({"at": "one", "what": "def"});
        let m = json!({"id": 1, "method": "tools/call", "params": {"name": "inspect", "arguments": arguments}});
        writeln!(input, "{m}").unwrap();
        output.next().unwrap().unwrap()
    };
    let sockets = || -> Vec<PathBuf> {
        let run = std::fs::read_dir(p.dir.path().join("run/semadex")).unwrap();
        run.flatten().map(|e| e.path()).filter(|f| f.extension().is_some_and(|x| x == "sock")).collect()
    };
    assert!(ask().contains("a.toy:1:5  def one"));
    let old = sockets();
    assert_eq!(old.len(), 1);
    install();
    assert!(ask().contains("a.toy:1:5  def one"));
    let begin = std::time::Instant::now();
    while old[0].exists() {
        assert!(begin.elapsed().as_secs() < 6, "the old daemon is still there");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    drop(input);
    c.wait().unwrap();
}

#[test]
fn mcp_offers_the_same_answers() {
    let p = Project::new();
    let mut c = p.command(&["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut input = c.stdin.take().unwrap();
    for m in [
        json!({"id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
        json!({"method": "notifications/initialized"}),
        json!({"id": 2, "method": "tools/list"}),
        json!({"id": 3, "method": "tools/call", "params": {"name": "inspect", "arguments": {"at": "one", "what": "def"}}}),
        json!({"id": 4, "method": "tools/call", "params": {"name": "related", "arguments": {"at": "one", "what": "refs"}}}),
        json!({"id": 5, "method": "tools/call", "params": {"name": "inspect", "arguments": {"at": "one", "what": "stop"}}}),
    ] {
        writeln!(input, "{m}").unwrap();
    }
    drop(input);
    let out = String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap();
    let mut replies: Vec<Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    replies.sort_by_key(|r| r["id"].as_u64());
    assert_eq!(replies.len(), 5);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(replies[2]["result"]["content"][0]["text"], "a.toy:1:5  def one");
    assert_eq!(replies[3]["result"]["content"][0]["text"], "b.toy\n  2:5  use one");
    assert_eq!(replies[4]["result"]["isError"], true);
}

/// Adds a second language, `.tic`, whose names the first one can use.
fn with_two_languages() -> Project {
    let p = Project::new();
    let manifest = p.dir.path().join("plugins/toy/plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    let engine = text.lines().find(|l| l.starts_with("command")).unwrap().trim_end_matches(']');
    let stubs = "initialization-options = { stubs = \"{stubs}\" }\nstubs = { from = \"tic\", request = \"toy/stubs\", files = [\"tic\"] }";
    let text = text.replacen("roots =", &format!("{stubs}\nroots ="), 1);
    let tic = format!("[[engine]]\nid = \"tic\"\n{engine}, \"tic\"]\nlanguages = {{ tic = \"tic\" }}\nroots = [\"toy.root\"]\n");
    std::fs::write(&manifest, text + &tic).unwrap();
    p.write("c.tic", "def three\ndef four\nuse three\n");
    p.write("d.toy", "use three\n");
    p
}

#[test]
fn shared_extensions_need_a_root() {
    let p = with_two_languages();
    let manifest = p.dir.path().join("plugins/toy/plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, text.replace("languages = { tic", "shared = [\"tic\"]\nlanguages = { tic")).unwrap();
    assert!(p.ok(&["outline", "c.tic"]).contains("three"));
    std::fs::remove_file(p.root.join("toy.root")).unwrap();
    assert!(p.run(&["outline", "c.tic"]).2.contains("no installed plugin handles c.tic"));
}

#[test]
fn some_files_are_only_checked() {
    let p = with_two_languages();
    let manifest = p.dir.path().join("plugins/toy/plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, text.replacen("roots =", "checks = [\"raw\"]\nroots =", 1)).unwrap();
    p.write("e.raw", "use nowhere\n");
    for args in [&["check", "e.raw"][..], &["check", "--all"], &["check", "."]] {
        assert!(p.run(args).1.contains("e.raw:1:5: error: `nowhere` is not declared"), "{args:?}: {:?}", p.run(args));
    }
    assert!(p.run(&["outline", "e.raw"]).2.contains("no installed plugin handles e.raw"));
    std::fs::remove_file(p.root.join("toy.root")).unwrap();
    assert!(!p.run(&["check", "--all"]).1.contains("e.raw"));
}

#[test]
fn names_in_data_can_hold_anything() {
    let p = Project::new();
    p.write("n.toy", "def test\ndef test:unit\ndef @a/b\nuse test:unit\n");
    for (name, line) in [("n.toy#test", 1), ("n.toy#test:unit", 2), ("n.toy#@a/b", 3), ("n.toy:4:test:unit", 2)] {
        assert!(p.ok(&["def", name]).starts_with(&format!("n.toy:{line}:5")), "{name}: {:?}", p.run(&["def", name]));
    }
}

#[test]
fn one_engine_can_serve_all_roots() {
    let p = Project::new();
    std::fs::remove_file(p.root.join("toy.root")).unwrap();
    for dir in ["parts/lib", "parts/app"] {
        std::fs::create_dir_all(p.root.join(dir)).unwrap();
        p.write(&format!("{dir}/toy.root"), "");
    }
    let users = |p: &Project| {
        // The toy engine hears of files in inner folders only when they change.
        p.write("parts/lib/l.toy", "def before\n");
        p.write("parts/app/a.toy", "use before\n");
        p.ok(&["outline", "parts/lib/l.toy"]);
        p.write("parts/lib/l.toy", "def shared\n");
        p.write("parts/app/a.toy", "use shared\n");
        p.run(&["refs", "parts/lib/l.toy:1:shared"]).1
    };
    assert_eq!(users(&p), "");
    p.ok(&["stop"]);
    let manifest = p.dir.path().join("plugins/toy/plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, text.replacen("roots =", "together = true\nroots =", 1)).unwrap();
    assert_eq!(users(&p), "parts/app/a.toy\n  1:5  use shared\n");
}

#[test]
fn two_languages_see_each_other() {
    let p = with_two_languages();
    assert!(p.ok(&["check", "d.toy"]).starts_with("0 errors"));
    assert_eq!(p.ok(&["def", "d.toy:1:three"]), "c.tic:1:5  def three\n");
    assert_eq!(p.ok(&["refs", "c.tic:1:three"]), "c.tic\n  3:5  use three\nd.toy\n  1:5  use three\n");
    p.ok(&["rename", "c.tic:1:three", "tree", "--apply"]);
    assert_eq!((p.read("c.tic"), p.read("d.toy")), ("def tree\ndef four\nuse tree\n".into(), "use tree\n".into()));
    // What the other language no longer has is an error in this one.
    p.write("c.tic", "def four\n");
    assert!(p.run(&["check", "d.toy"]).1.contains("`tree` is not declared"));
}

#[test]
fn a_package_moves_with_its_folders_in_every_source_root() {
    let p = Project::new();
    let manifest = p.dir.path().join("plugins/toy/plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, text.replacen("roots =", "packages = true\nroots =", 1)).unwrap();
    for (dir, package) in [("main/shop/cart", "shop.cart"), ("test/shop/cart", "shop.cart"), ("test/shop/cart/big", "shop.cart.big"), ("main/shop/cartoon", "shop.cartoon")] {
        std::fs::create_dir_all(p.root.join(dir)).unwrap();
        p.write(&format!("{dir}/x.toy"), &format!("package {package}\n"));
    }
    assert!(p.run(&["rename", "shop.cart", "shop.cartoon"]).2.contains("main/shop/cartoon already exists"));
    p.ok(&["rename", "main/shop/cart/x.toy:1:cart", "basket", "--apply"]);
    let has = |f: &str| p.root.join(f).exists();
    assert!(has("main/shop/basket/x.toy") && has("test/shop/basket/big/x.toy") && has("main/shop/cartoon/x.toy"));
    assert!(!has("main/shop/cart") && !has("test/shop/cart"));
    // The engine would have changed these.
    for (file, package) in [("main/shop/basket/x.toy", "shop.basket"), ("test/shop/basket/x.toy", "shop.basket"), ("test/shop/basket/big/x.toy", "shop.basket.big")] {
        p.write(file, &format!("package {package}\n"));
    }
    // On a part of the name it is the package around.
    p.ok(&["rename", "main/shop/basket/x.toy:1:shop", "store.all", "--apply"]);
    assert!(has("test/store/all/basket/big/x.toy") && has("main/store/all/cartoon/x.toy"));
    p.write("a.toy", "package shop.lost\n");
    let (code, _, err) = p.run(&["rename", "shop.lost", "found"]);
    assert_eq!(code, 3);
    assert!(err.contains("a.toy says `package shop.lost` but is not in a folder of that name"), "{err}");
}

#[test]
fn plugins_come_from_a_release_an_archive_or_a_folder() {
    let p = Project::new();
    let base = semadex::platform::canonical(p.dir.path()).unwrap();
    let release = base.join("release");
    std::fs::create_dir_all(&release).unwrap();
    let src = base.join("new").join("go");
    std::fs::create_dir_all(src.join("bin")).unwrap();
    let bin_name = format!("e{}", std::env::consts::EXE_SUFFIX);
    std::fs::write(src.join("bin").join(&bin_name), "#!/bin/sh\n").unwrap();
    std::fs::write(
        src.join("plugin.toml"),
        "schema=1\nid=\"go\"\nname=\"Go\"\nversion=\"2\"\n[[engine]]\nid=\"go\"\ncommand=[\"{plugin}/bin/e\"]\nlanguages={go=\"go\"}\n",
    )
    .unwrap();
    let ext = if cfg!(windows) { "zip" } else { "tar.gz" };
    let archive = format!("semadex-plugin-go-{}-{}.{ext}", std::env::consts::ARCH, std::env::consts::OS);
    let archive_path = release.join(&archive);
    if cfg!(windows) {
        write_zip(&archive_path, "go", &src);
    } else {
        write_tar_gz(&archive_path, "go", &src);
    }
    std::fs::write(release.join("SHA256SUMS"), format!("{}  {archive}\n", sha256_hex(&archive_path))).unwrap();
    // A program away from this checkout, which has plugins of its own.
    let program = base.join("bin").join(format!("semadex{}", std::env::consts::EXE_SUFFIX));
    copy_executable(Path::new(env!("CARGO_BIN_EXE_semadex")), &program);
    let run = |args: &[&str]| {
        let like = p.command(args);
        let mut c = Command::new(&program);
        c.args(args).current_dir(like.get_current_dir().unwrap());
        c.envs(like.get_envs().filter_map(|(k, v)| Some((k, v?))));
        c.env("SEMADEX_PLUGINS_URL", semadex::text::uri(&release));
        let o = c.output().unwrap();
        (o.status.code().unwrap(), String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).into_owned())
    };
    p.write("a.go", "package a\n");
    let (code, out) = run(&["outline", "a.go"]);
    assert!(code == 4 && out.contains("`semadex plugin install go`"), "{out}");
    let to = base.join("none").join("semadex").join("plugins").join("go");
    assert_eq!(run(&["plugin", "install", "go"]), (0, format!("installed go 2 in {}\n", to.display())));
    assert!(to.join("bin").join(&bin_name).is_file());
    let (_, list) = run(&["plugin", "list"]);
    assert!(list.contains(&format!("go 2  Go: go  {}\n", to.display())), "{list}");
    // A folder replaces it, and what doesn't work leaves it alone.
    let manifest = std::fs::read_to_string(src.join("plugin.toml")).unwrap();
    std::fs::write(src.join("plugin.toml"), manifest.replace("version=\"2\"", "version=\"3\"")).unwrap();
    assert!(run(&["plugin", "install", "../new/go"]).1.starts_with("installed go 3, was 2 in "));
    let mut broken = std::fs::read(&archive_path).unwrap();
    broken.extend_from_slice(b"more\n");
    std::fs::write(&archive_path, broken).unwrap();
    std::fs::remove_file(src.join("bin").join(&bin_name)).unwrap();
    let (code, out) = run(&["plugin", "install", "go"]);
    assert!(code == 5 && out.contains("nothing was installed"), "{out}");
    let (code, out) = run(&["plugin", "install", "../new/go"]);
    assert!(code == 3 && out.replace('\\', "/").contains("lacks its program bin/e"), "{out}");
    let (code, out) = run(&["plugin", "install", "rust"]);
    assert!(code == 1 && out.contains("no plugin `rust`; there: go"), "{out}");
    assert!(run(&["plugin", "list"]).1.contains("go 3  Go"));
    assert_eq!(run(&["plugin", "remove", "go"]).0, 0);
    let (code, out) = run(&["plugin", "remove", "toy"]);
    assert!(code == 3 && out.contains("was not installed by"), "{out}");
    let left: Vec<_> = std::fs::read_dir(to.parent().unwrap()).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn plugins_of_others_come_from_the_releases_of_their_repository() {
    let p = Project::new();
    let base = semadex::platform::canonical(p.dir.path()).unwrap();
    let system = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    // `make REPOSITORY ID VERSION RELEASE SYSTEM`, in the shape of GitHub's addresses.
    let make = |repo: &str, id: &str, version: &str, release: &str, system: &str| {
        let to = base.join("hub").join(repo).join("releases").join(release);
        std::fs::create_dir_all(&to).unwrap();
        let src = base.join("stage").join(format!("{repo}-{release}-{id}-{system}").replace('/', "_"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("plugin.toml"),
            format!("schema=1\nid=\"{id}\"\nname=\"C\"\nversion=\"{version}\"\n[[engine]]\nid=\"{id}\"\ncommand=[\"clangd\"]\nlanguages={{c=\"c\"}}\n"),
        )
        .unwrap();
        let archive = to.join(format!("semadex-plugin-{id}-{system}.tar.gz"));
        write_tar_gz(&archive, id, &src);
        let mut sums = String::new();
        let mut entries: Vec<_> = std::fs::read_dir(&to)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(".tar.gz")))
            .collect();
        entries.sort();
        for f in entries {
            sums += &format!("{}  {}\n", sha256_hex(&f), f.file_name().unwrap().to_string_lossy());
        }
        std::fs::write(to.join("SHA256SUMS"), sums).unwrap();
    };
    let run = |args: &[&str]| {
        let mut c = p.command(args);
        let o = c.env("SEMADEX_GITHUB_URL", semadex::text::uri(&base.join("hub"))).output().unwrap();
        (o.status.code().unwrap(), String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).into_owned())
    };
    make("some/c", "c", "1", "download/v1", "any");
    make("some/c", "c", "2", "latest/download", "any");
    make("some/c", "c", "3", "latest/download", &system);
    let to = base.join("none").join("semadex").join("plugins").join("c");
    assert_eq!(run(&["plugin", "install", "some/c@v1"]), (0, format!("installed c 1 from some/c in {}\n", to.display())));
    // The latest, and the archive that is made for this system.
    assert_eq!(run(&["plugin", "install", "some/c"]), (0, format!("installed c 3 from some/c, was 1 in {}\n", to.display())));
    assert!(run(&["plugin", "list"]).1.contains("  from some/c\n"));

    // Someone else's of the same id doesn't take its place unasked.
    make("other/c", "c", "9", "latest/download", "any");
    let (code, out) = run(&["plugin", "install", "other/c"]);
    assert!(code == 3 && out.contains("another `c` from some/c is in") && out.contains("--replace"), "{out}");
    assert!(run(&["plugin", "install", "other/c", "--replace"]).1.starts_with("installed c 9 from other/c, was 3 in"));
    make("other/go", "go", "1", "latest/download", "any");
    let (code, out) = run(&["plugin", "install", "other/go"]);
    assert!(code == 3 && out.contains("other/go calls its plugin `go`, and "), "{out}");

    // Without checksums there is a word about it; with wrong ones nothing is installed.
    std::fs::remove_file(base.join("hub/other/c/releases/latest/download/SHA256SUMS")).unwrap();
    let api_dir = base.join("hub/api/v3/repos/other/c/releases");
    std::fs::create_dir_all(&api_dir).unwrap();
    std::fs::write(api_dir.join("latest"), r#"{"assets": [{"name": "semadex-plugin-c-any.tar.gz"}]}"#).unwrap();
    let v1_archive = base.join("hub/some/c/releases/download/v1/semadex-plugin-c-any.tar.gz");
    let mut bad = std::fs::read(&v1_archive).unwrap();
    bad.extend_from_slice(b"more\n");
    std::fs::write(&v1_archive, bad).unwrap();
    let (code, out) = run(&["plugin", "install", "other/c"]);
    assert!(code == 0 && out.contains("note: the download was not checked: the release has no SHA256SUMS"), "{out}");
    let (code, out) = run(&["plugin", "install", "some/c@v1"]);
    assert!(code == 5 && out.contains("the checksum is"), "{out}");
    make("some/two", "a", "1", "latest/download", "any");
    make("some/two", "b", "1", "latest/download", "any");
    let (code, out) = run(&["plugin", "install", "some/two"]);
    assert!(code == 3 && out.contains("several plugins"), "{out}");
    make("some/far", "a", "1", "latest/download", "z80-cpm");
    let (code, out) = run(&["plugin", "install", "some/far"]);
    assert!(code == 1 && out.contains("has nothing for") && out.contains("semadex-plugin-a-z80-cpm.tar.gz"), "{out}");
    let (code, out) = run(&["plugin", "install", "no/body"]);
    assert!(code == 5 && out.contains("no release of no/body"), "{out}");
}

#[test]
fn an_agent_gets_a_skill_that_stays_up_to_date() {
    let p = Project::new();
    std::fs::create_dir(p.dir.path().join("home")).unwrap();
    let printed = p.ok(&["skill"]);
    assert!(printed.starts_with("---\nname: semadex\n") && printed.contains("- `ask` WORDS: asks the engine"), "{printed}");
    let out = p.ok(&["setup", "claude-code", "codex", "cursor"]);
    assert!(out.replace('\\', "/").contains(".claude/skills/semadex\n") && out.contains("restart the agent"), "{out}");
    let (skill, toy) = (".agents/skills/semadex/SKILL.md", ".agents/skills/semadex/references/toy.md");
    assert_eq!(p.read(skill) + "\n" + &p.read(toy), printed);
    assert!(!p.ok(&["setup", "claude-code", "codex", "cursor"]).contains("now"));

    // A change of a plugin gets into it with the next question.
    let until = |done: &dyn Fn() -> bool| {
        let begin = std::time::Instant::now();
        while !done() {
            assert!(begin.elapsed().as_secs() < 10);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    let manifest = p.dir.path().join("plugins/toy/plugin.toml");
    let change = |from: &str, to: &str| std::fs::write(&manifest, std::fs::read_to_string(&manifest).unwrap().replace(from, to)).unwrap();
    change("asks the engine", "asks the engine twice");
    p.ok(&["def", "one"]);
    until(&|| p.read(toy).contains("twice"));

    // What a newer version wrote stays, and so does what somebody took over.
    p.write(toy, &p.read(toy).replace("toy 1", "toy 9").replace("twice", "never"));
    p.write(".claude/skills/semadex/SKILL.md", "my own\n");
    let out = p.ok(&["setup", "claude-code", "codex"]);
    assert!(out.contains("is not from semadex and stays"), "{out}");
    assert!(p.read(toy).contains("never"));
    assert_eq!(p.read(".claude/skills/semadex/SKILL.md"), "my own\n");

    // Agents share a copy, so it goes with the last. Copilot reads the list of Claude Code.
    p.ok(&["setup", "codex", "cursor", "--remove"]);
    assert!(p.root.join(skill).exists());
    p.ok(&["setup", "claude-code", "--remove"]);
    assert_eq!(p.read(".claude/skills/semadex/SKILL.md"), "my own\n");
    assert!(!p.root.join(".agents/skills/semadex").exists());
    // None is written where there was none.
    change("twice", "thrice");
    p.ok(&["def", "one"]);
    p.ok(&["setup", "codex", "--no-skill"]);
    assert!(!p.root.join(".agents/skills/semadex").exists());

    // For the user, and for an agent that semadex doesn't know.
    p.ok(&["setup", "codex", "--user"]);
    assert!(p.dir.path().join("home/.agents/skills/semadex/references/toy.md").exists());
    assert!(p.ok(&["skill", "other"]).starts_with("wrote "));
    assert!(p.ok(&["skill", "other"]).starts_with("up to date: "));
    assert!(p.root.join("other/semadex/SKILL.md").exists());
}

#[test]
fn what_changed_is_known_before_the_first_commit() {
    let p = Project::new();
    let (_, _, err) = p.run(&["check", "--changed"]);
    assert!(err.contains("is in no git repository") && !err.contains("usage:"), "{err}");
    assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&p.root).status().unwrap().success());
    let all = p.run(&["check", "--all"]).1;
    assert_eq!(p.run(&["check", "--changed"]).1, all);
    assert!(std::process::Command::new("git").args(["add", "a.toy"]).current_dir(&p.root).status().unwrap().success());
    assert_eq!(p.run(&["check", "--changed"]).1, all);
}

#[test]
fn a_task_asked_for_in_a_folder_is_that_of_its_project() {
    let p = Project::new();
    let other = p.dir.path().join("plugins/other");
    std::fs::create_dir_all(&other).unwrap();
    let tool = toml_str(&toy_engine_bin().display().to_string());
    let task = |name: &str| format!("[[task]]\nname = \"{name}\"\nwhen = \"other.toml\"\nshow = true\ncommand = [{tool}, \"--tool\", \"echo\", \"other {name}\"]\n");
    let manifest = format!(
        "schema = 1\nid = \"other\"\nname = \"Other\"\nversion = \"1\"\n[[engine]]\nid = \"other\"\ncommand = [{tool}, \"--tool\", \"false\"]\nlanguages = {{ other = \"other\" }}\nroots = [\"other.toml\"]\n{}{}",
        task("build"),
        task("test")
    );
    std::fs::write(other.join("plugin.toml"), &manifest).unwrap();
    std::fs::create_dir_all(p.root.join("svc/deep")).unwrap();
    p.write("svc/other.toml", "");
    let (code, _, err) = p.run(&["run", "build"]);
    assert!(code == 1 && err.contains("the root has no task `build`; folders do: svc:build"), "{err}");
    assert!(p.ok(&["tasks"]).ends_with("run as `svc:build`:\nsvc  build, test\n"));
    // The root has a `test` of its own, which is not what is meant here.
    let inside = |task: &str| p.ok(&["--project", "svc/deep", "run", task]);
    assert!(inside("build").starts_with("other build\nsvc:build ok in "));
    assert!(inside("test").starts_with("other test\nsvc:test ok in "));
    assert!(p.run(&["run", "test"]).1.contains("a.toy:1"));
    // A project below one of the same language is its own, unless the outer one says that it is a part.
    p.write("other.toml", "");
    assert!(inside("test").starts_with("other test\nsvc:test ok in "));
    std::fs::write(other.join("plugin.toml"), manifest.replace("roots =", "whole = [\"other.toml: [parts]\"]\nroots =")).unwrap();
    assert!(inside("test").starts_with("other test\nsvc:test ok in "));
    p.write("other.toml", "[parts]\n");
    assert!(inside("test").starts_with("other test\ntest ok in "));
    assert!(!p.ok(&["tasks"]).contains("svc"));
}

#[test]
fn a_task_that_hangs_can_be_stopped_and_shows_what_it_printed() {
    let p = Project::new();
    let other = p.dir.path().join("plugins/other");
    std::fs::create_dir_all(&other).unwrap();
    let tool = toml_str(&toy_engine_bin().display().to_string());
    let manifest = format!(
        "schema = 1\nid = \"other\"\nname = \"Other\"\nversion = \"1\"\n[[task]]\nname = \"hang\"\ncommand = [{tool}, \"--tool\", \"hang\", \"test one\"]\n"
    );
    std::fs::write(other.join("plugin.toml"), manifest).unwrap();
    let begin = std::time::Instant::now();
    let (code, out, _) = p.run(&["run", "hang", "--within", "1"]);
    assert!(code == 1 && out.starts_with("test one\nhang was stopped, since its time was over, in "), "{out}");
    assert!(begin.elapsed().as_secs() < 20);
}

#[test]
fn projects_that_depend_on_the_one_asked_about_are_asked_too() {
    let p = Project::new();
    std::fs::remove_file(p.root.join("toy.root")).unwrap();
    let project = |dir: &str, root: &str| {
        std::fs::create_dir(p.root.join(dir)).unwrap();
        p.write(&format!("{dir}/toy.root"), root);
        p.write(&format!("{dir}/u.toy"), "use thing\n");
    };
    project("core", "name = \"the-core\"\n");
    p.write("core/a.toy", "def thing\n");
    project("app", "needs ../core\n");
    project("alone", "");
    let refs = p.ok(&["refs", "core/a.toy:1:thing"]);
    assert_eq!(refs, "app/u.toy\n  1:5  use thing\ncore/u.toy\n  1:5  use thing\n");
    let renamed = p.ok(&["rename", "core/a.toy:1:thing", "other", "--apply"]);
    assert!(renamed.contains("changed app/u.toy") && renamed.contains("changed core/a.toy") && !renamed.contains("alone"), "{renamed}");
    assert_eq!((p.read("app/u.toy"), p.read("alone/u.toy")), ("use other\n".into(), "use thing\n".into()));

    // Its engine hears of what changes in the project it uses.
    assert!(p.ok(&["check", "app"]).starts_with("0 errors"));
    p.write("core/a.toy", "def thing\n");
    let (code, out, _) = p.run(&["check", "app"]);
    assert!(code == 1 && out.starts_with("app/u.toy:1:5: error"), "{out}");

    // Not so many that they fill the memory: the rest is named.
    p.write("core/a.toy", "def thing\n");
    (0..7).for_each(|i| project(&format!("p{i}"), "needs the-core\n"));
    let refs = p.ok(&["refs", "core/a.toy:1:thing"]);
    assert!(refs.ends_with("note: the name also stands in a file of other projects here that depend on this one, which this doesn't cover: p6/u.toy\n"), "{refs}");
}

#[test]
fn a_place_without_a_symbol_is_no_unused_symbol() {
    let p = Project::new();
    p.write("a.toy", "def lonely\n\n");
    assert_eq!(p.run(&["refs", "a.toy:1:lonely"]).2, "`a.toy:1:lonely` is not used\n");
    assert_eq!(p.run(&["refs", "a.toy:2:1"]).2, "the engine knows no symbol at `a.toy:2:1`, an empty line\n");
}

#[test]
fn an_outline_of_very_many_declarations_stops() {
    let p = Project::new();
    p.write("a.toy", &(0..400).map(|i| format!("def f{i}\n")).collect::<String>());
    let short = p.ok(&["outline", "a.toy"]);
    assert_eq!(short.lines().count(), 301);
    assert!(short.ends_with("not all of the 400 declarations; `a.toy#NAME` shows what is in one, --limit 0 all\n"), "{short}");
    assert_eq!(p.ok(&["outline", "a.toy", "--limit", "0"]).lines().count(), 400);
}

#[test]
fn errors_are_told_in_files_that_still_say_the_old_name() {
    let p = Project::new();
    let plugin = p.dir.path().join("plugins/toy/plugin.toml");
    let text = std::fs::read_to_string(&plugin).unwrap();
    std::fs::write(&plugin, text.replace("roots =", "env = { TOY_PLAIN = '1' }\nroots =")).unwrap();
    p.write("shared.toy", "def lent\n");
    p.write("other.toy", "def shared\nuse lent\n");
    p.write("more.toy", "use lent\n");
    let out = p.ok(&["rename", "shared.toy", "shared.txt", "--apply"]);
    assert!(out.contains("\n1 new error:\nother.toy:2:5: error: `lent` is not declared"), "{out}");
    (0..21).for_each(|i| p.write(&format!("u{i}.toy"), "use shared\n"));
    let out = p.ok(&["rename", "other.toy:1:shared", "common", "--apply"]);
    assert!(out.ends_with("note: so many files changed that they weren't looked at for new errors; `check --all` does it\n"), "{out}");
}

#[test]
fn a_folder_without_source_says_so() {
    let p = Project::new();
    let empty = semadex::platform::canonical(p.dir.path()).unwrap().join("empty");
    std::fs::create_dir_all(empty.join(".git")).unwrap();
    let at = empty.to_str().unwrap();
    let (code, _, told) = p.run(&["search", "thing", "-C", at]);
    assert!(code == 4 && told.starts_with("there is no source file here of Toy, ") && told.ends_with(&format!("; the folder is {at}\n")), "{told}");
    p.run(&["stop", "-C", at]);
}

#[test]
fn a_change_tells_the_warnings_it_brings() {
    let p = Project::new();
    let plugin = p.dir.path().join("plugins/toy/plugin.toml");
    let text = std::fs::read_to_string(&plugin).unwrap();
    std::fs::write(&plugin, text.replace("roots =", "env = { TOY_PLAIN = '1' }\nroots =")).unwrap();
    p.write("shared.toy", "def lent\n");
    p.write("soft.toy", "def shared\nuse gone\nuse lent\n");
    let out = p.ok(&["rename", "shared.toy", "shared.txt", "--apply"]);
    assert!(out.contains("\nno new errors\n1 new warning:\nsoft.toy:3:5: warning: `lent` is not declared"), "{out}");
    p.write("shared.toy", "def lent\n");
    p.write("soft.toy", &format!("def shared\n{}", "use lent\n".repeat(7)));
    let out = p.ok(&["rename", "shared.toy", "away.txt", "--apply"]);
    assert!(out.contains("\n7 new warnings:\n") && out.ends_with("\nand 2 more; `check --changed` shows them\n"), "{out}");
    // Those that were there are no news.
    assert!(!p.ok(&["rename", "soft.toy:1:shared", "common", "--apply"]).contains("warning"));
}

#[test]
fn a_library_is_changed_only_where_one_asks_for_it() {
    let p = Project::new();
    std::fs::create_dir_all(p.root.join("vendor")).unwrap();
    p.write("vendor/modules.txt", "");
    p.write("vendor/far.toy", "def far\n");
    p.write("near.toy", "use far\n");
    let (code, _, told) = p.run(&["rename", "near.toy:1:far", "away", "--apply"]);
    assert_eq!((code, told.as_str()), (3, "vendor/far.toy belongs to a library and would have to change; nothing was changed\n"));
    assert!(p.ok(&["rename", "vendor/far.toy:1:far", "away", "--apply"]).contains("changed vendor/far.toy"));
}

#[test]
fn a_name_of_very_many_symbols_lists_the_first() {
    let p = Project::new();
    p.write("a.toy", &"def same\n".repeat(400));
    let (code, _, told) = p.run(&["doc", "a.toy#same"]);
    assert_eq!((code, told.lines().count()), (2, 52), "{told}");
    assert!(told.starts_with("`a.toy#same` matches 400 symbols") && told.ends_with("and 350 more; name its type or file too, as above\n"), "{told}");
}

#[test]
fn an_engine_at_work_ends_with_the_background_process() {
    let p = Project::new();
    p.ok(&["refs", "one"]);
    let status: Value = serde_json::from_str(&p.ok(&["status", "--json"])).unwrap();
    let daemon = status["pid"].as_u64().unwrap() as u32;
    let engine = status["engines"][0]["pid"].as_u64().unwrap() as u32;
    let marker = p.dir.path().join("forever.started");
    let mut asked = p
        .command(&["run", "ask", "--", "wait", marker.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for_file(&marker, Duration::from_secs(15));
    assert!(semadex::platform::process_alive(engine) && asked.try_wait().unwrap().is_none());
    kill_pid(daemon, false);
    let ended = (0..100).any(|_| {
        if !semadex::platform::process_alive(engine) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
        false
    });
    let _ = asked.kill();
    let _ = asked.wait();
    assert!(ended, "engine {engine} survived daemon termination");
}

#[test]
fn two_clients_starting_the_daemon_concurrently_share_it() {
    let p = Project::new();
    let a = p.command(&["refs", "one"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let b = p.command(&["def", "a.toy:2:two"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let a = a.wait_with_output().unwrap();
    let b = b.wait_with_output().unwrap();
    assert!(a.status.success(), "{}", String::from_utf8_lossy(&a.stderr));
    assert!(b.status.success(), "{}", String::from_utf8_lossy(&b.stderr));
    assert_eq!(String::from_utf8(a.stdout).unwrap(), "b.toy\n  2:5  use one\n");
    assert_eq!(String::from_utf8(b.stdout).unwrap(), "b.toy:1:5  def two\n");
    let first: Value = serde_json::from_str(&p.ok(&["status", "--json"])).unwrap();
    let second: Value = serde_json::from_str(&p.ok(&["status", "--json"])).unwrap();
    assert_eq!(first["pid"], second["pid"]);
    assert_eq!(first["engines"].as_array().unwrap().len(), 1);
}

#[test]
fn in_flight_engine_request_cancellation_uses_marker() {
    let p = Project::new();
    let manifest_dir = semadex::platform::canonical(p.dir.path()).unwrap().join("plugins").join("toy");
    let manifest = std::fs::read_to_string(manifest_dir.join("plugin.toml")).unwrap();
    let plugin = semadex::plugin::parse(&manifest, &manifest_dir).unwrap();
    let client = semadex::lsp::Client::start(&plugin.engines[0], &p.root, Stdio::null()).unwrap();
    // Warm up with a fast request before starting the cancellable request.
    assert_eq!(client.request("semadex/task", json!({"args": ["ping"]})).unwrap()["text"], "ping");
    let started = p.dir.path().join("cancel.started");
    let cancelled = p.dir.path().join("cancel.done");
    let err = client
        .request_within(
            "semadex/task",
            json!({"args": ["wait", started.to_str().unwrap(), cancelled.to_str().unwrap()]}),
            Duration::from_millis(500),
        )
        .unwrap_err();
    assert!(err.message.contains("did not answer semadex/task"), "{}", err.message);
    assert!(started.exists(), "engine never started the in-flight request before timeout");
    wait_for_file(&cancelled, Duration::from_secs(10));
    // The engine remains alive and responsive after handling $/cancelRequest.
    assert_eq!(client.request("semadex/task", json!({"args": ["after"]})).unwrap()["text"], "after");
}

#[test]
fn paths_with_spaces_wrappers_and_zip_plugins_work() {
    let p = Project::named("my project");
    p.write("my file.toy", "def spaced\nuse one\n");
    p.write("use spaced.toy", "use spaced\n");
    assert_eq!(p.ok(&["refs", "spaced"]), "use spaced.toy\n  1:5  use spaced\n");
    assert_eq!(p.ok(&["def", "use spaced.toy:1:spaced"]), "my file.toy:1:5  def spaced\n");
    // Also exercise a nested directory with spaces via watched-file refresh.
    p.write("sub dir/nested file.toy", "use spaced\n");
    assert_eq!(p.ok(&["def", "sub dir/nested file.toy:1:spaced"]), "my file.toy:1:5  def spaced\n");
    assert!(p.ok(&["check", "--all"]).starts_with("0 errors"));

    // Verify user-local installation from a .zip plugin archive with checksum verification.
    let base = semadex::platform::canonical(p.dir.path()).unwrap();
    let release = base.join("zip release");
    std::fs::create_dir_all(&release).unwrap();
    let src = base.join("zip src").join("zippy");
    std::fs::create_dir_all(src.join("bin")).unwrap();
    let bin_name = format!("e{}", std::env::consts::EXE_SUFFIX);
    std::fs::write(src.join("bin").join(&bin_name), "#!/bin/sh\n").unwrap();
    std::fs::write(
        src.join("plugin.toml"),
        "schema=1\nid=\"zippy\"\nname=\"Zippy\"\nversion=\"1\"\n[[engine]]\nid=\"zippy\"\ncommand=[\"{plugin}/bin/e\"]\nlanguages={zippy=\"zippy\"}\n",
    )
    .unwrap();
    let archive = format!("semadex-plugin-zippy-{}-{}.zip", std::env::consts::ARCH, std::env::consts::OS);
    let archive_path = release.join(&archive);
    write_zip(&archive_path, "zippy", &src);
    std::fs::write(release.join("SHA256SUMS"), format!("{}  {archive}\n", sha256_hex(&archive_path))).unwrap();

    let mut install = p.command(&["plugin", "install", "zippy"]);
    install.env("SEMADEX_PLUGINS_URL", semadex::text::uri(&release));
    #[cfg(windows)]
    install.env_remove("XDG_DATA_HOME");
    let out = install.output().unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    #[cfg(windows)]
    assert!(base.join("local").join("semadex").join("plugins").join("zippy").join("bin").join(&bin_name).is_file());
    #[cfg(not(windows))]
    assert!(base.join("none").join("semadex").join("plugins").join("zippy").join("bin").join(&bin_name).is_file());

    // On Windows, verify a .cmd wrapper invoked without extension via `./wrap`.
    #[cfg(windows)]
    {
        p.write("wrap.cmd", "@echo off\r\necho wrapped %*\r\n");
        let plugin = p.dir.path().join("plugins").join("toy").join("plugin.toml");
        let text = std::fs::read_to_string(&plugin).unwrap();
        let extra = "\n[[task]]\nname = \"wrap\"\ncommand = [\"./wrap\", \"hello\"]\nshow = true\n";
        std::fs::write(&plugin, text + extra).unwrap();
        assert!(p.ok(&["run", "wrap", "--", "world"]).starts_with("wrapped hello world\nwrap ok in "));
    }
}

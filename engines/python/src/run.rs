//! `semadex run test`, `lint`, `verify` and the like: with the tools that the project has, in its
//! own environment.
//!
//! What fails is printed as `@path:line:column: error: message [code]`, whatever tool found it.

use crate::env;
use ruff_db::system::{SystemPath, SystemPathBuf};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

pub struct Project {
    pub root: PathBuf,
    pub python: PathBuf,
    pyproject: toml::Table,
    setup_cfg: String,
}

type Done = Result<ExitCode, String>;

pub fn main(root: &Path, args: &[String]) -> ExitCode {
    let Some((task, args)) = args.split_first() else {
        eprintln!("usage: semadex-python run TASK [ARGS..]");
        return ExitCode::from(2);
    };
    let p = Project::at(root);
    let done = match task.as_str() {
        "test" => p.test(args),
        "lint" => p.lint(args),
        "format" => p.format(args),
        "verify" => p.verify(args),
        "install" => p.install(args),
        "add" | "remove" => p.change(task, args),
        "update" => p.update(args),
        "fix" => p.fix(args),
        "packages" => p.pip(&["list"], args),
        "outdated" => p.pip(&["list", "--outdated"], args),
        "why" => p.why(args),
        "audit" => p.audit(args),
        "build" => p.build(args),
        "run" => p.start(args),
        _ => Err(format!("no task `{task}`")),
    };
    done.unwrap_or_else(|e| {
        println!("{e}");
        ExitCode::FAILURE
    })
}

impl Project {
    pub fn at(root: &Path) -> Project {
        let read = |f: &str| std::fs::read_to_string(root.join(f)).unwrap_or_default();
        Project { root: root.to_path_buf(), python: env::python(root), pyproject: read("pyproject.toml").parse().unwrap_or_default(), setup_cfg: read("setup.cfg") + &read("tox.ini") }
    }

    /// A list of `[tool.coverage.run]` or `[tool.coverage.report]`, or of `.coveragerc`.
    pub fn coverage_list(&self, key: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for section in ["run", "report"] {
            let value = self.tool("coverage").and_then(|c| c.get(section)?.get(key));
            out.extend(value.and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_str()).map(str::to_string));
        }
        let ini = std::fs::read_to_string(self.root.join(".coveragerc")).unwrap_or_default() + "\n" + &self.setup_cfg;
        let mut is_in = false;
        for l in ini.lines() {
            let is_deeper = l.starts_with([' ', '\t']);
            if let Some((k, v)) = l.split_once('=').filter(|_| !is_deeper) {
                is_in = k.trim() == key;
                out.extend(Some(v.trim()).filter(|v| is_in && !v.is_empty()).map(str::to_string));
            } else if is_in && is_deeper && !l.trim().is_empty() {
                out.push(l.trim().to_string());
            } else if !l.trim().is_empty() {
                is_in = false;
            }
        }
        out
    }

    pub fn uses_pytest(&self) -> bool {
        !self.runs_django() && self.can_import("pytest")
    }

    fn has(&self, file: &str) -> bool {
        self.root.join(file).exists()
    }

    fn tool(&self, name: &str) -> Option<&toml::Value> {
        self.pyproject.get("tool")?.get(name)
    }

    /// A program of the environment, else one that is installed for the user.
    pub fn program(&self, name: &str) -> Option<PathBuf> {
        let own = self.python.parent().filter(|p| !p.as_os_str().is_empty()).and_then(|p| find_in_dir(p, name));
        own.or_else(|| on_path(name))
    }

    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let program_path = Path::new(program.as_ref());
        let mut c = spawn_command(program_path);
        c.current_dir(&self.root);
        if let Some(bin) = self.python.parent().filter(|p| !p.as_os_str().is_empty()) {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let all = std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&path));
            c.env("PATH", std::env::join_paths(all).unwrap_or(path.clone()));
        }
        // The packages of a project that isn't installed yet, as an IDE has it.
        c.env("PYTHONPATH", self.search_path(None));
        if cfg!(windows) {
            c.env("PYTHONUTF8", "1");
        }
        c
    }

    fn search_path(&self, more: Option<PathBuf>) -> std::ffi::OsString {
        let roots = std::env::var_os("SEMADEX_SOURCE_ROOTS").unwrap_or_default();
        let given = std::env::var_os("PYTHONPATH").unwrap_or_default();
        let mut all: Vec<PathBuf> = more.into_iter().chain(std::env::split_paths(&roots)).collect();
        let src = self.root.join("src");
        if src.is_dir() && !src.join("__init__.py").exists() && !all.contains(&src) {
            all.push(src);
        }
        all.extend(std::env::split_paths(&given));
        std::env::join_paths(all.iter().filter(|p| !p.as_os_str().is_empty())).unwrap_or(given)
    }

    pub fn python(&self) -> Command {
        self.command(&self.python)
    }

    pub fn can_import(&self, module: &str) -> bool {
        let test = format!("import importlib.util,sys; sys.exit(importlib.util.find_spec({module:?}) is None)");
        self.python().args(["-c", &test]).stdin(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    }

    fn test(&self, args: &[String]) -> Done {
        let mut args = args.to_vec();
        if args.first().is_some_and(|a| a == "--affected") {
            args.remove(0);
            let since = if args.first().is_some_and(|a| a == "--since") && args.len() > 1 { args.drain(..2).nth(1) } else { None };
            let mut groups = self.affected(since.as_deref().unwrap_or("HEAD"))?;
            let Some(own) = groups.remove(&self.root).or_else(|| groups.is_empty().then(Vec::new)) else {
                return self.test_each(groups, &args);
            };
            if !groups.is_empty() {
                let more = Self::at(&self.root).test_list(own, &args)?;
                let others = self.test_each(groups, &args)?;
                return Ok(if more == ExitCode::SUCCESS { others } else { more });
            }
            if own.is_empty() {
                return Ok(ExitCode::SUCCESS);
            }
            args.splice(0..0, own);
        }
        let mut c = self.test_command(&args)?;
        let done = if self.runs_django() { ends(&mut c, traceback) } else { self.pytest(&mut c) };
        if done.as_ref().is_ok_and(|e| *e != ExitCode::SUCCESS) && env::chosen(&self.root).is_none() && self.lists_packages() {
            println!("{} has no environment of its own, so packages may be missing: `semadex run install` makes one", self.root.display());
        }
        done
    }

    fn test_list(&self, names: Vec<String>, args: &[String]) -> Done {
        self.test(&names.into_iter().chain(args.iter().cloned()).collect::<Vec<_>>())
    }

    /// The tests of projects further down, each with its own environment.
    fn test_each(&self, groups: BTreeMap<PathBuf, Vec<String>>, args: &[String]) -> Done {
        let mut worst = ExitCode::SUCCESS;
        for (home, names) in groups {
            let below = home.strip_prefix(&self.root).unwrap_or(&home).display().to_string();
            println!("{below}:");
            let project = Project::at(&home);
            let all: Vec<String> = names.into_iter().chain(args.iter().cloned()).collect();
            let done = project.test_command(&all).and_then(|mut c| ends(&mut c, |l| l.strip_prefix('@').map_or_else(|| reported(l), |l| format!("@{below}/{l}"))));
            match done {
                Ok(ExitCode::SUCCESS) => {}
                Ok(e) => worst = e,
                Err(e) => {
                    println!("{e}");
                    worst = ExitCode::FAILURE;
                }
            }
        }
        Ok(worst)
    }

    /// Whether it says which packages it needs.
    fn lists_packages(&self) -> bool {
        self.pyproject.contains_key("project") || self.tool("poetry").is_some() || self.has("Pipfile") || self.has("requirements.txt") || self.has("setup.py")
    }

    fn pytest(&self, c: &mut Command) -> Done {
        ends(c, reported)
    }

    /// The tests that a change can break, by the project that they belong to.
    fn affected(&self, since: &str) -> Result<BTreeMap<PathBuf, Vec<String>>, String> {
        let system_path = |p: &Path| SystemPathBuf::from_path_buf(p.to_path_buf()).map_err(|p| format!("{} is no text", p.display()));
        let own = system_path(&self.root.canonicalize().unwrap_or_else(|_| self.root.clone()))?;
        // A change in another project of the repository may break them too.
        let top = crate::git::top(&own).filter(|t| own.starts_with(t)).unwrap_or_else(|| own.clone());
        crate::packages::find(top.as_std_path());
        let home = |path: &SystemPath| ty_module_resolver::package_around(path).map(|p| p.folder.clone());
        let is_one_of_several = home(&own.join("a.py")).is_some();
        let root = if is_one_of_several { top } else { own.clone() };
        if !is_one_of_several && !self.uses_pytest() {
            return Err("`--affected` needs pytest; `semadex run affected-tests` names the tests".into());
        }
        let changed = crate::git::changed(&root, since, true)?;
        if changed.lines.is_empty() {
            println!("Nothing changed since {since}.");
            return Ok(BTreeMap::new());
        }
        let system = ruff_db::system::OsSystem::new(&root);
        let mut metadata = ty_project::ProjectMetadata::discover(&root, &system).map_err(|e| e.to_string())?;
        metadata.apply_configuration_files(&system).map_err(|e| e.to_string())?;
        let db = ty_project::ProjectDatabase::fallible(metadata, system).map_err(|e| e.to_string())?;
        let found = crate::graph::tests_for(&db, &changed.lines, &root);
        if found.names.is_empty() {
            println!("No test gets to what changed since {since}, as far as the code shows.");
            return Ok(BTreeMap::new());
        }
        println!("{} of {} tests can notice what changed since {since}.", found.count, found.all);
        let mut groups: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
        let mut elsewhere: BTreeSet<String> = BTreeSet::new();
        for name in found.names {
            let path = root.join(name.split("::").next().unwrap_or(""));
            let home = home(&path).unwrap_or_else(|| own.clone());
            if home.starts_with(&own) {
                // From its own folder.
                let name = root.join(&name).strip_prefix(&home).map_or(name.clone(), |n| n.to_string());
                groups.entry(if home == own { self.root.clone() } else { home.into_std_path_buf() }).or_default().push(name);
            } else {
                elsewhere.insert(home.strip_prefix(&root).map_or(home.to_string(), |h| if h.as_str().is_empty() { ".".into() } else { h.to_string() }));
            }
        }
        if !elsewhere.is_empty() {
            let all: Vec<String> = elsewhere.into_iter().collect();
            println!("Some of them belong to other projects, and don't run here: {}{}", all[..all.len().min(8)].join(", "), if all.len() > 8 { format!(" and {} more", all.len() - 8) } else { String::new() });
        }
        Ok(groups)
    }

    /// Tests that `unittest` doesn't find: functions of their own, or with `import pytest`.
    fn has_plain_tests(&self) -> bool {
        let files = ignore::WalkBuilder::new(&self.root).max_depth(Some(5)).build().flatten();
        let mut tests = files.filter(|f| f.file_name().to_str().is_some_and(|n| n.ends_with(".py") && (n.starts_with("test_") || n.ends_with("_test.py"))));
        tests.any(|f| std::fs::read_to_string(f.path()).is_ok_and(|t| t.starts_with("import pytest") || ["\nimport pytest", "\nfrom pytest", "\ndef test_", "\nasync def test_"].iter().any(|s| t.contains(s))))
    }

    fn runs_django(&self) -> bool {
        self.has("manage.py") && self.tool("pytest").is_none() && !self.has("pytest.ini")
    }

    /// pytest, else unittest or `manage.py test`.
    pub fn test_command(&self, args: &[String]) -> Result<Command, String> {
        let mut c = self.python();
        if self.runs_django() {
            c.args(["manage.py", "test"]).args(args);
            return Ok(c);
        }
        if self.can_import("pytest") {
            let path = self.search_path(Some(scripts()?));
            c.env("PYTHONPATH", path).args(["-m", "pytest", "-p", "semadex_pytest", "-q", "--tb=no"]).args(args);
            return Ok(c);
        }
        let configured = self.tool("pytest").is_some() || self.has("pytest.ini") || self.has("conftest.py") || self.has("tests/conftest.py") || self.has_plain_tests();
        if configured {
            return Err(self.missing("pytest"));
        }
        c.arg(scripts()?.join("semadex_unittest.py"));
        if args.is_empty() {
            c.arg("discover");
        }
        c.args(args);
        Ok(c)
    }

    fn missing(&self, tool: &str) -> String {
        let is_tool = |p: &String| p.strip_prefix(tool).is_some_and(|rest| !rest.starts_with(|c: char| c == '-' || c == '_' || c.is_alphanumeric()));
        let groups = self.pyproject.get("dependency-groups").and_then(toml::Value::as_table);
        if self.manager() == "uv"
            && let Some(group) = groups.into_iter().flat_map(toml::Table::keys).find(|g| self.group(g, &mut vec![]).iter().any(is_tool))
        {
            return format!("{tool} is not installed for {}: it is in the group `{group}`, which `semadex run install -- --group {group}` adds", self.python.display());
        }
        format!("{tool} is not installed for {}: try `semadex run install` or `semadex run add {tool}`", self.python.display())
    }

    fn lint(&self, args: &[String]) -> Done {
        let paths = if args.is_empty() { &[".".to_string()][..] } else { args };
        if (self.has(".flake8") || self.setup_cfg.contains("[flake8]"))
            && let Some(p) = self.program("flake8")
        {
            return ends(self.command(p).args(paths), |l| coded(l, false));
        }
        if (self.has(".pylintrc") || self.has("pylintrc") || self.tool("pylint").is_some())
            && let Some(p) = self.program("pylint")
        {
            let format = "--msg-template={path}:{line}:{column}: {msg_id} {msg}";
            let all = if args.is_empty() { &["--recursive=y".to_string(), ".".to_string()][..] } else { args };
            return ends(self.command(p).arg(format).args(all), |l| coded(l, false));
        }
        // The project's own Ruff knows the rules of its version.
        if let Some(p) = self.program("ruff") {
            return ends(self.command(p).args(["check", "--output-format=concise", "--no-fix"]).args(paths), |l| coded(l, false));
        }
        Err("no linter is installed: `semadex check --all` includes the rules of Ruff, with the project's configuration".into())
    }

    fn format(&self, args: &[String]) -> Done {
        let paths = if args.is_empty() { &[".".to_string()][..] } else { args };
        let black = self.tool("black").is_some() && self.tool("ruff").is_none_or(|r| r.get("format").is_none());
        let mut done = Ok(ExitCode::SUCCESS);
        if self.tool("isort").is_some() || self.has(".isort.cfg") || self.setup_cfg.contains("[isort]") {
            let p = self.program("isort").ok_or_else(|| self.missing("isort"))?;
            done = ends(self.command(p).arg("-q").args(paths), as_it_is);
        }
        if black {
            let p = self.program("black").ok_or_else(|| self.missing("black"))?;
            return ends(self.command(p).arg("-q").args(paths), as_it_is).and(done);
        }
        if let Some(p) = self.program("ruff") {
            return ends(self.command(p).args(["format", "-q"]).args(paths), as_it_is).and(done);
        }
        Err("no formatter is installed: `semadex format FILE..` formats as Ruff and Black do".into())
    }

    /// The type checker that the project is set up for. Without one, Python's own compiler.
    fn verify(&self, args: &[String]) -> Done {
        let mypy = self.tool("mypy").is_some() || self.has("mypy.ini") || self.has(".mypy.ini") || self.setup_cfg.contains("[mypy]");
        if mypy {
            let p = self.program("mypy").ok_or_else(|| self.missing("mypy"))?;
            let known = self.tool("mypy").is_some_and(|m| m.get("files").is_some() || m.get("packages").is_some());
            let all = [".".to_string()];
            let paths = if args.is_empty() && !known && !self.setup_cfg.contains("\nfiles") { &all[..] } else { args };
            let flags = ["--no-error-summary", "--show-column-numbers", "--no-pretty", "--no-color-output"];
            return ends(self.command(p).args(flags).args(paths), typed);
        }
        for (name, config, section) in [
            ("basedpyright", "basedpyrightconfig.json", "basedpyright"),
            ("pyright", "pyrightconfig.json", "pyright"),
            ("pyrefly", "pyrefly.toml", "pyrefly"),
            ("ty", "ty.toml", "ty"),
        ] {
            if !self.has(config) && self.tool(section).is_none() {
                continue;
            }
            let p = self.program(name).ok_or_else(|| self.missing(name))?;
            return match name {
                "ty" => ends(self.command(p).args(["check", "--output-format=concise"]).args(args), typed),
                "pyrefly" => ends(self.command(p).args(["check", "--output-format=min-text"]).args(args), |l| {
                    let l = l.trim_start();
                    l.strip_prefix("ERROR ").map(|r| format!("@{}", r.replacen(": ", ": error: ", 1))).unwrap_or_else(|| l.to_string())
                }),
                _ => ends(self.command(p).args(args), |l| typed(l.trim_start())),
            };
        }
        self.compile(args)
    }

    fn compile(&self, args: &[String]) -> Done {
        let roots = if args.is_empty() { vec![self.root.clone()] } else { args.iter().map(|a| self.root.join(a)).collect() };
        let mut names = Vec::new();
        for root in roots {
            for f in ignore::WalkBuilder::new(root).build().flatten().filter(|f| f.path().extension().is_some_and(|e| e == "py")) {
                let rel = f.path().strip_prefix(&self.root).unwrap_or(f.path());
                #[cfg(windows)]
                names.extend_from_slice(rel.to_string_lossy().replace('\\', "/").as_bytes());
                #[cfg(not(windows))]
                names.extend_from_slice(rel.as_os_str().as_encoded_bytes());
                names.push(0);
            }
        }
        let mut c = self.python();
        c.arg(scripts()?.join("semadex_compile.py")).stdin(Stdio::piped());
        let mut child = c.spawn().map_err(|e| format!("{}: {e}", self.python.display()))?;
        let _ = child.stdin.take().expect("it is piped").write_all(&names);
        let ok = child.wait().map_err(|e| e.to_string())?.success();
        Ok(if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE })
    }

    /// uv, Poetry, PDM, Pipenv or pip, by the project's files.
    fn manager(&self) -> &'static str {
        match () {
            () if self.has("uv.lock") || self.tool("uv").is_some() => "uv",
            () if self.has("poetry.lock") || self.tool("poetry").is_some() => "poetry",
            () if self.has("pdm.lock") || self.tool("pdm").is_some() => "pdm",
            () if self.has("Pipfile") => "pipenv",
            () => "pip",
        }
    }

    fn need(&self, name: &str) -> Result<Command, String> {
        on_path(name).map(|p| self.command(p)).ok_or_else(|| format!("this project uses {name}, which is not installed"))
    }

    fn install(&self, args: &[String]) -> Done {
        match self.manager() {
            "uv" => {
                let mut c = self.need("uv")?;
                c.arg("sync").args(args);
                // uv takes the group `dev` by itself.
                let uv = self.tool("uv");
                if args.is_empty() && uv.is_none_or(|t| t.get("conflicts").is_none()) {
                    if uv.is_none_or(|t| t.get("default-groups").is_none()) {
                        self.for_developers(self.pyproject.get("dependency-groups")).into_iter().filter(|g| *g != "dev").for_each(|g| _ = c.args(["--group", g]));
                    }
                    let extras = self.pyproject.get("project").and_then(|p| p.get("optional-dependencies"));
                    self.for_developers(extras).into_iter().for_each(|e| _ = c.args(["--extra", e]));
                }
                plain(&mut c)
            }
            "poetry" => plain(self.need("poetry")?.args(["install", "--no-interaction"]).args(args)),
            "pdm" => plain(self.need("pdm")?.arg("sync").args(args)),
            "pipenv" => plain(self.need("pipenv")?.args(["install", "--dev"]).args(args)),
            _ => {
                let mut wanted: Vec<String> = Vec::new();
                for f in ["requirements.txt", "requirements-dev.txt", "requirements_dev.txt", "dev-requirements.txt", "requirements/dev.txt", "test-requirements.txt"] {
                    if self.has(f) {
                        wanted.extend(["-r".into(), f.into()]);
                    }
                }
                if self.pyproject.contains_key("project") || self.has("setup.py") {
                    let extras = self.for_developers(self.pyproject.get("project").and_then(|p| p.get("optional-dependencies")));
                    wanted.extend(["-e".into(), if extras.is_empty() { ".".into() } else { format!(".[{}]", extras.join(",")) }]);
                }
                // Written out, because pip knows groups only from 25.1.
                for group in self.for_developers(self.pyproject.get("dependency-groups")) {
                    wanted.extend(self.group(group, &mut Vec::new()));
                }
                if wanted.is_empty() && args.is_empty() {
                    return Err("nothing here says what to install: no pyproject.toml with a project, no setup.py, no requirements.txt".into());
                }
                let venv = self.own_environment()?;
                let mut c = match on_path("uv") {
                    Some(uv) => {
                        let mut c = self.command(uv);
                        c.args(["pip", "install", "--python"]).arg(&venv);
                        c
                    }
                    None => {
                        let mut c = self.command(&venv);
                        c.args(["-m", "pip", "install", "--disable-pip-version-check"]);
                        c
                    }
                };
                plain(c.args(wanted).args(args))
            }
        }
    }

    /// Of the extras or groups of a project, those that whoever works on it needs.
    fn for_developers<'a>(&self, groups: Option<&'a toml::Value>) -> Vec<&'a str> {
        let is_one = |name: &&str| ["dev", "develop", "development", "test", "tests", "testing"].contains(&name.to_lowercase().as_str());
        groups.and_then(toml::Value::as_table).into_iter().flat_map(toml::Table::keys).map(String::as_str).filter(is_one).collect()
    }

    /// What a dependency group (PEP 735) needs, with the groups that it includes.
    fn group(&self, name: &str, seen: &mut Vec<String>) -> Vec<String> {
        let plain = |n: &str| n.to_lowercase().replace(['_', '.'], "-");
        if seen.contains(&plain(name)) {
            return Vec::new();
        }
        seen.push(plain(name));
        let groups = self.pyproject.get("dependency-groups").and_then(toml::Value::as_table);
        let entries = groups.into_iter().flatten().find(|(n, _)| plain(n) == plain(name)).and_then(|(_, v)| v.as_array());
        let one = |entry: &toml::Value| match entry.get("include-group").and_then(toml::Value::as_str) {
            Some(other) => self.group(other, seen),
            None => entry.as_str().map(str::to_string).into_iter().collect(),
        };
        entries.into_iter().flatten().flat_map(one).collect()
    }

    /// The group that a tool for tests or for the code belongs in, where the project has one.
    fn group_for(&self, packages: &[String]) -> Option<&str> {
        let is_tool = |p: &String| {
            let name = p.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_').next().unwrap_or("").replace('_', "-");
            ["pytest", "coverage", "hypothesis", "tox", "nox", "ruff", "mypy", "black", "isort", "flake8", "pylint", "pyright", "basedpyright", "ty", "pyrefly", "pre-commit", "ipython", "debugpy"].contains(&name.as_str())
                || ["pytest-", "types-", "flake8-"].iter().any(|start| name.starts_with(start))
        };
        if packages.iter().any(|p| p.starts_with('-')) || !packages.iter().all(is_tool) {
            return None;
        }
        let groups = match self.manager() {
            "poetry" => self.tool("poetry").and_then(|t| t.get("group")).or(self.pyproject.get("dependency-groups")),
            _ => self.pyproject.get("dependency-groups"),
        };
        let names = self.for_developers(groups);
        let is_test = packages.iter().all(|p| p.starts_with("pytest") || p.starts_with("coverage") || p.starts_with("hypothesis"));
        names.iter().find(|n| is_test && n.starts_with("test")).or(names.iter().find(|n| n.starts_with("dev"))).or(names.first()).copied()
    }

    /// Makes `.venv` where the project has no environment, so that nothing is installed for the whole machine.
    fn own_environment(&self) -> Result<PathBuf, String> {
        if env::chosen(&self.root).is_some() {
            return Ok(self.python.clone());
        }
        let ok = match on_path("uv") {
            Some(uv) => self.command(uv).args(["venv", ".venv"]).status(),
            None => self.command(&self.python).args(["-m", "venv", ".venv"]).status(),
        };
        let venv_py = if cfg!(windows) { ".venv/Scripts/python.exe" } else { ".venv/bin/python" };
        if ok.is_ok_and(|s| s.success()) { Ok(self.root.join(venv_py)) } else { Err("a virtual environment could not be made in .venv".into()) }
    }

    fn change(&self, task: &str, args: &[String]) -> Done {
        if args.is_empty() {
            return Err(format!("which package? `semadex run {task} NAME`"));
        }
        let mut args = args.to_vec();
        if task == "add"
            && let Some(group) = self.group_for(&args)
        {
            args.extend([if self.manager() == "pdm" { "-dG" } else { "--group" }.to_string(), group.to_string()]);
        }
        let args = args.as_slice();
        match self.manager() {
            "pipenv" => plain(self.need("pipenv")?.arg(if task == "add" { "install" } else { "uninstall" }).args(args)),
            "pip" if self.pyproject.contains_key("project") && on_path("uv").is_some() => plain(self.need("uv")?.arg(task).args(args)),
            "pip" => {
                let file = if self.pyproject.contains_key("project") { "`dependencies` in pyproject.toml" } else { "requirements.txt" };
                Err(format!("no tool here keeps the list of packages: change {file} yourself, then `semadex run install`"))
            }
            m => plain(self.need(m)?.arg(task).args(args)),
        }
    }

    /// The newest versions that the project allows, of all its packages or of these.
    fn update(&self, args: &[String]) -> Done {
        match self.manager() {
            "uv" => {
                let mut c = self.need("uv")?;
                c.arg("lock");
                if args.iter().all(|a| a.starts_with('-')) {
                    c.arg("--upgrade").args(args);
                } else {
                    args.iter().for_each(|a| _ = if a.starts_with('-') { c.arg(a) } else { c.args(["--upgrade-package", a]) });
                }
                match plain(&mut c)? {
                    ExitCode::SUCCESS => self.install(&[]),
                    failed => Ok(failed),
                }
            }
            "poetry" => plain(self.need("poetry")?.args(["update", "--no-interaction"]).args(args)),
            m @ ("pdm" | "pipenv") => plain(self.need(m)?.arg("update").args(args)),
            _ if args.iter().all(|a| a.starts_with('-')) => self.install(&[&["--upgrade".to_string()], args].concat()),
            _ => self.pip(&["install", "--upgrade"], args),
        }
    }

    /// What Ruff can mend by itself, with the project's own rules.
    fn fix(&self, args: &[String]) -> Done {
        let p = self.program("ruff").ok_or("no Ruff is installed: `semadex fixes FILE:LINE` has the fix of each finding of `semadex check`")?;
        let is_path = |a: &String| !a.starts_with('-');
        let mut c = self.command(p);
        c.args(["check", "--output-format=concise", "--fix"]).args(args);
        if !args.iter().any(is_path) {
            c.arg(".");
        }
        ends(&mut c, |l| coded(l, false))
    }

    fn pip(&self, what: &[&str], args: &[String]) -> Done {
        if env::chosen(&self.root).is_none() {
            return Err("the project has no virtual environment: `semadex run install` makes one".into());
        }
        if let Some(uv) = on_path("uv") {
            return plain(self.command(uv).arg("pip").args(what).arg("--python").arg(&self.python).args(args));
        }
        plain(self.python().args(["-m", "pip", "--disable-pip-version-check"]).args(what).args(args))
    }

    /// Which packages need this one, up to the project.
    fn why(&self, args: &[String]) -> Done {
        let [name] = args else { return Err("which package? `semadex run why NAME`".into()) };
        plain(self.python().args(["-c", include_str!("py/why.py"), name]))
    }

    fn audit(&self, args: &[String]) -> Done {
        if let Some(p) = self.program("pip-audit") {
            return plain(self.command(p).args(args));
        }
        let uvx = on_path("uvx").ok_or("this needs pip-audit, or uv, which can fetch it: neither is installed")?;
        let list = self.root.join(".venv");
        let mut c = self.command(uvx);
        c.args(["pip-audit", "--progress-spinner=off"]);
        let path = env::chosen(&self.root).unwrap_or(list);
        let site = [path.join("Lib/site-packages")]
            .into_iter()
            .find(|p| p.is_dir())
            .or_else(|| {
                ignore::WalkBuilder::new(path.join("lib"))
                    .max_depth(Some(2))
                    .standard_filters(false)
                    .build()
                    .flatten()
                    .find(|f| f.file_name() == "site-packages")
                    .map(|f| f.into_path())
            });
        if let Some(site) = site {
            c.arg("--path").arg(site);
        }
        plain(c.args(args))
    }

    fn build(&self, args: &[String]) -> Done {
        match self.manager() {
            m @ ("poetry" | "pdm") => plain(self.need(m)?.arg("build").args(args)),
            _ if on_path("uv").is_some() => plain(self.need("uv")?.arg("build").args(args)),
            _ if self.can_import("build") => plain(self.python().args(["-m", "build"]).args(args)),
            _ => Err(self.missing("build")),
        }
    }

    fn start(&self, args: &[String]) -> Done {
        let Some((first, rest)) = args.split_first() else { return Err("run what? `semadex run run -- script.py` or `-- -m module`".into()) };
        if first.starts_with('-') || first.ends_with(".py") {
            return ends(self.python().args(args), traceback);
        }
        let p = self.program(first).ok_or_else(|| format!("no `{first}` in the project's environment"))?;
        ends(self.command(p).args(rest), traceback)
    }
}

pub fn find_in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let direct = dir.join(name);
    if direct.is_file() {
        return Some(direct);
    }
    #[cfg(windows)]
    if Path::new(name).extension().is_none() {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        for ext in pathext.split(';').map(str::trim).filter(|e| !e.is_empty()) {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn find_in_path(path: impl AsRef<std::ffi::OsStr>, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path.as_ref()).find_map(|d| find_in_dir(&d, name))
}

pub fn on_path(name: &str) -> Option<PathBuf> {
    find_in_path(std::env::var_os("PATH")?, name)
}

pub fn spawn_command(program: &Path) -> Command {
    #[cfg(windows)]
    {
        let is_batch = program
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
        if is_batch {
            let shell = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
            let mut c = Command::new(shell);
            c.arg("/C").arg(program);
            return c;
        }
    }
    Command::new(program)
}

/// Helper scripts are part of this program; Python needs them as files.
pub fn scripts() -> Result<PathBuf, String> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            if cfg!(windows) {
                std::env::var_os("LOCALAPPDATA")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .or_else(|| Some(PathBuf::from(std::env::var_os("USERPROFILE")?).join(".cache")))
            } else {
                Some(PathBuf::from(std::env::var_os("HOME")?).join(".cache"))
            }
        });
    let dir = base.unwrap_or_else(std::env::temp_dir).join("semadex/python").join(env!("CARGO_PKG_VERSION"));
    std::fs::create_dir_all(dir.join("site")).map_err(|e| format!("{}: {e}", dir.display()))?;
    for (name, text) in [
        ("semadex_pytest.py", include_str!("py/semadex_pytest.py")),
        ("semadex_unittest.py", include_str!("py/semadex_unittest.py")),
        ("semadex_compile.py", include_str!("py/semadex_compile.py")),
        ("semadex_coverage.py", include_str!("py/semadex_coverage.py")),
        ("semadex_attach.py", include_str!("py/semadex_attach.py")),
        ("semadex_debug.py", include_str!("py/semadex_debug.py")),
        ("semadex_profile.py", include_str!("py/semadex_profile.py")),
        ("site/sitecustomize.py", include_str!("py/site/sitecustomize.py")),
    ] {
        let path = dir.join(name);
        if std::fs::read_to_string(&path).is_ok_and(|t| t == text) {
            continue;
        }
        // Another process may read it at this moment.
        let new = dir.join(format!("{name}.{}", std::process::id()));
        std::fs::write(&new, text).map_err(|e| format!("{}: {e}", path.display()))?;
        if let Err(err) = std::fs::rename(&new, &path) {
            if cfg!(windows) {
                if std::fs::read_to_string(&path).is_ok_and(|t| t == text) {
                    let _ = std::fs::remove_file(&new);
                    continue;
                }
                let _ = std::fs::remove_file(&path);
                if std::fs::rename(&new, &path).is_ok() {
                    continue;
                }
            }
            let _ = std::fs::remove_file(&new);
            return Err(format!("{}: {err}", path.display()));
        }
    }
    Ok(dir)
}

/// Runs it and shows what it prints as it comes.
fn plain(c: &mut Command) -> Done {
    let status = c.stdin(Stdio::null()).status().map_err(|e| format!("{}: {e}", c.get_program().display()))?;
    Ok(code(status))
}

fn code(status: std::process::ExitStatus) -> ExitCode {
    ExitCode::from(status.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1))
}

/// Runs it and rewrites each line that names a problem.
fn ends(c: &mut Command, line: impl Fn(&str) -> String) -> Done {
    let out = c.stdin(Stdio::null()).output().map_err(|e| format!("{}: {e}", c.get_program().display()))?;
    let all = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    let mut text = String::new();
    // `....F..   [ 12%]`
    let is_progress = |l: &str| l.trim_end().ends_with("%]") && l.split_once('[').is_some_and(|(dots, _)| dots.chars().all(|c| ".sxXFEpP ".contains(c)));
    for l in all.lines().filter(|l| !is_progress(l)) {
        let new = line(l);
        if !new.is_empty() || !text.ends_with("\n\n") && !text.is_empty() {
            text += &new;
            text.push('\n');
        }
    }
    let _ = std::io::stdout().write_all(text.as_bytes());
    Ok(code(out.status))
}

fn as_it_is(l: &str) -> String {
    l.to_string()
}

/// `path:line:column: CODE message` (preserving Windows drive prefixes like `C:\path`).
fn coded(l: &str, error: bool) -> String {
    let skip = if l.len() >= 3 && l.as_bytes()[0].is_ascii_alphabetic() && l.as_bytes()[1] == b':' && matches!(l.as_bytes()[2], b'/' | b'\\') {
        2
    } else {
        0
    };
    let mut parts = l[skip..].splitn(4, ':');
    let (Some(tail_path), Some(line), Some(column), Some(rest)) = (parts.next(), parts.next(), parts.next(), parts.next()) else { return l.to_string() };
    let path = &l[..skip + tail_path.len()];
    if line.parse::<u32>().is_err() || column.parse::<u32>().is_err() {
        return l.to_string();
    }
    let rest = rest.trim();
    let (code, message) = rest.split_once(' ').unwrap_or(("", rest));
    let is_code = code.ends_with(|c: char| c.is_ascii_digit()) && code.starts_with(|c: char| c.is_ascii_uppercase());
    let level = if error || code.starts_with("E9") || !is_code { "error" } else { "warning" };
    if is_code { format!("@{path}:{line}:{column}: {level}: {message} [{code}]") } else { format!("@{path}:{line}:{column}: {level}: {rest}") }
}

/// `path:line:column: error: message [code]`, `path:line: …`, `path:line:column - error: …`,
/// `path:line:column: error[code] message`.
fn typed(l: &str) -> String {
    let l = l.replacen(" - ", ": ", 1);
    for level in ["error", "warning"] {
        for (sign, end) in [(": ", ": "), ("[", "] ")] {
            let Some((place, rest)) = l.split_once(&format!(": {level}{sign}")) else { continue };
            if !place.contains(' ') && place.rsplit(':').next().is_some_and(|n| n.parse::<u32>().is_ok()) {
                return match sign {
                    "[" => rest.split_once(end).map_or_else(|| l.clone(), |(code, m)| format!("@{place}: {level}: {m} [{code}]")),
                    _ => format!("@{place}: {level}: {rest}"),
                };
            }
        }
    }
    // Notes of mypy belong to the error before.
    l
}

/// `  File "path", line 3, in name` of a traceback.
fn traceback(l: &str) -> String {
    let found = l.trim_start().strip_prefix("File \"").and_then(|r| {
        let (path, rest) = r.split_once("\", line ")?;
        let (line, place) = rest.split_once(", in ").unwrap_or((rest, ""));
        let slash = path.replace('\\', "/");
        let own = !path.starts_with('<') && !slash.contains("site-packages") && !slash.contains("/lib/python") && !slash.contains("/Lib/");
        own.then(|| format!("@{path}:{}: error: in {}", line.trim(), if place.is_empty() { "this file" } else { place }))
    });
    found.unwrap_or_else(|| l.to_string())
}

/// What pytest prints. Our own reporter has named the failed tests already.
fn reported(line: &str) -> String {
    if ["FAILED ", "ERROR ", "=====", "!!!!!"].iter().any(|s| line.starts_with(s)) { String::new() } else { line.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_tools_print() {
        assert_eq!(coded("a.py:1:8: F401 [*] `os` imported but unused", false), "@a.py:1:8: warning: [*] `os` imported but unused [F401]");
        assert_eq!(coded(r"C:\work\a.py:1:8: F401 [*] `os` imported but unused", false), r"@C:\work\a.py:1:8: warning: [*] `os` imported but unused [F401]");
        assert_eq!(typed("a.py:3:5: error: Bad thing  [arg-type]"), "@a.py:3:5: error: Bad thing  [arg-type]");
        assert_eq!(typed("/p/a.py:3:5 - error: Bad: thing (reportX)"), "@/p/a.py:3:5: error: Bad: thing (reportX)");
        assert_eq!(typed("a.py:3:5: error[invalid-argument] Bad"), "@a.py:3:5: error: Bad [invalid-argument]");
        assert_eq!(typed("Found 1 error in 1 file"), "Found 1 error in 1 file");
        assert_eq!(traceback("  File \"/p/a.py\", line 3, in f"), "@/p/a.py:3: error: in f");
    }
}

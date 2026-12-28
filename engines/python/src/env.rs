//! Which Python environment belongs to a project.

use std::path::{Path, PathBuf};

fn is_environment(p: &Path) -> bool {
    p.join("pyvenv.cfg").is_file() || p.join("conda-meta").is_dir()
}

/// The environment that a project has for itself.
pub fn own(root: &Path) -> Option<PathBuf> {
    [".venv", "venv", "env", ".env", ".virtualenv", "virtualenv", ".conda"].iter().map(|d| root.join(d)).find(|p| is_environment(p)).or_else(|| of_tool(root))
}

/// Where the packages of a project are, when they are not in `.venv`, which ty finds itself.
/// The environment that the caller has active may be another project's.
pub fn choose(root: &Path) {
    let active = std::env::var_os("VIRTUAL_ENV").map(PathBuf::from).filter(|p| is_environment(p));
    let chosen = own(root).or(active).filter(|p| *p != root.join(".venv"));
    // SAFETY: called before any other thread starts.
    unsafe {
        match &chosen {
            Some(p) => std::env::set_var("VIRTUAL_ENV", p),
            None => std::env::remove_var("VIRTUAL_ENV"),
        }
    }
}

/// Tells ty where the packages are, where the build tool's settings name others than it looks into.
pub fn tell_source_roots(root: &Path) {
    // SAFETY: called before any other thread starts.
    unsafe { std::env::set_var("SEMADEX_SOURCE_ROOTS", std::env::join_paths(source_roots(root)).unwrap_or_default()) };
}

/// Folders that hold the packages, as the build tool's settings name them.
pub fn source_roots(root: &Path) -> Vec<PathBuf> {
    let read = |f: &str| std::fs::read_to_string(root.join(f)).unwrap_or_default();
    let pyproject: toml::Table = read("pyproject.toml").parse().unwrap_or_default();
    let tool = pyproject.get("tool");
    let at = |path: &[&str]| path.iter().try_fold(tool?, |v, k| v.get(k)).cloned();
    let mut found: Vec<String> = Vec::new();
    let mut add = |v: Option<toml::Value>| match v {
        Some(toml::Value::String(s)) => found.push(s),
        Some(toml::Value::Array(a)) => found.extend(a.iter().filter_map(|v| v.as_str()).map(str::to_string)),
        _ => {}
    };
    add(at(&["setuptools", "package-dir", ""]));
    add(at(&["setuptools", "packages", "find", "where"]));
    add(at(&["pdm", "build", "package-dir"]));
    add(at(&["maturin", "python-source"]));
    add(at(&["uv", "build-backend", "module-root"]));
    add(at(&["hatch", "build", "sources"]));
    for section in ["ini_options", ""] {
        add(at(if section.is_empty() { &["pytest", "pythonpath"] } else { &["pytest", "ini_options", "pythonpath"] }));
    }
    for p in at(&["poetry", "packages"]).and_then(|p| p.as_array().cloned()).unwrap_or_default() {
        add(p.get("from").cloned());
    }
    for p in at(&["hatch", "build", "targets", "wheel", "packages"]).and_then(|p| p.as_array().cloned()).unwrap_or_default() {
        add(p.as_str().and_then(|p| Some(p.rsplit_once('/')?.0.to_string().into())));
    }
    // `package_dir = {"": "lib"}` in setup.py, `package_dir =\n    = lib` and `where = lib` in setup.cfg.
    let setup = read("setup.py");
    for quote in ['"', '\''] {
        if let Some((_, rest)) = setup.split_once(&format!("{quote}{quote}: {quote}")) {
            add(rest.split(quote).next().map(|s| s.to_string().into()));
        }
    }
    for l in (read("setup.cfg") + "\n" + &read("pytest.ini")).lines() {
        let l = l.trim();
        for key in ["=", "package_dir =", "where =", "pythonpath ="] {
            let value = l.strip_prefix(key).map(|v| v.trim().trim_start_matches('=').trim()).filter(|v| !v.is_empty() && !v.contains('='));
            add(value.map(|v| toml::Value::Array(v.split_whitespace().map(|v| v.to_string().into()).collect())));
        }
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    for f in found {
        let path = root.join(f.trim_matches('/'));
        if f != "." && !f.contains("..") && path.is_dir() && !path.join("__init__.py").exists() && !roots.contains(&path) {
            roots.push(path);
        }
    }
    roots
}

/// The environment of a project, as `choose` left it.
pub fn chosen(root: &Path) -> Option<PathBuf> {
    let venv = root.join(".venv");
    if venv.join("pyvenv.cfg").is_file() {
        return Some(venv);
    }
    ["VIRTUAL_ENV", "CONDA_PREFIX"].iter().find_map(std::env::var_os).filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn python(root: &Path) -> PathBuf {
    let candidates: &[&str] = if cfg!(windows) {
        &["Scripts/python.exe", "python.exe", "bin/python", "bin/python3"]
    } else {
        &["bin/python", "bin/python3"]
    };
    let of = |p: PathBuf| candidates.iter().map(|b| p.join(b)).find(|b| b.exists());
    chosen(root).and_then(of).unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "python" } else { "python3" }))
}

/// Environments that tools keep in a folder of their own.
fn of_tool(root: &Path) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    let data = |mac: &str, linux: &str, var: &str, win_var: &str| match std::env::var_os(var) {
        _ if cfg!(target_os = "macos") => home.join(mac),
        _ if cfg!(windows) => std::env::var_os(win_var).filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(linux)),
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => home.join(linux),
    };
    let share = data("Library/Application Support", ".local/share", "XDG_DATA_HOME", "LOCALAPPDATA");
    let cache = data("Library/Caches", ".cache", "XDG_CACHE_HOME", "LOCALAPPDATA");

    // PDM writes the interpreter down.
    if let Ok(python) = std::fs::read_to_string(root.join(".pdm-python"))
        && let Some(env) = Path::new(python.trim()).parent().and_then(Path::parent).filter(|p| p.join("pyvenv.cfg").is_file())
    {
        return Some(env.to_path_buf());
    }
    let pyproject = std::fs::read_to_string(root.join("pyproject.toml")).ok().and_then(|t| t.parse::<toml::Table>().ok());
    let tool = |name: &str| pyproject.as_ref().and_then(|p| p.get("tool")?.get(name));
    let name = pyproject.as_ref().and_then(|p| p.get("project").or_else(|| p.get("tool")?.get("poetry"))?.get("name")?.as_str()).unwrap_or("");

    if root.join("poetry.lock").exists() || tool("poetry").is_some() {
        let base = std::env::var_os("POETRY_VIRTUALENVS_PATH").map_or_else(|| {
            if cfg!(windows) { cache.join("pypoetry/Cache/virtualenvs") } else { cache.join("pypoetry/virtualenvs") }
        }, PathBuf::from);
        let start = format!("{}-{}-py", poetry_name(name), short_hash(&root.to_string_lossy()));
        if let Some(p) = newest(&base, |n| n.starts_with(&start)) {
            return Some(p);
        }
    }
    if root.join("Pipfile").exists() {
        let base = std::env::var_os("WORKON_HOME").map_or_else(|| {
            if cfg!(windows) { home.join(".virtualenvs") } else { home.join(".local/share/virtualenvs") }
        }, PathBuf::from);
        let is_ours = |p: &PathBuf| std::fs::read_to_string(p.join(".project")).is_ok_and(|t| Path::new(t.trim()) == root);
        if let Some(p) = folders(&base).into_iter().find(is_ours) {
            return Some(p);
        }
    }
    if tool("hatch").is_some() {
        let base = share.join("hatch/env/virtual").join(name);
        // One folder for each place of the project, with one for each of its environments.
        for of_place in folders(&base) {
            if let Some(p) = folders(&of_place).into_iter().find(|p| p.file_name().is_some_and(|n| n == name || n == "default")) {
                return Some(p);
            }
        }
    }
    for file in ["environment.yml", "environment.yaml"] {
        let Ok(text) = std::fs::read_to_string(root.join(file)) else { continue };
        let Some(env) = text.lines().find_map(|l| l.strip_prefix("name:")) else { continue };
        let env = env.trim().trim_matches(['"', '\'']);
        let bases = ["miniconda3", "anaconda3", "miniforge3", "mambaforge", "micromamba", ".conda"].map(|b| home.join(b)).into_iter();
        let bases = bases.chain(std::env::var_os("CONDA_EXE").and_then(|p| Some(Path::new(&p).parent()?.parent()?.to_path_buf())));
        if let Some(p) = bases.map(|b| b.join("envs").join(env)).find(|p| p.join("conda-meta").is_dir()) {
            return Some(p);
        }
    }
    // pyenv-virtualenv: the name of an environment in place of a version.
    let version = std::fs::read_to_string(root.join(".python-version")).ok()?;
    let base = std::env::var_os("PYENV_ROOT").map_or_else(|| home.join(".pyenv"), PathBuf::from);
    Some(base.join("versions").join(version.lines().next()?.trim())).filter(|p| p.join("pyvenv.cfg").is_file())
}

fn folders(base: &Path) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = std::fs::read_dir(base).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    all.sort();
    all
}

/// The last by name, which is the one with the newest Python.
fn newest(base: &Path, wanted: impl Fn(&str) -> bool) -> Option<PathBuf> {
    let version = |p: &PathBuf| p.to_string_lossy().rsplit('.').next().and_then(|n| n.parse::<u32>().ok());
    folders(base).into_iter().filter(|p| p.file_name().is_some_and(|n| wanted(&n.to_string_lossy()))).max_by_key(version)
}

/// Poetry's own rule: lower case, odd characters as `_`, at most 42 of them.
fn poetry_name(name: &str) -> String {
    let odd = |c: char| if " $`!*@\"\\\r\n\t".contains(c) { '_' } else { c };
    name.to_lowercase().chars().map(odd).take(42).collect()
}

/// The first 8 characters of the SHA-256 in URL-safe Base64.
fn short_hash(path: &str) -> String {
    use sha2::Digest;
    const LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let hash = sha2::Sha256::digest(path.as_bytes());
    let bits = hash.iter().take(6).fold(0u64, |a, b| a << 8 | u64::from(*b));
    (0..8).map(|i| LETTERS[(bits >> (42 - 6 * i)) as usize & 63] as char).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_like_poetry() {
        // base64.urlsafe_b64encode(hashlib.sha256(b"/home/me/shop").digest()).decode()[:8]
        assert_eq!(short_hash("/home/me/shop"), "SmjHJqoF");
        assert_eq!(poetry_name("My Shop"), "my_shop");
    }
}

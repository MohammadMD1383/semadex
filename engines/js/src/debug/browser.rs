//! Browsers with the Chrome DevTools Protocol: how to start one, and which file of the project
//! a URL shows.

use super::source_map::{normal, percent};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

/// Commands that mean a browser. `browser` is any of them. The last four are inside applications of macOS.
const NAMES: [&str; 15] =
    ["browser", "google-chrome", "google-chrome-stable", "chrome", "chromium", "chromium-browser", "chrome-headless-shell", "msedge", "microsoft-edge", "brave-browser", "brave",
     "Google Chrome", "Chromium", "Microsoft Edge", "Brave Browser"];

/// In folders of their own: Playwright's, Puppeteer's, and those of macOS/Windows.
const IN_CACHE: [&str; 8] = [
    "chrome-linux64/chrome",
    "chrome-linux/chrome",
    "chrome-win64/chrome.exe",
    "chrome-win/chrome.exe",
    "chrome-win/headless_shell.exe",
    "Chromium.app/Contents/MacOS/Chromium",
    "Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
    "chrome",
];
#[cfg(not(windows))]
const ON_MACOS: [&str; 4] = [
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
];
#[cfg(windows)]
const ON_WINDOWS: [&str; 5] = [
    r"Google\Chrome\Application\chrome.exe",
    r"Chromium\Application\chrome.exe",
    r"Microsoft\Edge\Application\msedge.exe",
    r"BraveSoftware\Brave-Browser\Application\brave.exe",
    r"Google\Chrome Beta\Application\chrome.exe",
];

/// Folders that servers show as the root of a site.
const SERVED: [&str; 8] = ["", "public", "static", "src", "dist", "build", "out", "www"];

pub struct Browser {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// What to open once the breakpoints are set.
    pub pages: Vec<String>,
}

pub fn is_browser(program: &str) -> bool {
    let stem = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.strip_suffix(".exe").or_else(|| n.strip_suffix(".EXE")).unwrap_or(n));
    stem.is_some_and(|n| NAMES.iter().any(|known| known.eq_ignore_ascii_case(n)))
}

/// The command of a browser that nobody sees, with a profile of its own that goes with it.
pub fn command(words: &[&str], cwd: &Path, env: impl Fn(&str) -> Option<String>, profile: &Path) -> Result<Browser, String> {
    let program = find(words[0], &env).ok_or("no Chrome, Chromium or Edge found; name one by its path, or run `npx playwright install chromium`")?;
    let mut args: Vec<String> = Vec::new();
    let mut pages = Vec::new();
    for w in &words[1..] {
        if !w.starts_with('-') {
            let file = cwd.join(w);
            let has_scheme = !crate::platform::has_drive_prefix(w)
                && w.split_once(':').is_some_and(|(s, rest)| s.len() > 1 && s.bytes().all(|b| b.is_ascii_alphabetic()) && !rest.starts_with(|c: char| c.is_ascii_digit()));
            pages.push(match () {
                () if has_scheme => (*w).to_owned(),
                () if file.is_file() => crate::text::uri(&file),
                () => format!("http://{w}"),
            });
        } else if *w != "--headed" {
            args.push((*w).to_owned());
        }
    }
    let ours = [
        "--remote-debugging-port=0",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-component-update",
        "--disable-sync",
        "--disable-extensions",
        // Or the timers of a page nobody looks at slow down.
        "--disable-background-timer-throttling",
        "--disable-renderer-backgrounding",
        "--disable-backgrounding-occluded-windows",
    ];
    args.extend(ours.map(str::to_owned));
    if !words.iter().any(|w| *w == "--headed" || w.starts_with("--headless")) {
        args.push("--headless=new".into());
    }
    if !words.iter().any(|w| w.starts_with("--user-data-dir")) {
        args.push(format!("--user-data-dir={}", profile.display()));
    }
    #[cfg(unix)]
    // SAFETY: only asks who we are.
    if unsafe { libc::geteuid() } == 0 {
        // Chrome refuses to start as root otherwise, as in most containers.
        args.push("--no-sandbox".into());
    }
    args.push("about:blank".into());
    Ok(Browser { program, args, pages })
}

fn find(name: &str, env: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if name.contains('/') || (cfg!(windows) && name.contains('\\')) {
        return Some(PathBuf::from(name));
    }
    let path = env("PATH").unwrap_or_default();
    let in_path = |n: &str| crate::platform::find_in_path(n, Some(&path));
    let set = env("CHROME_PATH").map(PathBuf::from).filter(|p| p.is_file());
    let installed = || {
        #[cfg(windows)]
        {
            ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"]
                .into_iter()
                .filter_map(env)
                .flat_map(|root| ON_WINDOWS.iter().map(move |rel| PathBuf::from(&root).join(rel)))
                .find(|p| p.is_file())
        }
        #[cfg(not(windows))]
        {
            ON_MACOS.iter().map(PathBuf::from).find(|p| p.is_file())
        }
    };
    in_path(name).or(set).or_else(|| NAMES.iter().find_map(|n| in_path(n))).or_else(installed).or_else(|| {
        let mut caches: Vec<PathBuf> = Vec::new();
        if let Some(pw) = env("PLAYWRIGHT_BROWSERS_PATH").map(PathBuf::from).filter(|p| p.is_absolute()) {
            caches.push(pw);
        }
        if let Some(local) = env("LOCALAPPDATA").map(PathBuf::from) {
            caches.push(local.join("ms-playwright"));
        }
        if let Some(home) = env("HOME").or_else(|| env("USERPROFILE")).map(PathBuf::from) {
            for d in [".cache/ms-playwright", "Library/Caches/ms-playwright", ".cache/puppeteer/chrome"] {
                caches.push(home.join(d));
            }
        }
        let mut found: Vec<PathBuf> = caches.into_iter().filter_map(|d| std::fs::read_dir(d).ok()).flatten().flatten().map(|e| e.path()).collect();
        // The newest.
        found.sort();
        found.iter().rev().flat_map(|d| IN_CACHE.iter().map(move |c| d.join(c))).find(|p| p.is_file())
    })
}

/// The path in a URL. `webpack://app/./src/a.ts` and `http://localhost/src/a.ts?t=1` name `/src/a.ts`.
pub fn path_in(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r.find('/').map_or("/", |i| &r[i..]));
    let rest = percent(rest.split(['?', '#']).next().unwrap_or(rest));
    // Vite's way to name files outside its root.
    let rest = rest.strip_prefix("/@fs").filter(|r| r.starts_with('/')).unwrap_or(&rest);
    let rest = if cfg!(windows) && rest.starts_with('/') && crate::platform::has_drive_prefix(&rest[1..]) {
        &rest[1..]
    } else {
        rest
    };
    let index = if rest.ends_with('/') { "index.html" } else { "" };
    crate::platform::slash(&normal(Path::new(&format!("{rest}{index}"))))
}

/// The path of a source that a map names, seen from the URL of the map or of its script.
pub fn beside(base: &str, root: &str, source: &str) -> String {
    let full = |s: &str| s.contains("://") || s.starts_with('/') || crate::platform::has_drive_prefix(s);
    if full(source) {
        return path_in(source);
    }
    let from = path_in(base);
    let folder = Path::new(&from).parent().unwrap_or(Path::new("/"));
    let folder = if full(root) { PathBuf::from(path_in(&format!("{}/.", root.trim_end_matches('/')))) } else { folder.join(root) };
    crate::platform::slash(&normal(&folder.join(percent(source.split('?').next().unwrap_or(source)))))
}

/// The files of the project, for what a browser knows only by URL.
#[derive(Default)]
pub struct Files {
    /// The folder of the command and those of packages in it.
    roots: Vec<PathBuf>,
    known: HashMap<String, Option<PathBuf>>,
}

impl Files {
    pub fn new(root: &Path) -> Files {
        let mut roots = vec![root.to_owned()];
        let mut at = 0;
        let mut looked = vec![(root.to_owned(), 0)];
        while let Some((dir, depth)) = looked.get(at).cloned().filter(|_| at < 2000) {
            at += 1;
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let name = e.file_name();
                if depth < 3 && name != "node_modules" && !name.to_string_lossy().starts_with('.') && e.file_type().is_ok_and(|t| t.is_dir()) {
                    if e.path().join("package.json").is_file() {
                        roots.push(e.path());
                    }
                    looked.push((e.path(), depth + 1));
                }
            }
        }
        Files { roots, known: HashMap::new() }
    }

    /// The file for a path in a URL or source map. Bundlers and servers put names of their own in
    /// front, and leave out folders; the text, where it is known, tells whether it is the same file.
    pub fn find(&mut self, path: &str, text: Option<&str>) -> Option<PathBuf> {
        if let Some(k) = self.known.get(path) {
            return k.clone();
        }
        let found = self.look(path, text);
        self.known.insert(path.to_owned(), found.clone());
        found
    }

    fn look(&self, path: &str, text: Option<&str>) -> Option<PathBuf> {
        let whole = Path::new(path);
        if self.roots.first().is_some_and(|r| whole.starts_with(r)) && whole.is_file() {
            return Some(whole.to_owned());
        }
        let parts: Vec<Component> = whole.components().filter(|c| matches!(c, Component::Normal(_))).collect();
        let same = |p: &Path| text.is_none_or(|t| std::fs::read_to_string(p).is_ok_and(|f| f.lines().eq(t.lines())));
        let mut like = None;
        for skip in 0..parts.len() {
            let tail: PathBuf = parts[skip..].iter().collect();
            let served = SERVED.iter().flat_map(|s| self.roots.iter().map(move |r| if s.is_empty() { r.clone() } else { r.join(s) }));
            for p in served.map(|r| r.join(&tail)).filter(|p| p.is_file()) {
                if same(&p) && (text.is_some() || skip == 0 || parts.len() - skip > 1) {
                    return Some(p);
                }
                // It was edited since it was built.
                if like.is_none() && parts.len() - skip > 1 {
                    like = Some(p);
                }
            }
        }
        like
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_name_paths() {
        assert_eq!(path_in("http://localhost:5173/src/a%20b.ts?t=1#x"), "/src/a b.ts");
        assert_eq!(path_in("http://localhost:5173"), "/index.html");
        assert_eq!(path_in("webpack://app/./src/a.ts"), "/src/a.ts");
        assert_eq!(path_in("http://localhost/@fs/home/me/a.ts"), "/home/me/a.ts");
        assert_eq!(beside("http://h/assets/index.js.map", "", "../../src/App.tsx"), "/src/App.tsx");
        assert_eq!(beside("http://h/src/App.tsx?t=3", "", "App.tsx"), "/src/App.tsx");
        assert_eq!(beside("http://h/x.js", "/lib/", "a.ts"), "/lib/a.ts");
        assert_eq!(beside("http://h/x.js", "", "webpack:///./src/a.ts?1234"), "/src/a.ts");
    }
}

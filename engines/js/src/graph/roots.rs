//! Where a program begins. Nothing in the code imports these files: package.json names them, or
//! a script, a page, a tool or a framework does.

use super::{SOURCES, parse, plain, probe, stem};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

struct Package {
    dir: PathBuf,
    json: Value,
}

pub struct Packages {
    all: Vec<Package>,
    /// Files with scripts in another language around them.
    pub mixed: Vec<PathBuf>,
    /// Folders with a config of TypeScript.
    pub projects: Vec<PathBuf>,
    /// Files that are no code but can name some.
    texts: Vec<PathBuf>,
}

/// Files that a framework finds by their place, by the package that brings it. `{}` is an ending.
const FRAMEWORKS: &[(&str, &[&str])] = &[
    ("next", &[
        "{,src/}app/**/{page,layout,route,template,default,loading,error,global-error,not-found,forbidden,unauthorized,opengraph-image,twitter-image,icon,apple-icon,sitemap,robots,manifest}.*",
        "{,src/}pages/**/*",
        "{,src/}{middleware,proxy,instrumentation,instrumentation-client,mdx-components}.*",
    ]),
    ("nuxt", &["{,app/}{pages,layouts,middleware,plugins,components,composables,utils}/**/*", "server/**/*", "{,app/}{app,error}.*"]),
    ("astro", &["src/pages/**/*", "src/{content,middleware,actions/index}.*"]),
    ("@sveltejs/kit", &["src/routes/**/+*", "src/{hooks,service-worker}*", "src/params/*"]),
    ("@remix-run/dev", &["app/{root,entry.*}.*", "app/routes/**/*"]),
    ("@react-router/dev", &["app/{root,routes,entry.*}.*", "app/routes/**/*"]),
    ("@tanstack/react-start", &["src/routes/**/*", "src/{router,client,server,start}.*"]),
    ("gatsby", &["src/{pages,templates,api}/**/*", "gatsby-*.*"]),
    ("@angular/core", &["src/{main,polyfills,test}*.*", "src/environments/*"]),
    ("expo-router", &["{,src/}app/**/*"]),
    ("storybook", &["**/*.stories.*", ".storybook/*"]),
    // Plugins of these sites register components by their place.
    ("vitepress", &["**/.vitepress/**/*", "**/*.data.*"]),
    ("vuepress", &["**/.vuepress/**/*"]),
    ("react-scripts", &["src/{index,setupTests,setupProxy,react-app-env}.*"]),
    ("typeorm", &["**/{migration,migrations}/**/*"]),
    ("@docusaurus/core", &["src/{pages,theme}/**/*"]),
    ("cypress", &["cypress/**/*"]),
];

/// Settings of a tool, written as code, and what else tools find by its name.
pub fn is_config(p: &Path) -> bool {
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let base = stem(Path::new(name)).and_then(|s| s.to_str().map(str::to_owned)).unwrap_or_default();
    base.ends_with(".config") || base.contains(".config.") || base.starts_with('.') || base.starts_with("gulpfile")
        // The compiler asks for these where the settings name a runtime for JSX.
        || matches!(base.as_str(), "Gruntfile" | "Jakefile" | "jsx-runtime" | "jsx-dev-runtime")
}

/// All strings below a value.
fn strings<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
    match v {
        Value::String(s) => out.push(s),
        Value::Array(a) => a.iter().for_each(|v| strings(v, out)),
        Value::Object(o) => o.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

/// Source files that a built file can come from: `dist/esm/a.d.ts` from `src/a.ts` or `a.ts`.
pub fn sources(dir: &Path, built: &str) -> Vec<PathBuf> {
    let built = plain(Path::new(built.trim_start_matches('/')));
    let parts: Vec<_> = built.components().collect();
    let tail = |n: usize| parts[n..].iter().collect::<PathBuf>();
    let mut out = vec![dir.join(&built)];
    for n in 1..parts.len() {
        out.extend(["src", "", "lib", "src/lib"].map(|d| dir.join(d).join(tail(n))));
    }
    if parts.len() == 1 {
        out.push(dir.join("src").join(&built));
    }
    out
}

impl Packages {
    pub fn find(root: &Path) -> Packages {
        let mut out = Packages { all: Vec::new(), mixed: Vec::new(), projects: Vec::new(), texts: Vec::new() };
        // Hidden ones count: `.github/workflows` starts scripts.
        let skip = |n: &std::ffi::OsStr| n == "node_modules" || n == ".git";
        let walk = ignore::WalkBuilder::new(root).hidden(false).require_git(false).filter_entry(move |e| !skip(e.file_name())).build();
        for e in walk.flatten().filter(|e| e.file_type().is_some_and(|t| t.is_file())) {
            let small = e.metadata().is_ok_and(|m| m.len() < 256 << 10);
            let p = e.into_path();
            let (name, ending) = (p.file_name().and_then(|n| n.to_str()).unwrap_or(""), p.extension().and_then(|x| x.to_str()).unwrap_or(""));
            if name == "package.json" {
                let json = std::fs::read(&p).ok().and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or(Value::Null);
                out.all.push(Package { dir: p.parent().unwrap_or(root).to_owned(), json });
            } else if parse::MIXED.contains(&ending) {
                out.mixed.push(p);
            } else if small && !name.contains("lock") && !name.starts_with("tsconfig") && !name.starts_with("jsconfig") {
                let runs = matches!(name, "Dockerfile" | "Makefile" | "Procfile" | "justfile");
                if runs || matches!(ending, "json" | "jsonc" | "yml" | "yaml" | "toml" | "html" | "sh" | "bash") {
                    out.texts.push(p);
                }
            }
        }
        out.mixed.sort();
        out
    }

    fn package_of(&self, p: &Path) -> Option<&Package> {
        self.all.iter().filter(|k| p.starts_with(&k.dir)).max_by_key(|k| k.dir.components().count())
    }

    pub fn dir_of(&self, p: &Path) -> Option<&Path> {
        self.package_of(p).map(|k| k.dir.as_path())
    }

    /// The source of a file that a build of the repository wrote.
    pub fn source_of_built(&self, index: &HashMap<PathBuf, usize>, built: &Path) -> Option<usize> {
        let k = self.package_of(built)?;
        let inside = built.strip_prefix(&k.dir).ok()?.to_str()?;
        sources(&k.dir, inside).iter().find_map(|p| probe(index, p))
    }

    /// The source of a package of the repository, imported by its name before it was built.
    pub fn source(&self, index: &HashMap<PathBuf, usize>, dir: &Path, from: &str) -> Option<usize> {
        if let Some(inside) = from.strip_prefix("@site/") {
            // Docusaurus calls the package with the site so.
            return probe(index, &self.dir_of(dir)?.join(inside));
        }
        if let Some(inside) = from.strip_prefix("$lib/") {
            // SvelteKit writes this into a config only when it runs.
            return probe(index, &self.dir_of(dir)?.join("src/lib").join(inside));
        }
        let k = self.all.iter().find(|k| {
            let name = k.json["name"].as_str().filter(|n| !n.is_empty());
            name.is_some_and(|n| from.strip_prefix(n).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
        })?;
        let inside = from.strip_prefix(k.json["name"].as_str()?)?.trim_start_matches('/');
        let mut named = Vec::new();
        if inside.is_empty() {
            strings(k.json["exports"].get(".").unwrap_or(&Value::Null), &mut named);
            if named.is_empty() {
                ["exports", "types", "module", "main"].iter().for_each(|f| strings(&k.json[f], &mut named));
            }
            named.push("index.js");
        } else {
            strings(&k.json["exports"][format!("./{inside}")], &mut named);
            named.push(inside);
        }
        named.iter().flat_map(|n| sources(&k.dir, n)).find_map(|p| probe(index, &p))
    }

    pub fn roots(&self, root: &Path, index: &HashMap<PathBuf, usize>, files: &[&Path]) -> BTreeSet<usize> {
        let mut out: BTreeSet<usize> = (0..files.len()).filter(|&i| is_config(files[i])).collect();
        for k in &self.all {
            let mut named = Vec::new();
            for field in ["main", "module", "types", "typings", "browser", "bin", "exports", "react-native", "source"] {
                strings(&k.json[field], &mut named);
            }
            for n in named {
                if let Some((before, _)) = n.split_once('*') {
                    // `"./*": "./dist/*.js"` exports whole folders.
                    let folders: Vec<PathBuf> = sources(&k.dir, &format!("{before}x")).iter().filter_map(|p| Some(p.parent()?.to_owned())).collect();
                    let is_in = |f: &Path| folders.iter().any(|d| *d != k.dir && f.starts_with(d));
                    out.extend((0..files.len()).filter(|&i| is_in(files[i])));
                } else {
                    out.extend(sources(&k.dir, n).iter().find_map(|p| probe(index, p)));
                }
            }
            for (_, globs) in FRAMEWORKS.iter().filter(|(name, _)| {
                ["dependencies", "devDependencies", "peerDependencies"].iter().any(|d| k.json[d].get(name).is_some())
            }) {
                let mut set = globset::GlobSetBuilder::new();
                globs.iter().filter_map(|g| globset::GlobBuilder::new(g).literal_separator(true).empty_alternates(true).build().ok()).for_each(|g| _ = set.add(g));
                let Ok(set) = set.build() else { continue };
                out.extend((0..files.len()).filter(|&i| files[i].strip_prefix(&k.dir).is_ok_and(|p| set.is_match(p))));
            }
            // Its scripts, and settings of tools such as Jest.
            let mut all = Vec::new();
            strings(&k.json, &mut all);
            all.iter().for_each(|s| mentioned(s, &[&k.dir, root], index, &mut out));
        }
        // Where programs begin by habit, when nothing says so.
        for dir in self.all.iter().map(|k| &k.dir).chain(&self.projects) {
            for name in ["index", "main", "cli", "src/index", "src/main", "src/cli"] {
                out.extend(probe(index, &dir.join(name)));
            }
        }
        for t in &self.texts {
            let Ok(text) = std::fs::read_to_string(t) else { continue };
            let package = self.dir_of(t).unwrap_or(root);
            mentioned(&text, &[t.parent().unwrap_or(root), package, root], index, &mut out);
        }
        out.extend((0..files.len()).filter(|&i| {
            // Read by the compiler, not by the program.
            files[i].to_str().is_some_and(|f| [".d.ts", ".d.mts", ".d.cts"].iter().any(|x| f.ends_with(x)))
        }));
        out
    }
}

/// Adds the source files that a text names with their folder or their ending.
fn mentioned(text: &str, bases: &[&Path], index: &HashMap<PathBuf, usize>, out: &mut BTreeSet<usize>) {
    let ends = |c: char| c.is_whitespace() || "\"'`()<>,;=|&:#?{}[]".contains(c);
    for word in text.split(ends).filter(|w| w.len() < 300 && w.contains(['/', '.'])) {
        let ending = Path::new(word).extension().and_then(|x| x.to_str());
        // A folder is named for many reasons.
        if !ending.is_some_and(|x| SOURCES.contains(&x)) && !word.contains('/') {
            continue;
        }
        let word = word.trim_start_matches('/');
        let found = bases.iter().find_map(|b| probe(index, &b.join(word)).filter(|_| !word.is_empty() && !b.join(word).is_dir()));
        out.extend(found);
    }
}

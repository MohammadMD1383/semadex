//! A move into a folder that has no module yet: `src/cart.rs` to `src/shop/cart.rs`. The move is planned in a
//! project that has the module already, with `mod shop;` where it belongs.

use super::*;

type Edits = BTreeMap<PathBuf, Vec<Edit>>;

pub struct Opened<'a> {
    p: &'a dyn Project,
    /// The file that gets the new `mod` line, and where.
    host: PathBuf,
    at: usize,
    line: String,
    /// The new files, from the outermost module.
    files: Vec<(PathBuf, String)>,
}

impl<'a> Opened<'a> {
    /// `None` if there is a module for the target, or if there can't be one. `public`: what moves is a public module.
    pub fn needed(p: &'a dyn Project, file: &Path, root: &Path, to: &str, public: bool) -> Result<Option<Opened<'a>>, String> {
        let mut m = Mover { p, sources: HashMap::new(), modules: HashMap::new(), edits: BTreeMap::new() };
        m.load(file)?;
        let Some(from) = m.module(file) else { return Ok(None) };
        let target = target_file(&mut m, &from, root, to)?;
        let top = from.krate.parent().unwrap_or(root).to_owned();
        if p.exists(&target) || !target.starts_with(&top) {
            return Ok(None);
        }
        let mut names = Vec::new();
        let mut dir = target.parent().unwrap_or(root).to_owned();
        let host = loop {
            if let Some((f, _)) = holder(&mut m, file, &from, &dir) {
                break f;
            }
            let Some(name) = dir.file_name().and_then(|n| n.to_str()).filter(|_| dir != top) else { return Ok(None) };
            if syn::parse_str::<syn::Ident>(name).is_err() {
                return Err(format!("`{name}` can't be the name of a module"));
            }
            names.insert(0, name.to_owned());
            dir.pop();
        };
        let Some(first) = names.first() else { return Ok(None) };
        m.load(&host)?;
        let s = &m.sources[&host];
        if let Some((_, at, _)) =
            named(&s.file.items).into_iter().find(|(n, at, _)| n == first && s.text[..*at].trim_end().ends_with("mod"))
        {
            return Err(format!("the module `{first}` at {} has no file; move the code there first", m.line(&host, at)));
        }
        let word = if public { "pub mod" } else { "mod" };
        let (at, mut line) = declaration(s, first, &Seen::Everywhere, false);
        if public && !line.starts_with("pub ") {
            line.insert_str(0, "pub ");
        }
        // As the other modules with files below them are.
        let has = |d: &Path, name: &str| d.join(name).is_file();
        let below = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|d| d.is_dir());
        let in_folder =
            below.filter(|d| has(d, "mod.rs") && !names.contains(&d.file_name().unwrap_or_default().to_string_lossy().into())).count();
        let in_folder = in_folder > 0 || host.ends_with("mod.rs");
        let mut files = Vec::new();
        for (n, name) in names.iter().enumerate() {
            dir.push(name);
            let content = names.get(n + 1).map_or(String::new(), |next| format!("{word} {next};\n"));
            files.push((if in_folder { dir.join("mod.rs") } else { dir.with_extension("rs") }, content));
        }
        if let Some((f, _)) = files.iter().find(|f| f.0.exists()) {
            return Err(format!("{} is there, but no `mod` line leads to it", p.shown(f)));
        }
        Ok(Some(Opened { p, host, at, line, files }))
    }

    fn made(&self, f: &Path) -> Option<&String> {
        self.files.iter().find(|n| n.0 == f).map(|n| &n.1)
    }

    /// Where a place of the project as it is stands in this one.
    fn moved_in(&self, f: PathBuf, at: usize) -> (PathBuf, usize) {
        let more = if f == self.host && at >= self.at { self.line.len() } else { 0 };
        (f, at + more)
    }

    /// And the other way round.
    fn moved_out(&self, f: &Path, at: usize) -> usize {
        if f != self.host || at <= self.at { at } else { at.saturating_sub(self.line.len()).max(self.at) }
    }

    /// The edits for the project as it is, and the new files.
    pub fn back(&self, edits: Edits) -> (Edits, Vec<(PathBuf, String)>) {
        let mut created = self.files.clone();
        let mut out: Edits = BTreeMap::new();
        for (f, all) in edits {
            if let Some((_, content)) = created.iter_mut().find(|n| n.0 == f) {
                *content = apply(content, &all).trim_end().to_owned() + "\n";
                continue;
            }
            let moved = all.into_iter().map(|e| Edit { at: (self.moved_out(&f, e.at.0), self.moved_out(&f, e.at.1)), text: e.text });
            out.insert(f.clone(), moved.collect());
        }
        let host = out.entry(self.host.clone()).or_default();
        host.push(Edit { at: (self.at, self.at), text: self.line.clone() });
        host.sort_by_key(|e| e.at);
        (out, created)
    }
}

impl Project for Opened<'_> {
    fn text(&self, file: &Path) -> Result<String, String> {
        if let Some(t) = self.made(file) {
            return Ok(t.clone());
        }
        let mut text = self.p.text(file)?;
        if file == self.host {
            text.insert_str(self.at, &self.line);
        }
        Ok(text)
    }

    fn definition(&self, file: &Path, at: usize) -> Option<(PathBuf, usize)> {
        if self.made(file).is_some() {
            return None;
        }
        self.p.definition(file, self.moved_out(file, at)).map(|(f, at)| self.moved_in(f, at))
    }

    fn references(&self, file: &Path, at: usize) -> Result<Vec<(PathBuf, usize)>, String> {
        if self.made(file).is_some() {
            return Ok(Vec::new());
        }
        Ok(self.p.references(file, self.moved_out(file, at))?.into_iter().map(|(f, at)| self.moved_in(f, at)).collect())
    }

    fn targets(&self, file: &Path) -> Vec<(PathBuf, String)> {
        self.p.targets(if self.made(file).is_some() { &self.host } else { file })
    }

    fn shown(&self, file: &Path) -> String {
        self.p.shown(file)
    }

    fn exists(&self, file: &Path) -> bool {
        self.made(file).is_some() || self.p.exists(file)
    }
}

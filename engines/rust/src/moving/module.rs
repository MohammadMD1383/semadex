//! What has to change when the file or the folder of a module gets another name or place: the `mod` line, all paths
//! to it, and the paths in it that begin with `super`. The core moves the file that was named.

use super::*;

pub struct Relocated {
    /// By the paths that the files have before.
    pub edits: BTreeMap<PathBuf, Vec<Edit>>,
    /// What moves besides: `net/` with `net.rs`, or the other way round.
    pub along: Vec<(PathBuf, PathBuf)>,
    /// Modules that the new place needs.
    pub created: Vec<(PathBuf, String)>,
}

/// Where the parts of a module go.
struct Way {
    file: (PathBuf, PathBuf),
    /// The folder of its own modules, there or not.
    folder: (PathBuf, PathBuf),
    along: Vec<(PathBuf, PathBuf)>,
}

fn is_mod(f: &Path) -> bool {
    f.file_name().is_some_and(|n| n == "mod.rs")
}

/// `net.rs` for `net`, also for a folder with a dot in its name.
fn beside(dir: &Path) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_owned();
    name.push(".rs");
    dir.with_file_name(name)
}

/// The path that says the module's name, for `net/mod.rs` too.
fn usual(f: &Path) -> PathBuf {
    if is_mod(f) { beside(f.parent().unwrap_or(f)) } else { f.to_owned() }
}

fn way(old: &Path, new: &Path) -> Result<Option<Way>, String> {
    if old.is_dir() {
        let folder = (old.to_owned(), new.to_owned());
        let file = [(old.join("mod.rs"), new.join("mod.rs")), (beside(old), beside(new))].into_iter().find(|f| f.0.is_file());
        return Ok(file.map(|file| Way { along: if is_mod(&file.0) { Vec::new() } else { vec![file.clone()] }, file, folder }));
    }
    if old.extension().is_none_or(|e| e != "rs") {
        return Ok(None);
    }
    if new.extension().is_none_or(|e| e != "rs") {
        return Err("a file with Rust code has to end with `.rs`".into());
    }
    let own = |f: &Path| if is_mod(f) { f.parent().unwrap_or(f).to_owned() } else { f.with_extension("") };
    let folder = (own(old), own(new));
    let mut along = Vec::new();
    if folder.0 != folder.1 && folder.0.is_dir() {
        if is_mod(old) || is_mod(new) {
            for e in std::fs::read_dir(&folder.0).map_err(|e| e.to_string())?.flatten().filter(|e| e.path() != old) {
                along.push((e.path(), folder.1.join(e.file_name())));
            }
        } else {
            along.push(folder.clone());
        }
    }
    Ok(Some(Way { file: (old.to_owned(), new.to_owned()), folder, along }))
}

/// `../a/b` from one folder to a file.
fn relative(dir: &Path, file: &Path) -> String {
    let shared = dir.components().zip(file.components()).take_while(|(a, b)| a == b).count();
    let up = dir.components().skip(shared).map(|_| "..".to_owned());
    let down = file.components().skip(shared).map(|c| c.as_os_str().to_string_lossy().into_owned());
    let all: Vec<String> = up.chain(down).collect();
    if all.is_empty() { ".".into() } else { all.join("/") }
}

/// Without `.` and `..`.
fn tidy(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => drop(out.pop()),
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

type Bare = (Range<usize>, Vec<String>);

struct Declared {
    /// With comments and attributes, or the macro around it.
    chunk: Range<usize>,
    before: String,
    name: Range<usize>,
    seen: Seen,
    explicit: bool,
    /// Outermost first.
    around: Vec<String>,
}

fn declared(s: &Source, module: &[String], inner: &[String], name: &str) -> Result<Vec<Declared>, String> {
    fn look(
        s: &Source,
        items: &[syn::Item],
        around: &[String],
        alone: Option<&syn::Item>,
        me: &[String],
        name: &str,
        out: &mut Vec<Declared>,
    ) -> Result<(), String> {
        for i in items {
            // A macro goes with the only line in it.
            let whole = alone.unwrap_or(i);
            match i {
                syn::Item::Macro(x) => {
                    if let Some((mac, inside)) = wrapped(x) {
                        let around = [around, &[mac]].concat();
                        look(s, &inside, &around, (inside.len() == 1).then_some(whole), me, name, out)?;
                    }
                }
                syn::Item::Mod(x) if x.content.is_none() && x.ident.to_string().trim_start_matches("r#") == name => {
                    if x.attrs.iter().any(|a| a.path().is_ident("path")) {
                        return Err("its `mod` line names a file with `#[path]`".into());
                    }
                    let vis = place_of_visibility(&x.vis, keyword(x.to_token_stream()));
                    out.push(Declared {
                        chunk: whole_line(&s.text, &(s.start_of(whole)..bytes(whole.span()).end)),
                        before: s.text[s.start_of(i)..vis.start].to_owned(),
                        name: bytes(x.ident.span()),
                        seen: Seen::of(&x.vis, me),
                        explicit: !vis.is_empty(),
                        around: around.to_vec(),
                    });
                }
                _ => {}
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    look(s, s.items(inner), &[], None, &[module, inner].concat(), name, &mut out)?;
    Ok(out)
}

/// The place after a path's segment: the end of what the segment leads to in a `use`.
fn end_of_branch(text: &str, at: usize) -> usize {
    let mut depth = 0;
    for (i, c) in text[at..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth == 0 => return at + i,
            '}' => depth -= 1,
            ',' | ';' if depth == 0 => return at + i,
            _ => {}
        }
    }
    text.len()
}

/// Edits for a move of `old` to `new`, a file or a folder. `files` are all of the project.
pub fn plan(p: &dyn Project, old: &Path, new: &Path, root: &Path, files: &[PathBuf]) -> Result<Relocated, String> {
    let (old, new) = (tidy(old), tidy(new));
    if new.exists() {
        return Err(format!("{} is there already", p.shown(&new)));
    }
    if new.starts_with(&old) {
        return Err(format!("{} can't move into itself", p.shown(&old)));
    }
    let is_package = old.join("Cargo.toml").is_file();
    let way = way(&old, &new)?.filter(|_| !is_package);
    let opened = match &way {
        Some(w) => {
            let mut m = Mover { p, sources: HashMap::new(), modules: HashMap::new(), edits: BTreeMap::new() };
            let public =
                m.module(&w.file.0).filter(|f| !f.path.is_empty()).map(|f| f.steps.last().is_some_and(|s| s.seen == Seen::Everywhere));
            let to = usual(&w.file.1).display().to_string();
            public.map(|public| opened::Opened::needed(p, &w.file.0, root, &to, public)).transpose()?.flatten()
        }
        None => None,
    };
    let Some(o) = opened else { return planned(p, &old, &new, root, files, way) };
    let r = planned(&o, &old, &new, root, files, way)?;
    let (edits, created) = o.back(r.edits);
    Ok(Relocated { edits, created, along: r.along })
}

fn planned(p: &dyn Project, old: &Path, new: &Path, root: &Path, files: &[PathBuf], way: Option<Way>) -> Result<Relocated, String> {
    let mut m = Mover { p, sources: HashMap::new(), modules: HashMap::new(), edits: BTreeMap::new() };
    manifests(&mut m, old, new, files)?;
    let mut along = Vec::new();
    if let Some(w) = way {
        if let Some((_, to)) = w.along.iter().find(|a| a.1.exists()) {
            return Err(format!("{} is there already", p.shown(to)));
        }
        m.load(&w.file.0)?;
        if let Some(from) = m.module(&w.file.0) {
            relocate(&mut m, &w, &from, root, files)?;
        }
        along = w.along;
    } else if old.is_dir() && !old.join("Cargo.toml").is_file() {
        for f in files.iter().filter(|f| f.starts_with(old) && f.extension().is_some_and(|e| e == "rs")) {
            if m.load(f).is_ok() && m.module(f).is_some_and(|x| !x.krate.starts_with(old)) {
                return Err(format!("{} belongs to a module outside of the folder; move the modules one by one", p.shown(f)));
            }
        }
    }
    let edits = m.edits.into_iter().map(|(f, e)| (f, e.into_iter().collect())).collect();
    Ok(Relocated { edits, along, created: Vec::new() })
}

/// Paths in `Cargo.toml` files that lead to what moves, or out of it.
fn manifests(m: &mut Mover, old: &Path, new: &Path, files: &[PathBuf]) -> Result<(), String> {
    let moved = |p: &Path| {
        p.strip_prefix(old).map_or_else(|_| p.to_owned(), |rest| if rest.as_os_str().is_empty() { new.to_owned() } else { new.join(rest) })
    };
    for f in files.iter().filter(|f| f.file_name().is_some_and(|n| n == "Cargo.toml")) {
        let text = m.p.text(f)?;
        let dir = f.parent().unwrap_or(f);
        let new_dir = moved(dir);
        let mut in_list = false;
        let mut start = 0;
        for line in text.split_inclusive('\n') {
            let code = line.trim_start();
            in_list |= ["members", "default-members", "exclude"]
                .iter()
                .any(|k| code.strip_prefix(k).is_some_and(|r| r.trim_start().starts_with('=')));
            let mut quote = None;
            for (i, c) in line.char_indices() {
                match (c, quote) {
                    ('#', None) => break,
                    (']', None) => in_list = false,
                    ('"' | '\'', None) => quote = Some((i, c)),
                    (c, Some((from, q))) if c == q => {
                        quote = None;
                        let before = line[..from].trim_end().strip_suffix('=').map(str::trim_end);
                        let is_path = before
                            .is_some_and(|b| b.strip_suffix("path").is_some_and(|b| b.is_empty() || b.ends_with([' ', '{', ',', '\t'])));
                        let value = &line[from + 1..i];
                        if !(is_path || in_list) || value.contains('*') || value.is_empty() {
                            continue;
                        }
                        let there = tidy(&dir.join(value));
                        let now = moved(&there);
                        if now == there && new_dir == dir || !there.exists() {
                            continue;
                        }
                        let written = relative(&new_dir, &now);
                        if written != value {
                            m.edit(f, start + from + 1..start + i, written);
                        }
                    }
                    _ => {}
                }
            }
            start += line.len();
        }
    }
    Ok(())
}

fn relocate(m: &mut Mover, w: &Way, from: &Module, root: &Path, files: &[PathBuf]) -> Result<(), String> {
    let p = m.p;
    let (old_file, new_file) = &w.file;
    if from.path.is_empty() {
        let has_modules = !m.children(old_file, from).is_empty();
        if has_modules && old_file.parent() != new_file.parent() {
            return Err(format!("{} is the first file of a program or library, and its modules would stay behind", p.shown(old_file)));
        }
        literals(m, w, old_file);
        return Ok(());
    }
    // What belongs to the module.
    let mut own: Vec<(PathBuf, Vec<String>)> = Vec::new();
    let mut queue = vec![(old_file.clone(), from.clone())];
    while let Some((f, module)) = queue.pop() {
        if own.iter().any(|(o, _)| *o == f) || m.load(&f).is_err() {
            continue;
        }
        queue.extend(m.children(&f, &module));
        own.push((f, module.path));
    }
    if let Some((f, _)) = own.iter().find(|(f, _)| f != old_file && !f.starts_with(&w.folder.0)) {
        return Err(format!("its module {} is in another folder", p.shown(f)));
    }
    own.iter().for_each(|(f, _)| literals(m, w, f));
    if usual(old_file) == usual(new_file) {
        return Ok(());
    }
    let (_, target, parent) = destination(m, old_file, from, root, &usual(new_file).display().to_string())?;
    let parent = parent.ok_or_else(|| format!("{} is there already", p.shown(new_file)))?;
    if own.iter().any(|(f, _)| *f == parent) {
        return Err("a module can't move into itself".into());
    }
    let (name, new_name) = (from.path.last().expect("not the root").clone(), target.path.last().expect("not the root").clone());
    let (above, there) = (&from.path[..from.path.len() - 1], &target.path[..target.path.len() - 1]);
    let stays = above == there;

    // Its `mod` line.
    let home = from.steps.last().and_then(|s| s.written.as_ref()).map(|w| w.0.clone()).ok_or("it has no `mod` line")?;
    m.load(&home)?;
    m.load(&parent)?;
    let home_path = m.module(&home).ok_or("it has no `mod` line")?.path;
    let lines = declared(&m.sources[&home], &home_path, &above[home_path.len()..], &name)?;
    if lines.is_empty() {
        return Err("it has no `mod` line".into());
    }
    let (here_cfg, there_cfg): (BTreeSet<&String>, BTreeSet<&String>) =
        (from.steps[..from.steps.len() - 1].iter().flat_map(|s| &s.cfg).collect(), target.steps.iter().flat_map(|s| &s.cfg).collect());
    if let Some(c) = there_cfg.difference(&here_cfg).next() {
        return Err(format!("{} is compiled only with `{c}`", p.shown(&parent)));
    }
    let missing: Vec<String> = here_cfg.difference(&there_cfg).map(|c| c.to_string()).collect();
    if !stays && lines.iter().any(|l| l.before.contains("macro_use")) {
        return Err("its macros are used by what follows its `mod` line".into());
    }

    let mut places: BTreeMap<PathBuf, BTreeSet<usize>> = BTreeMap::new();
    for l in &lines {
        for (f, at) in p.references(&home, l.name.start)? {
            places.entry(f).or_default().insert(at);
        }
    }
    // Code for other platforms and the insides of macros, where a path says enough.
    for f in files.iter().filter(|f| f.extension().is_some_and(|e| e == "rs")) {
        if p.text(f).is_ok_and(|t| t.contains(&format!("::{name}::"))) && m.load(f).is_ok() {
            places.entry(f.clone()).or_default();
        }
    }
    let public = from.is_public();
    // Others may use it from where it is now.
    let target_public = target.steps[..target.steps.len() - 1].iter().all(|s| s.seen == Seen::Everywhere);
    let hands_on = public && !target_public && from.krate.ends_with("lib.rs");
    let here = joined(&target.path);
    let mut users: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut forced = false;
    let only: Vec<String> =
        lines.iter().map(|l| conditions_of(&l.before)).reduce(|a, b| a.into_iter().filter(|c| b.contains(c)).collect()).unwrap_or_default();

    for (f, places) in &places {
        if m.load(f).is_err() {
            continue;
        }
        let Some(module) = m.module(f) else { continue };
        let same_crate = module.krate == from.krate;
        if !same_crate && (hands_on || places.is_empty()) {
            continue;
        }
        let path = if same_crate { here.clone() } else { [vec![from.name.clone()], target.path.clone()].concat().join("::") };
        let s = &m.sources[f];
        let mut all = Vec::new();
        words(&s.tokens, false, &mut all);
        let mut todo: Vec<(Range<usize>, String)> = Vec::new();
        // By module: the places, and the conditions that hold there.
        let mut bare: BTreeMap<Vec<String>, Vec<Bare>> = BTreeMap::new();
        let mut imported: HashSet<Vec<String>> = HashSet::new();
        let mut gone: BTreeMap<usize, HashSet<usize>> = BTreeMap::new();
        for w in all.iter().filter(|w| w.text.trim_start_matches("r#") == name && !w.after_dot && !w.attribute) {
            let whole = w.at..w.at + w.text.len();
            let inner = s.inner_at(w.at);
            let me = [module.path.clone(), inner.clone()].concat();
            let written: Vec<String> = w.prefix.iter().map(|p| p.0.clone()).chain([name.clone()]).collect();
            let in_brackets = || s.text[..w.prefix.first().map_or(w.at, |p| p.1)].trim_end().ends_with("(in");
            let by_path = same_crate && (w.goes_on || in_brackets()) && absolute(&written, &me).is_some_and(|a| a == from.path);
            if !places.contains(&w.at) && !by_path || lines.iter().any(|l| *f == home && l.name.contains(&w.at)) {
                continue;
            }
            // A `std::path` is never ours, whatever the index says.
            let first = s.imports.iter().find(|i| i.line.contains(&w.at) && i.at >= w.at).map(|i| &i.path[0]);
            if first.or(w.prefix.first().map(|p| &p.0)).is_some_and(|f| ["std", "core", "alloc"].contains(&f.as_str())) {
                continue;
            }
            let mine = own.iter().any(|(o, _)| o == f);
            if same_crate && !mine {
                users.insert(me.clone());
            }
            let start = w.prefix.first().map_or(w.at, |p| p.1);
            let in_use: Vec<&Import> = s.imports.iter().filter(|i| i.line.contains(&w.at)).collect();
            if !in_use.is_empty() {
                let end = end_of_branch(&s.text, w.at);
                let under: Vec<&&Import> = in_use.iter().filter(|i| (w.at..end).contains(&i.at)).collect();
                let brings = |i: &Import| {
                    i.path.last() == Some(&name) && i.at <= w.at + name.len()
                        || i.at > w.at && s.text[i.at..].starts_with("self") && i.path.last() == Some(&name)
                };
                for i in &under {
                    if brings(i) && i.name == name && !i.local {
                        imported.insert(inner.clone());
                    }
                }
                if stays {
                    todo.push((whole, new_name.clone()));
                    continue;
                }
                let into_target = *f == parent && inner.is_empty();
                let clashes = |i: &Import| into_target && !i.local && brings(i) && i.name == name;
                let before = s.text[..start].trim_end();
                let at_head = before.ends_with("use") || before.strip_suffix("::").is_some_and(|b| b.trim_end().ends_with("use"));
                if at_head && !under.iter().any(|i| clashes(i)) {
                    if before.ends_with("::") && same_crate {
                        return Err(format!("the path at {} is not understood", m.line(f, w.at)));
                    }
                    todo.push((start..whole.end, path.clone()));
                    continue;
                }
                for i in under {
                    gone.entry(i.line.start).or_default().insert(i.at);
                    if clashes(i) {
                        forced |= i.before.contains("pub");
                        continue;
                    }
                    let k = i.path.iter().rposition(|x| *x == name).unwrap_or(0);
                    let k = (0..i.path.len()).find(|&n| absolute(&i.path[..=n], &me).is_some_and(|a| a == from.path)).unwrap_or(k);
                    let rest: String = i.path[k + 1..].iter().map(|x| format!("::{x}")).collect();
                    let last = i.path[k + 1..].last().unwrap_or(&new_name);
                    let as_ = if i.name == *last || i.name == name && rest.is_empty() { String::new() } else { format!(" as {}", i.name) };
                    let indent = s.text[i.line.clone()].len() - s.text[i.line.clone()].trim_start().len();
                    let indent = &s.text[i.line.start..i.line.start + indent];
                    todo.push((i.line.start..i.line.start, format!("{indent}{}use {path}{rest}{as_};\n", i.before)));
                }
                continue;
            }
            if w.prefix.is_empty() && !w.odd {
                // A variable of that name.
                if !w.goes_on {
                    continue;
                }
                bare.entry(inner).or_default().push((whole, conditions_at(&s.file.items, w.at)));
            } else if stays {
                todo.push((whole, new_name.clone()));
            } else if w.odd || same_crate && s.text[..start].trim_end().ends_with("::") {
                return Err(format!("the path at {} is not understood", m.line(f, w.at)));
            } else {
                todo.push((start..whole.end, path.clone()));
            }
        }
        for (start, names) in gone {
            let of_line: Vec<&Import> = s.imports.iter().filter(|i| i.line.start == start).collect();
            let line = of_line[0].line.clone();
            // What `super` means there changes too, where the line goes along.
            let apart = own.iter().any(|(o, _)| o == f) && of_line.iter().any(|i| i.path[0] == "super");
            let shorter = if apart { None } else { without(&s.text[line.clone()], line.start, &names) };
            let rest: Vec<&&Import> = of_line.iter().filter(|i| !names.contains(&i.at)).collect();
            let text = match shorter {
                _ if rest.is_empty() => String::new(),
                Some(t) => t,
                None => {
                    let indent = s.text[line.clone()].len() - s.text[line.clone()].trim_start().len();
                    let me = [module.path.clone(), rest[0].inner.clone()].concat();
                    let one = |i: &&&Import| {
                        let path = absolute(&i.path, &me).filter(|_| i.path[0] != "self").map_or_else(|| i.path.join("::"), |p| joined(&p));
                        let as_ = if i.path.last() == Some(&i.name) { String::new() } else { format!(" as {}", i.name) };
                        format!("{}{}use {path}{as_};\n", &s.text[line.start..line.start + indent], i.before)
                    };
                    rest.iter().map(one).collect()
                }
            };
            todo.push((line, text));
        }
        // Under the old name it stays known in its old home, for others.
        let is_home = |inner: &[String]| *f == home && inner == &above[home_path.len()..];
        if !stays && hands_on && *f == home {
            imported.insert(above[home_path.len()..].to_vec());
        }
        let known: Vec<String> = module.cfg().into_iter().cloned().collect();
        let globs = |i: &[String]| s.imports.iter().any(|x| x.inner == *i && x.name == "*" && x.path[0] == "super");
        let gets: HashSet<Vec<String>> = bare.keys().cloned().collect();
        for (inner, uses) in bare {
            if hands_on && is_home(&inner) {
                continue;
            }
            if new_name != name {
                todo.extend(uses.iter().map(|(r, _)| (r.clone(), new_name.clone())));
            }
            let local = |at: usize| {
                let near = |i: &Import| s.file.items.iter().map(|x| bytes(x.span())).any(|r| r.contains(&at) && r.contains(&i.at));
                s.imports.iter().any(|i| i.local && i.name == name && i.inner == inner && near(i))
            };
            let up = inner.split_last().map(|(_, up)| up.to_vec()).filter(|_| globs(&inner));
            let has = |i: &[String]| imported.contains(i) && !(hands_on && is_home(i) && new_name != name) || *f == parent && i.is_empty();
            if stays || has(&inner) || up.is_some_and(|u| has(&u) || gets.contains(&u)) || uses.iter().all(|(r, _)| local(r.start)) {
                continue;
            }
            if let Some(i) = s.imports.iter().find(|i| i.inner == inner && !i.local && i.name == new_name && i.name != name) {
                return Err(format!("`{new_name}` means something else at {}", m.line(f, i.at)));
            }
            let mut need = uses[0].1.clone();
            need.retain(|c| uses.iter().all(|u| u.1.contains(c)));
            need.extend(only.iter().filter(|_| same_crate).cloned());
            let around = [known.clone(), s.conditions(&inner)].concat();
            let mut seen = HashSet::new();
            need.retain(|c| c.starts_with('#') && !around.contains(c) && seen.insert(c.clone()));
            let at = s.place_for_use(&inner);
            let indent = "    ".repeat(inner.len());
            let line = within(&need, &format!("use {path};")).replace('\n', &format!("\n{indent}"));
            let gap = if s.items(&inner).iter().any(|i| matches!(i, syn::Item::Use(_))) { "" } else { "\n" };
            todo.push((at..at, format!("{indent}{line}\n{gap}")));
        }
        for (r, t) in todo {
            m.edit(f, r, t);
        }
    }

    if stays {
        lines.iter().for_each(|l| m.edit(&home, l.name.clone(), new_name.clone()));
        return Ok(());
    }

    // The line moves, and is seen from wherever the module is used.
    let far = users.iter().any(|u| !u.starts_with(there));
    let mut text = String::new();
    for l in &lines {
        let vis = match &l.seen {
            Seen::Everywhere => "pub ",
            Seen::Below(b) if b.is_empty() && l.explicit || far || forced => "pub(crate) ",
            _ => "",
        };
        let line = within(&missing, &format!("{}{vis}mod {new_name};", l.before));
        text += &within(&l.around, &line);
        text.push('\n');
        m.edit(&home, l.chunk.clone(), "");
    }
    let (at, line) = declaration(&m.sources[&parent], &new_name, &Seen::Below(Vec::new()), false);
    let gap = if line.ends_with("\n\n") { "\n" } else { "" };
    m.edit(&parent, at..at, format!("{text}{gap}"));
    if hands_on {
        let s = &m.sources[&home];
        let inner = &above[home_path.len()..];
        let at = s.place_for_use(inner);
        let alias = if new_name == name { String::new() } else { format!(" as {name}") };
        let line = within(&only, &format!("pub use {here}{alias};"));
        m.edit(&home, at..at, format!("{}{line}\n", "    ".repeat(inner.len())));
    }
    for s in &target.steps[..target.steps.len() - 1] {
        if users.iter().any(|u| !s.seen.from(u))
            && let Some((f, (a, b))) = &s.written
        {
            m.edit(&f.clone(), *a..*b, if a == b { "pub(crate) " } else { "pub(crate)" });
        }
    }
    inside(m, from, &target, &own, files)
}

/// The `#[cfg(…)]` in the lines before a `mod`.
fn conditions_of(before: &str) -> Vec<String> {
    syn::parse_str::<syn::ItemMod>(&format!("{before} mod a;")).map(|x| conditions_in(&x.attrs)).unwrap_or_default()
}

/// A module above the one that moves, which could until now be seen into.
struct Above {
    path: Vec<String>,
    file: PathBuf,
    inner: Vec<String>,
    /// Beside the module, with something that is seen from there: `pub(super)`.
    beside: bool,
}

/// Paths in the module that begin with `super`, and what it could use only because of its place.
fn inside(m: &mut Mover, from: &Module, target: &Module, own: &[(PathBuf, Vec<String>)], files: &[PathBuf]) -> Result<(), String> {
    let p = m.p;
    let new_of = |me: &[String]| [&target.path[..], &me[from.path.len()..]].concat();
    let mut all_above: Vec<Above> = Vec::new();
    for (n, s) in from.steps.iter().enumerate() {
        let Some((file, _)) = &s.written else { continue };
        let path = from.path[..n].to_vec();
        if target.path.starts_with(&path) {
            continue;
        }
        m.load(file)?;
        let base = m.module(file).map_or(0, |x| x.path.len());
        all_above.push(Above { inner: path[base..].to_vec(), path, file: file.clone(), beside: false });
    }
    if let Some(top) = all_above.first().map(|a| a.path.clone()) {
        for f in files.iter().filter(|f| f.extension().is_some_and(|e| e == "rs") && !own.iter().any(|(o, _)| o == *f)) {
            if p.text(f).is_ok_and(|t| t.contains("pub(super)") || t.contains("pub(in "))
                && m.load(f).is_ok()
                && let Some(x) = m.module(f).filter(|x| x.krate == from.krate && x.path.starts_with(&top))
                && !all_above.iter().any(|a| a.path == x.path)
            {
                all_above.push(Above { path: x.path, file: f.clone(), inner: Vec::new(), beside: true });
            }
        }
    }
    let mut names: HashSet<String> = HashSet::new();
    let mut widened: BTreeSet<(PathBuf, usize)> = BTreeSet::new();
    let mut by_path: HashSet<(Vec<String>, String)> = HashSet::new();
    // How far up its paths go, which then have to be open to it.
    let mut depth = 0;
    let shared = |x: &[String]| x.iter().zip(&from.path).take_while(|(a, b)| a == b).count();
    for (f, path) in own {
        let s = &m.sources[f];
        let mut all = Vec::new();
        words(&s.tokens, false, &mut all);
        names.extend(all.iter().map(|w| w.text.clone()));
        for a in all_above.iter().filter(|a| !a.beside) {
            let macros = macros_of(m.sources[&a.file].items(&a.inner));
            if let Some(w) =
                all.iter().find(|w| w.prefix.is_empty() && macros.contains(&w.text) && s.text[w.at + w.text.len()..].starts_with('!'))
            {
                return Err(format!("the macro `{}` at {} is known only below {}", w.text, m.line(f, w.at), joined(&a.path)));
            }
        }
        let mut todo: Vec<(Range<usize>, String)> = Vec::new();
        let taken: Vec<(usize, usize)> = m.edits.get(f).into_iter().flatten().map(|e| e.at).collect();
        let is_taken = |at: usize| taken.iter().any(|t| t.0 <= at && at < t.1);
        // What a private `use` above hands down.
        for w in all.iter().filter(|w| !w.prefix.is_empty() && !w.after_dot && !is_taken(w.at)) {
            let me = [path.clone(), s.inner_at(w.at)].concat();
            let written: Vec<String> = w.prefix.iter().map(|p| p.0.clone()).collect();
            let leads = absolute(&written, &me);
            depth = depth.max(leads.as_ref().map_or(0, |x| shared(x)));
            by_path.extend(leads.clone().map(|x| (x, w.text.clone())));
            let Some(a) = leads.and_then(|x| all_above.iter().find(|a| a.path == x)) else { continue };
            let Some(i) = handed_down(&m.sources[&a.file], a, &w.text, target) else { continue };
            match direct(&m.sources[&a.file], a, i).filter(|_| i.path.last() == Some(&i.name)) {
                Some(t) => todo.push((w.prefix[0].1..w.at + w.text.len(), t)),
                None => drop(widened.insert((a.file.clone(), i.line.start))),
            }
        }
        for i in &s.imports {
            let me = [path.clone(), i.inner.clone()].concat();
            let leads = absolute(&i.path[..i.path.len() - 1], &me);
            depth = depth.max(leads.as_ref().map_or(0, |x| shared(x)));
            by_path.extend(leads.clone().map(|x| (x, i.path.last().expect("a name").clone())));
            let Some(a) = leads.and_then(|x| all_above.iter().find(|a| a.path == x)) else { continue };
            let up = &m.sources[&a.file];
            if i.name != "*" {
                let single = todo.iter().any(|(r, _)| r.contains(&i.at));
                if let Some(x) = handed_down(up, a, i.path.last().expect("a name"), target).filter(|_| !single && !is_taken(i.at)) {
                    widened.insert((a.file.clone(), x.line.start));
                }
                continue;
            }
            // `use super::*`.
            let has: HashSet<String> = s
                .imports
                .iter()
                .filter(|x| x.inner == i.inner)
                .map(|x| x.name.clone())
                .chain(named(s.items(&i.inner)).into_iter().map(|n| n.0))
                .collect();
            for x in up.imports.iter().filter(|x| x.inner == a.inner && !x.local && !sees(x, a, target)) {
                let used = x.name == "*"
                    || all
                        .iter()
                        .any(|w| w.text == x.name && w.prefix.is_empty() && !w.after_dot && s.inner_at(w.at).starts_with(&i.inner));
                // A trait is used through its methods.
                let is_trait = x.name == "_" || !used && x.name.starts_with(char::is_uppercase) && is_trait(p, &a.file, x);
                if (used || is_trait)
                    && !has.contains(&x.name)
                    && let Some(t) = direct(up, a, x)
                {
                    let alias = if x.path.last() == Some(&x.name) { String::new() } else { format!(" as {}", x.name) };
                    let indent = "    ".repeat(i.inner.len());
                    todo.push((i.line.start..i.line.start, format!("{indent}use {t}{alias};\n")));
                }
            }
        }
        let covered: Vec<(usize, usize)> = taken.iter().copied().chain(todo.iter().map(|(r, _)| (r.start, r.end))).collect();
        for w in all.iter().filter(|w| w.text == "super" && w.prefix.iter().all(|p| p.0 == "super" || p.0 == "self")) {
            let end = w.at + w.text.len();
            let rest = s.text[end..].trim_start();
            if rest
                .strip_prefix("::")
                .is_some_and(|r| r.trim_start().starts_with("super") && !r.trim_start()[5..].starts_with(crate::text::is_name_char))
            {
                continue;
            }
            let me = [path.clone(), s.inner_at(w.at)].concat();
            let up = 1 + w.prefix.iter().filter(|p| p.0 == "super").count();
            if up <= me.len() - from.path.len() || up > me.len() || covered.iter().any(|t| t.0 <= w.at && w.at < t.1) {
                continue;
            }
            let start = w.prefix.first().map_or(w.at, |p| p.1);
            let before = s.text[..start].trim_end();
            let in_ = before.strip_suffix("in").map(str::trim_end).filter(|b| b.ends_with('('));
            if let Some(b) = in_ {
                let close = s.text[start..].find(')').map_or(end, |n| start + n);
                todo.push((b.len()..close, "crate".into()));
            } else if before.ends_with('(') && before[..before.len() - 1].trim_end().ends_with("pub") {
                todo.push((start..end, "crate".into()));
            } else {
                todo.push((start..end, joined(&me[..me.len() - up])));
            }
        }
        // `pub(in crate::old)`.
        for w in all.iter().filter(|w| w.text == "crate" && w.prefix.is_empty() && s.text[..w.at].trim_end().ends_with("(in")) {
            let close = s.text[w.at..].find(')').map_or(w.at, |n| w.at + n);
            let given: Vec<String> = s.text[w.at..close].split("::").map(|x| x.trim().to_owned()).collect();
            let me = [path.clone(), s.inner_at(w.at)].concat();
            if absolute(&given, &me).is_some_and(|a| !a.starts_with(&from.path) && !new_of(&me).starts_with(&a)) {
                let open = s.text[..w.at].rfind('(').map_or(w.at, |n| n + 1);
                todo.push((open..close, "crate".into()));
            }
        }
        for (r, t) in todo {
            m.edit(f, r, t);
        }
    }
    for s in from.steps[..from.path.len() - 1].iter().take(depth) {
        if !s.seen.from(&target.path)
            && let Some((f, (a, b))) = &s.written
        {
            m.edit(&f.clone(), *a..*b, if a == b { "pub(crate) " } else { "pub(crate)" });
        }
    }
    for (f, line) in widened {
        let s = &m.sources[&f];
        let Some(i) = s.imports.iter().find(|i| i.line.start == line) else { continue };
        let start = line + s.text[line..].len() - s.text[line..].trim_start().len();
        let vis = i.before.find("pub").unwrap_or(i.before.len());
        let r = start + vis..start + i.before.len();
        m.edit(&f, r, "pub(crate) ");
    }

    // Private items, fields and methods.
    for a in &all_above {
        let mut members = Vec::new();
        for i in m.sources[&a.file].items(&a.inner) {
            all_members(i, &a.path, &mut members);
        }
        // A trait is also used where only its methods are named.
        let mut methods: HashMap<usize, Vec<usize>> = HashMap::new();
        for i in m.sources[&a.file].items(&a.inner) {
            if let syn::Item::Trait(t) = i {
                let named = t.items.iter().filter_map(|i| match i {
                    syn::TraitItem::Fn(f) if names.contains(&f.sig.ident.to_string()) => Some(&f.sig.ident),
                    _ => None,
                });
                methods.insert(bytes(t.ident.span()).start, named.map(|n| bytes(n.span()).start).collect());
            }
        }
        members.retain(|k| matches!(&k.seen, Seen::Below(b) if !target.path.starts_with(b) && from.path.starts_with(b)));
        members.retain(|k| {
            !matches!(m.sources[&a.file].text[..k.at].trim_end().rsplit(char::is_whitespace).next(), Some("mod"))
                || k.name != *from.path.last().expect("not the root")
        });
        let is_own = |(f, _): &(PathBuf, usize)| own.iter().any(|(o, _)| o == f);
        let mut open: Vec<usize> = Vec::new();
        for (n, k) in members.iter().enumerate() {
            if by_path.contains(&(a.path.clone(), k.name.clone()))
                || (names.contains(&k.name) || k.number.is_some()) && m.uses(&a.file, k).iter().any(is_own)
            {
                open.push(n);
            } else if let Some(all) = methods.get(&k.at)
                && all.iter().any(|&at| p.references(&a.file, at).is_ok_and(|r| r.iter().any(is_own)))
            {
                open.push(n);
            }
        }
        // What a function hands out has to be seen as far as the function.
        let mut next = 0;
        while next < open.len() {
            let more: Vec<usize> = (0..members.len())
                .filter(|n| !open.contains(n) && members[*n].number.is_none() && members[open[next]].mentions.contains(&members[*n].name))
                .filter(|n| members[*n].name.starts_with(char::is_uppercase))
                .collect();
            open.extend(more);
            next += 1;
        }
        for n in open {
            let r = members[n].written.clone();
            let t = if r.is_empty() { "pub(crate) " } else { "pub(crate)" };
            m.edit(&a.file, r, t);
        }
    }
    Ok(())
}

fn is_trait(p: &dyn Project, file: &Path, i: &Import) -> bool {
    let Some((f, at)) = p.definition(file, i.at) else { return false };
    p.text(&f).is_ok_and(|t| t[..at.min(t.len())].trim_end().ends_with("trait"))
}

/// Whether an import above can be seen from the new place.
fn sees(i: &Import, a: &Above, target: &Module) -> bool {
    let vis: String = i.before.find("pub").map(|n| i.before[n..].split_whitespace().collect()).unwrap_or_default();
    let until = match vis.as_str() {
        "pub" | "pub(crate)" => return true,
        "pub(super)" => a.path[..a.path.len().saturating_sub(1)].to_vec(),
        v => {
            let path: Vec<String> = v.trim_start_matches("pub(in").trim_end_matches(')').split("::").map(str::to_owned).collect();
            absolute(&path, &a.path).unwrap_or_else(|| a.path.clone())
        }
    };
    target.path.starts_with(&until)
}

fn handed_down<'a>(s: &'a Source, a: &Above, name: &str, target: &Module) -> Option<&'a Import> {
    s.imports.iter().find(|i| i.inner == a.inner && !i.local && i.name == name && !sees(i, a, target))
}

/// The path that an import stands for, as any module can write it.
fn direct(s: &Source, a: &Above, i: &Import) -> Option<String> {
    if let Some(p) = absolute(&i.path, &a.path) {
        return Some(joined(&p));
    }
    let first = i.path.first()?;
    let own = named(s.items(&a.inner)).into_iter().any(|n| n.0 == *first)
        || s.imports.iter().any(|x| x.inner == a.inner && !x.local && x.name == *first && x.at != i.at);
    // `use child::Name`, or a name that another `use` brings.
    Some(if own { format!("{}::{}", joined(&a.path), i.path.join("::")) } else { i.path.join("::") })
}

/// Files that code names from where it is: `include_str!("a.txt")`.
fn literals(m: &mut Mover, w: &Way, f: &Path) {
    let to = |p: &Path| {
        if p == w.file.0 {
            w.file.1.clone()
        } else {
            // `mod.rs` stands in the folder of its modules, whose other files go along.
            p.strip_prefix(&w.folder.0).map_or_else(|_| p.to_owned(), |rest| w.folder.1.join(rest))
        }
    };
    let (Some(dir), now) = (f.parent(), to(f)) else { return };
    let Some(new_dir) = now.parent().filter(|d| *d != dir) else { return };
    let text = m.sources[f].text.clone();
    for mac in ["include_str!", "include_bytes!", "include!", "#[path ="] {
        for (at, _) in text.match_indices(mac) {
            let rest = &text[at + mac.len()..];
            let Some(open) = rest.find('"').filter(|n| rest[..*n].chars().all(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{')))
            else {
                continue;
            };
            let start = at + mac.len() + open + 1;
            let Some(len) = text[start..].find('"') else { continue };
            let there = tidy(&dir.join(&text[start..start + len]));
            if there.exists() {
                m.edit(f, start..start + len, relative(new_dir, &to(&there)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_written_from_a_folder() {
        assert_eq!(relative(Path::new("/a/b"), Path::new("/a/c/d.txt")), "../c/d.txt");
        assert_eq!(relative(Path::new("/a"), Path::new("/a/b")), "b");
        assert_eq!(tidy(Path::new("/a/b/../c/./d")), Path::new("/a/c/d"));
    }

    #[test]
    fn a_branch_of_a_use_ends_where_its_list_does() {
        let t = "use a::{b::{c, d}, e};";
        assert_eq!(&t[..end_of_branch(t, 8)], "use a::{b::{c, d}");
        assert_eq!(&t[..end_of_branch(t, 19)], "use a::{b::{c, d}, e");
    }
}

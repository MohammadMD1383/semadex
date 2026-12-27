//! semadex: what the classes of the JDK had in an older release, from the `lib/ct.sym` that a JDK
//! keeps for `javac --release`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use classfile::{ClassContainer, CtSymContainer};

/// A class of the JDK as one release had it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ClassAt {
    pub fields: Vec<String>,
    /// The name of each method, and the simple names of its parameters' types.
    pub methods: Vec<(String, Vec<String>)>,
}

/// One release of one JDK, with the classes asked for so far.
struct Release {
    symbols: CtSymContainer,
    is_told: bool,
    classes: Mutex<HashMap<String, Option<Arc<ClassAt>>>>,
}

fn release(symbols: &Path, number: u32) -> Arc<Release> {
    type Known = Mutex<HashMap<(PathBuf, u32), Arc<Release>>>;
    static KNOWN: OnceLock<Known> = OnceLock::new();
    let known = KNOWN.get_or_init(Known::default);
    let mut known = known.lock().unwrap_or_else(|e| e.into_inner());
    let new = || {
        Arc::new(Release {
            symbols: CtSymContainer::new(symbols.to_owned(), number),
            is_told: CtSymContainer::supports_release(symbols, number),
            classes: Mutex::default(),
        })
    };
    let key = (symbols.to_owned(), number);
    known.entry(key).or_insert_with(new).clone()
}

/// Whether a JDK's `ct.sym` tells what the release had.
pub fn is_told(symbols: &Path, number: u32) -> bool {
    release(symbols, number).is_told
}

/// The class `java/util/List` in the release; `None` when it had no such class.
pub fn class_at(symbols: &Path, number: u32, binary_name: &str) -> Option<Arc<ClassAt>> {
    let release = release(symbols, number);
    let mut classes = release.classes.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(known) = classes.get(binary_name) {
        return known.clone();
    }
    let read = || {
        let class = classfile::parse_class(&release.symbols.read_class(binary_name)?).ok()?;
        Some(Arc::new(ClassAt {
            fields: class.fields.into_iter().map(|f| f.name).collect(),
            methods: class
                .methods
                .into_iter()
                .map(|m| (m.name, parameter_names(&m.descriptor)))
                .collect(),
        }))
    };
    let found = read();
    classes.insert(binary_name.to_owned(), found.clone());
    found
}

/// `["String", "int[]"]` of `(Ljava/lang/String;[I)V`.
fn parameter_names(descriptor: &str) -> Vec<String> {
    let mut rest = descriptor.trim_start_matches('(');
    let mut out = Vec::new();
    while !rest.is_empty() && !rest.starts_with(')') {
        let element = rest.trim_start_matches('[');
        let dimensions = rest.len() - element.len();
        let (name, length) = match element.as_bytes()[0] {
            b'L' => {
                let end = element.find(';').unwrap_or(element.len());
                let class = &element[1..end];
                (class.rsplit(['/', '$']).next().unwrap_or(class), end + 1)
            }
            b'Z' => ("boolean", 1),
            b'B' => ("byte", 1),
            b'C' => ("char", 1),
            b'D' => ("double", 1),
            b'F' => ("float", 1),
            b'I' => ("int", 1),
            b'J' => ("long", 1),
            _ => ("short", 1),
        };
        out.push(format!("{name}{}", "[]".repeat(dimensions)));
        rest = element.get(length..).unwrap_or("");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::parameter_names;

    #[test]
    fn the_types_of_a_descriptor_are_named_as_in_source() {
        let names = parameter_names("(Ljava/util/Map$Entry;[[IJ[Ljava/lang/String;)V");
        assert_eq!(names, ["Entry", "int[][]", "long", "String[]"]);
        assert!(parameter_names("()I").is_empty());
    }
}

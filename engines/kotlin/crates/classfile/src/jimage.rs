//! semadex: a JDK's runtime image (`lib/modules`): the classes of the JDK itself. Its
//! `lib/ct.sym` has the releases before it, but not its own.
//!
//! The file starts with seven numbers (magic, version, flags, resources, table length, size of
//! the attributes, size of the strings), then come the hash table's two arrays, the attributes
//! of each resource, the strings, and the resources.

use std::fs::File;
use std::io::{Error, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use rustc_hash::FxHashSet;

use crate::{MAX_ENTRY_BYTES, class_file};

const MAGIC: u32 = 0xCAFE_DADA;
const HEADER_BYTES: usize = 28;
/// What the tables before the resources may take: a JDK's are 3 MB.
const MAX_TABLE_BYTES: usize = 256 * 1024 * 1024;

/// The kinds of a resource's attributes.
const MODULE: usize = 1;
const PARENT: usize = 2;
const BASE: usize = 3;
const EXTENSION: usize = 4;
const OFFSET: usize = 5;
const COMPRESSED: usize = 6;
const UNCOMPRESSED: usize = 7;

pub(crate) struct Image {
    file: File,
    entries: Vec<Entry>,
}

struct Entry {
    /// `<module>/<package>/<Class>.class`
    name: String,
    start: u64,
    length: u64,
}

/// Whether the file starts as a runtime image does.
pub(crate) fn is_image(path: &Path) -> bool {
    let mut magic = [0; 4];
    let read = File::open(path).and_then(|mut file| file.read_exact(&mut magic));
    read.is_ok() && [u32::from_le_bytes(magic), u32::from_be_bytes(magic)].contains(&MAGIC)
}

impl Image {
    /// The classes of the packages that the image's modules export to everyone.
    pub(crate) fn open(path: &Path) -> Result<Image, Error> {
        let unreadable = || Error::new(ErrorKind::InvalidData, "not a readable runtime image");
        let mut file = File::open(path)?;
        let mut header = [0; HEADER_BYTES];
        file.read_exact(&mut header)?;
        let is_little = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) == MAGIC;
        let number = |bytes: &[u8], at: usize| -> Option<u32> {
            let bytes: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
            Some(match is_little {
                true => u32::from_le_bytes(bytes),
                false => u32::from_be_bytes(bytes),
            })
        };
        if number(&header, 0) != Some(MAGIC) {
            return Err(unreadable());
        }
        let size = |at: usize| number(&header, at).map_or(usize::MAX, |n| n as usize);
        let (table, attributes, strings) = (size(16), size(20), size(24));
        let total = table
            .checked_mul(8)
            .and_then(|n| n.checked_add(attributes))
            .and_then(|n| n.checked_add(strings))
            .filter(|n| *n <= MAX_TABLE_BYTES)
            .ok_or_else(unreadable)?;
        let mut index = vec![0; total];
        file.read_exact(&mut index)?;
        let data = (HEADER_BYTES + total) as u64;
        let offsets = &index[table * 4..table * 8];
        let (attributes, strings) = index[table * 8..].split_at(attributes);
        let text = |at: u64| -> Option<&str> {
            let tail = strings.get(usize::try_from(at).ok()?..)?;
            let end = tail.iter().position(|byte| *byte == 0)?;
            std::str::from_utf8(&tail[..end]).ok()
        };

        let mut classes = Vec::new();
        let mut modules = Vec::new();
        for slot in 0..table {
            let at = number(offsets, slot * 4).map(|at| at as usize);
            let Some(values) = at.and_then(|at| attributes.get(at..)).map(read_attributes) else {
                continue;
            };
            let named = [MODULE, PARENT, BASE, EXTENSION].map(|kind| text(values[kind]));
            let [Some(module), Some(parent), Some(base), Some("class")] = named else {
                continue;
            };
            if values[COMPRESSED] != 0 {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    "the runtime image is compressed",
                ));
            }
            let place = (data.saturating_add(values[OFFSET]), values[UNCOMPRESSED]);
            match (parent, base) {
                (_, "package-info") => {}
                ("", "module-info") => modules.push((module, place)),
                _ => classes.push((module, parent, base, place)),
            }
        }

        let mut exported: FxHashSet<(&str, String)> = FxHashSet::default();
        for (module, (start, length)) in modules {
            let bytes = read_at(&mut file, start, length);
            let packages = bytes.and_then(|bytes| class_file::exported_packages(&bytes));
            for package in packages.unwrap_or_default() {
                exported.insert((module, package));
            }
        }
        let entries: Vec<Entry> = classes
            .into_iter()
            .filter(|(module, package, ..)| exported.contains(&(*module, (*package).to_owned())))
            .map(|(module, package, base, (start, length))| Entry {
                name: format!("{module}/{package}/{base}.class"),
                start,
                length,
            })
            .collect();
        if entries.is_empty() {
            return Err(unreadable());
        }
        Ok(Image { file, entries })
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn name(&self, index: usize) -> Option<&str> {
        self.entries.get(index).map(|entry| entry.name.as_str())
    }

    pub(crate) fn read(&mut self, index: usize) -> Option<Vec<u8>> {
        let entry = self.entries.get(index)?;
        read_at(&mut self.file, entry.start, entry.length)
    }

    /// The entry of this name, with its module or without.
    pub(crate) fn index_of(&self, name: &str) -> Option<usize> {
        self.entries.iter().position(|entry| {
            let without_module = entry.name.split_once('/').map(|(_, rest)| rest);
            entry.name == name || without_module == Some(name)
        })
    }
}

/// The attributes of one resource, by kind: each is a byte with its kind and length, then its
/// value.
fn read_attributes(mut bytes: &[u8]) -> [u64; 8] {
    let mut values = [0; 8];
    while let Some((head, rest)) = bytes.split_first() {
        let kind = usize::from(head >> 3);
        let length = usize::from(head & 7) + 1;
        let (Some(slot), Some(value)) = (values.get_mut(kind), rest.get(..length)) else {
            break;
        };
        if kind == 0 {
            break;
        }
        *slot = value
            .iter()
            .fold(0, |number, byte| (number << 8) | u64::from(*byte));
        bytes = &rest[length..];
    }
    values
}

fn read_at(file: &mut File, start: u64, length: u64) -> Option<Vec<u8>> {
    if length > MAX_ENTRY_BYTES {
        return None;
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = vec![0; usize::try_from(length).ok()?];
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

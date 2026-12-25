//! semadex: where the lines of a Kotlin class come from. The compiler copies inline functions into
//! their callers and gives the copies line numbers after the end of the file. The class file's
//! `SourceDebugExtension` says which lines of which file they are (JSR 45).

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Smap {
    /// `(number, file name, class)`, the class as `okio/Buffer`
    files: Vec<(u32, String, String)>,
    ranges: Vec<Range>,
}

#[derive(Debug, PartialEq, Eq)]
struct Range {
    file: u32,
    /// The first line there, how many, and the first line in this class.
    from: i32,
    count: i32,
    to: i32,
}

/// A line of some source file.
#[derive(Debug, PartialEq, Eq)]
pub struct Origin<'a> {
    pub file_name: &'a str,
    /// A class of the file, as `okio/Buffer`; its package tells files of one name apart.
    pub class: &'a str,
    pub line: i32,
}

/// `okio/Buffer` or `okio.Buffer` and `Buffer.kt` are `okio/Buffer.kt`.
pub fn path_of(class: &str, file_name: &str) -> String {
    match class.rsplit_once(['/', '.']) {
        Some((package, _)) => format!("{}/{file_name}", package.replace('.', "/")),
        None => file_name.to_owned(),
    }
}

impl Smap {
    pub fn parse(text: &str) -> Option<Smap> {
        let mut smap = Smap::default();
        let mut lines = text.lines().skip_while(|l| *l != "*S Kotlin").skip(1);
        let mut section = "";
        let mut file = 0;
        while let Some(line) = lines.next() {
            match line {
                "*F" | "*L" => section = line,
                _ if line.starts_with('*') => break,
                _ if section == "*F" => match line.strip_prefix("+ ") {
                    Some(named) => {
                        let (id, name) = named.split_once(' ')?;
                        let class = lines.next()?;
                        (smap.files).push((id.parse().ok()?, name.to_owned(), class.to_owned()));
                    }
                    None => {
                        let (id, name) = line.split_once(' ')?;
                        (smap.files).push((id.parse().ok()?, name.to_owned(), String::new()));
                    }
                },
                // `from#file,count:to`, where the file and the count may be left out.
                _ => {
                    let (source, to) = line.split_once(':')?;
                    let to = to.split(',').next()?.parse().ok()?;
                    let (source, count) = match source.split_once(',') {
                        Some((s, c)) => (s, c.parse().ok()?),
                        None => (source, 1),
                    };
                    let from = match source.split_once('#') {
                        Some((from, id)) => {
                            file = id.parse().ok()?;
                            from
                        }
                        None => source,
                    };
                    let from = from.parse().ok()?;
                    smap.ranges.push(Range {
                        file,
                        from,
                        count,
                        to,
                    });
                }
            }
        }
        (!smap.ranges.is_empty()).then_some(smap)
    }

    /// Where a line of the class comes from.
    pub fn origin(&self, line: i32) -> Option<Origin<'_>> {
        let range = (self.ranges.iter()).find(|r| r.to <= line && line - r.to < r.count)?;
        let (_, file_name, class) = self.files.iter().find(|(id, ..)| *id == range.file)?;
        Some(Origin {
            file_name,
            class,
            line: range.from + line - range.to,
        })
    }

    /// The parts of the class that come from a file, given by its path under the source root:
    /// the lines there, as `(first, count)`, and how far off they are in the class.
    pub fn parts_from(&self, path: &str) -> Vec<(i32, i32, i32)> {
        let is_it = |id: u32| {
            (self.files.iter()).any(|(i, name, class)| *i == id && path_of(class, name) == path)
        };
        let ranges = self.ranges.iter().filter(|r| is_it(r.file));
        ranges.map(|r| (r.from, r.count, r.to - r.from)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_lines_lead_back_to_their_file() {
        let text = "SMAP\nBuffer.kt\nKotlin\n*S Kotlin\n*F\n+ 1 Buffer.kt\nokio/Buffer\n+ 2 Util.kt\nokio/-SegmentedByteString\n*L\n1#1,641:1\n89#2:642\n70#2,3:643\n*S KotlinDebug\n*F\n+ 1 Buffer.kt\nokio/Buffer\n*L\n12#1:642\n*E\n";
        let smap = Smap::parse(text).unwrap();
        let origin = |line| smap.origin(line).map(|o| (o.file_name, o.line));
        assert_eq!(origin(12), Some(("Buffer.kt", 12)));
        assert_eq!(origin(642), Some(("Util.kt", 89)));
        assert_eq!(origin(645), Some(("Util.kt", 72)));
        assert_eq!(origin(646), None);
        assert_eq!(
            smap.parts_from("okio/Util.kt"),
            [(89, 1, 553), (70, 3, 573)]
        );
        assert_eq!(smap.parts_from("okio/Buffer.kt"), [(1, 641, 0)]);
        assert!(smap.parts_from("Util.kt").is_empty());
        assert_eq!(Smap::parse("no map"), None);
    }
}

//! Known vulnerabilities of libraries from Maven Central, as the OSV database has them (the GitHub Advisory Database
//! among others). All of them are downloaded, so no one is told what a project uses.

use crate::error::{Error, Result};
use crate::install::download;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const FROM: &str = "https://storage.googleapis.com/osv-vulnerabilities/Maven/all.zip";
/// A copy that is older is downloaded again.
const FRESH: Duration = Duration::from_secs(24 * 60 * 60);

/// What is known about one library in one report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Advisory {
    pub library: String,
    pub id: String,
    /// As others call it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cve: Option<String>,
    /// `critical`, `high`, `moderate`, `low`, or empty.
    pub severity: String,
    pub summary: String,
    pub ranges: Vec<Range>,
}

/// From the version that brought it to the one that ended it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Range {
    pub introduced: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<String>,
}

impl Range {
    fn has(&self, version: &str) -> bool {
        (self.introduced == "0" || compare(version, &self.introduced).is_ge())
            && self.fixed.as_ref().is_none_or(|f| compare(version, f).is_lt())
            && self.last.as_ref().is_none_or(|l| compare(version, l).is_le())
    }
}

impl Advisory {
    pub fn of(&self, version: &str) -> Option<&Range> {
        self.ranges.iter().find(|r| r.has(version))
    }

    pub fn name(&self) -> &str {
        self.cve.as_deref().unwrap_or(&self.id)
    }

    pub fn weight(&self) -> usize {
        weight(&self.severity)
    }
}

pub fn weight(severity: &str) -> usize {
    ["low", "moderate", "high", "critical"].iter().position(|s| *s == severity).map_or(0, |n| n + 1)
}

pub struct Known {
    /// By library.
    pub reports: BTreeMap<String, Vec<Advisory>>,
    /// How old the copy is, if it could not be renewed.
    pub old: Option<String>,
}

pub fn about(libraries: &HashSet<&str>) -> Result<Known> {
    let set = |name| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let cache = set("XDG_CACHE_HOME").or_else(|| Some(set("HOME")?.join(".cache"))).unwrap_or_else(std::env::temp_dir).join("semadex/advisories");
    let file = cache.join("maven-1.jsonl");
    let age = std::fs::metadata(&file).and_then(|m| m.modified()).ok().map(|t| SystemTime::now().duration_since(t).unwrap_or_default());
    let mut old = None;
    if age.is_none_or(|a| a > FRESH)
        && let Err(e) = renew(&cache, &file)
    {
        let Some(age) = age else { return Err(Error::new(e.kind, format!("the known vulnerabilities could not be downloaded: {}", e.message))) };
        old = Some(format!("the known vulnerabilities are {} days old, as they could not be downloaded: {}", age.as_secs() / 86400, e.message));
    }
    let lines = BufReader::new(std::fs::File::open(&file).map_err(|e| Error::io(file.display(), e))?).lines();
    let mut reports: BTreeMap<String, Vec<Advisory>> = BTreeMap::new();
    for line in lines {
        let line = line.map_err(|e| Error::io(file.display(), e))?;
        // The name comes first, so that most lines need no reading.
        let name = line.strip_prefix("{\"library\":\"").and_then(|l| l.split('"').next());
        if name.is_some_and(|n| libraries.contains(n)) {
            let a: Advisory = serde_json::from_str(&line).map_err(|e| Error::io(file.display(), e))?;
            reports.entry(a.library.clone()).or_default().push(a);
        }
    }
    Ok(Known { reports, old })
}

fn renew(cache: &Path, file: &Path) -> Result<()> {
    std::fs::create_dir_all(cache).map_err(|e| Error::io(cache.display(), e))?;
    let own = std::process::id();
    let (zip, part) = (cache.join(format!(".all-{own}.zip")), cache.join(format!(".maven-{own}")));
    let done = download(FROM, &zip).and_then(|()| {
        let bytes = std::fs::read(&zip).map_err(|e| Error::io(zip.display(), e))?;
        let mut out = BufWriter::new(std::fs::File::create(&part).map_err(|e| Error::io(part.display(), e))?);
        for text in entries(&bytes).ok_or_else(|| Error::io(FROM, "not a zip file that can be read"))? {
            let v: Value = serde_json::from_slice(&text).map_err(|e| Error::io(FROM, e))?;
            for a in read(&v) {
                writeln!(out, "{}", serde_json::to_string(&a).unwrap_or_default()).map_err(|e| Error::io(part.display(), e))?;
            }
        }
        out.flush().map_err(|e| Error::io(part.display(), e))?;
        std::fs::rename(&part, file).map_err(|e| Error::io(file.display(), e))
    });
    let _ = std::fs::remove_file(&zip);
    let _ = std::fs::remove_file(&part);
    done
}

/// One for each library of a report.
fn read(v: &Value) -> Vec<Advisory> {
    if !v["withdrawn"].is_null() {
        return Vec::new();
    }
    let text = |v: &Value| v.as_str().unwrap_or("").to_owned();
    let mut all: Vec<Advisory> = Vec::new();
    for a in v["affected"].as_array().into_iter().flatten().filter(|a| a["package"]["ecosystem"] == "Maven") {
        let mut ranges = Vec::new();
        for events in a["ranges"].as_array().into_iter().flatten().filter_map(|r| r["events"].as_array()) {
            for e in events {
                if let Some(i) = e["introduced"].as_str() {
                    ranges.push(Range { introduced: i.into(), fixed: None, last: None });
                } else if let Some(r) = ranges.last_mut() {
                    r.fixed = e["fixed"].as_str().map(str::to_owned).or(r.fixed.take());
                    r.last = e["last_affected"].as_str().map(str::to_owned).or(r.last.take());
                }
            }
        }
        if ranges.is_empty() {
            let only = a["versions"].as_array().into_iter().flatten().filter_map(Value::as_str);
            ranges = only.map(|v| Range { introduced: v.into(), fixed: None, last: Some(v.into()) }).collect();
        }
        let library = text(&a["package"]["name"]);
        if let Some(known) = all.iter_mut().find(|k| k.library == library) {
            known.ranges.append(&mut ranges);
            continue;
        }
        let id = text(&v["id"]);
        let severity = if id.starts_with("MAL-") { "critical".into() } else { text(&v["database_specific"]["severity"]).to_lowercase() };
        let cve = v["aliases"].as_array().into_iter().flatten().filter_map(Value::as_str).find(|a| a.starts_with("CVE-")).map(str::to_owned);
        let summary = Some(text(&v["summary"])).filter(|s| !s.is_empty()).unwrap_or_else(|| text(&v["details"]).lines().next().unwrap_or("").to_owned());
        all.push(Advisory { library, id, cve, severity, summary, ranges });
    }
    all
}

/// The files of a zip archive.
fn entries(zip: &[u8]) -> Option<impl Iterator<Item = Vec<u8>>> {
    let two = |at: usize| Some(u16::from_le_bytes(zip.get(at..at + 2)?.try_into().ok()?) as usize);
    let four = |at: usize| Some(u32::from_le_bytes(zip.get(at..at + 4)?.try_into().ok()?) as usize);
    let end = (0..=zip.len().checked_sub(22)?).rev().take(1 << 16).find(|at| zip[*at..].starts_with(b"PK\x05\x06"))?;
    let (count, mut at) = (two(end + 10)?, four(end + 16)?);
    let mut found = Vec::with_capacity(count);
    for _ in 0..count {
        if !zip.get(at..)?.starts_with(b"PK\x01\x02") {
            return None;
        }
        let (method, size, start) = (two(at + 10)?, four(at + 20)?, four(at + 42)?);
        let data = start + 30 + two(start + 26)? + two(start + 28)?;
        found.push((method, zip.get(data..data + size)?));
        at += 46 + two(at + 28)? + two(at + 30)? + two(at + 32)?;
    }
    Some(found.into_iter().filter_map(|(method, data)| if method == 0 { Some(data.to_vec()) } else { miniz_oxide::inflate::decompress_to_vec(data).ok() }))
}

#[derive(Debug, PartialEq)]
enum Part {
    Word(usize, String),
    /// `1-2`, which comes before `1.2`.
    Dashed(u64),
    Number(u64),
}

/// As Maven orders versions: `1.0-rc1` before `1.0`, `1.0` like `1`, `1.0` before `1.0.1`.
pub fn compare(a: &str, b: &str) -> Ordering {
    let (a, b) = (parts(a), parts(b));
    let none = Part::Word(QUALIFIERS.len(), String::new());
    for n in 0..a.len().max(b.len()) {
        let order = match (a.get(n), b.get(n)) {
            (Some(a), Some(b)) => order(a, b),
            (Some(a), None) => order(a, &none),
            (None, Some(b)) => order(&none, b),
            (None, None) => Ordering::Equal,
        };
        if order.is_ne() {
            return order;
        }
    }
    Ordering::Equal
}

/// Those that come before a release.
const QUALIFIERS: [&str; 5] = ["alpha", "beta", "milestone", "rc", "snapshot"];

fn order(a: &Part, b: &Part) -> Ordering {
    let kind = |p: &Part| match p {
        Part::Word(..) => 0,
        Part::Dashed(_) => 1,
        Part::Number(_) => 2,
    };
    match (a, b) {
        (Part::Word(x, s), Part::Word(y, t)) => x.cmp(y).then_with(|| s.cmp(t)),
        (Part::Dashed(x), Part::Dashed(y)) | (Part::Number(x), Part::Number(y)) => x.cmp(y),
        _ => kind(a).cmp(&kind(b)),
    }
}

fn parts(version: &str) -> Vec<Part> {
    let version = version.to_lowercase();
    let mut all: Vec<Part> = Vec::new();
    let trim = |all: &mut Vec<Part>| {
        while matches!(all.last(), Some(Part::Number(0) | Part::Dashed(0))) || matches!(all.last(), Some(Part::Word(n, s)) if *n == QUALIFIERS.len() && s.is_empty()) {
            all.pop();
        }
    };
    let mut rest = version.split('+').next().unwrap_or("");
    let mut dashed = false;
    while let Some(c) = rest.chars().next() {
        if matches!(c, '.' | '-' | '_') {
            dashed = c != '.';
            if dashed {
                trim(&mut all);
            }
            rest = &rest[1..];
            continue;
        }
        let digits = c.is_ascii_digit();
        let end = rest.find(|c: char| matches!(c, '.' | '-' | '_') || c.is_ascii_digit() != digits).unwrap_or(rest.len());
        let (own, after) = rest.split_at(end);
        if digits {
            let n = own.parse().unwrap_or(u64::MAX);
            all.push(if dashed { Part::Dashed(n) } else { Part::Number(n) });
            dashed = false;
        } else {
            let before_digit = after.starts_with(|c: char| c.is_ascii_digit());
            let word = match own {
                "a" if before_digit => "alpha",
                "b" if before_digit => "beta",
                "m" if before_digit => "milestone",
                "cr" => "rc",
                "ga" | "final" | "release" => "",
                w => w,
            };
            trim(&mut all);
            all.push(match QUALIFIERS.iter().position(|q| *q == word) {
                Some(n) => Part::Word(n, String::new()),
                None if word.is_empty() => Part::Word(QUALIFIERS.len(), String::new()),
                None => Part::Word(QUALIFIERS.len() + if word == "sp" { 1 } else { 2 }, word.into()),
            });
            dashed = true;
        }
        rest = after;
    }
    trim(&mut all);
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn versions_are_ordered_as_maven_does() {
        let ordered = ["1.0-alpha-1", "1.0-alpha2", "1.0-beta1", "1.0-m1", "1.0-rc1", "1.0-SNAPSHOT", "1", "1.0-sp1", "1.0-jre", "1-1", "1.0.1", "1.2-rc1", "1.2", "1.10", "2.0.0.RELEASE", "2.0.1.RELEASE", "2.17.0", "2.17.1", "20240303"];
        for (n, a) in ordered.iter().enumerate() {
            for (m, b) in ordered.iter().enumerate() {
                assert_eq!(compare(a, b), n.cmp(&m), "{a} {b}");
            }
        }
        for (a, b) in [("1.0", "1"), ("1.0.0", "1.0"), ("1.0.Final", "1.0"), ("1.0-ga", "1.0"), ("1.0-CR1", "1.0-rc1"), ("2.0.0.RELEASE", "2")] {
            assert_eq!(compare(a, b), Ordering::Equal, "{a} {b}");
        }
    }

    #[test]
    fn a_report_names_the_versions_it_is_about() {
        let event = |i: &str, f: &str| json!({"type": "ECOSYSTEM", "events": [{"introduced": i}, {"fixed": f}]});
        let of = |name: &str, ranges: Value| json!({"package": {"ecosystem": "Maven", "name": name}, "ranges": ranges});
        let v = json!({
            "id": "GHSA-1", "aliases": ["CVE-2021-1"], "summary": "Bad", "database_specific": {"severity": "HIGH"},
            "affected": [of("a:b", json!([event("0", "1.3")])), of("a:b", json!([event("2.0", "2.1.1")])), of("a:c", json!([])), json!({"package": {"ecosystem": "npm", "name": "x"}})],
        });
        let all = read(&v);
        assert_eq!(all.iter().map(|a| a.library.as_str()).collect::<Vec<_>>(), ["a:b", "a:c"]);
        let fixed = |v: &str| all[0].of(v).and_then(|r| r.fixed.as_deref());
        assert_eq!([fixed("1.2.9"), fixed("1.3"), fixed("2.0"), fixed("2.1.1")], [Some("1.3"), None, Some("2.1.1"), None]);
        assert_eq!((all[0].name(), all[0].severity.as_str()), ("CVE-2021-1", "high"));
        assert!(serde_json::to_string(&all[0]).unwrap().starts_with("{\"library\":\"a:b\""));
        let mut withdrawn = v.clone();
        withdrawn["withdrawn"] = json!("2024-01-01T00:00:00Z");
        assert!(read(&withdrawn).is_empty());
    }

    #[test]
    fn a_zip_file_is_read() {
        let packed = miniz_oxide::deflate::compress_to_vec(b"{\"a\": 1}", 6);
        let mut zip = Vec::new();
        let mut directory = Vec::new();
        for (method, data) in [(8u16, packed.as_slice()), (0, b"{}")] {
            let start = zip.len() as u32;
            let sizes = [(data.len() as u32).to_le_bytes(), 8u32.to_le_bytes()].concat();
            zip.extend([b"PK\x03\x04\x14\0\0\0".as_slice(), &method.to_le_bytes(), &[0; 8], &sizes, &1u16.to_le_bytes(), &0u16.to_le_bytes(), b"a", data].concat());
            directory.extend([b"PK\x01\x02\x14\0\x14\0\0\0".as_slice(), &method.to_le_bytes(), &[0; 8], &sizes, &1u16.to_le_bytes(), &[0; 12], &start.to_le_bytes(), b"a"].concat());
        }
        let at = zip.len() as u32;
        let size = directory.len() as u32;
        zip.extend(directory);
        zip.extend([b"PK\x05\x06\0\0\0\0\x02\0\x02\0".as_slice(), &size.to_le_bytes(), &at.to_le_bytes(), &[0; 2]].concat());
        let read: Vec<Vec<u8>> = entries(&zip).unwrap().collect();
        assert_eq!(read, [b"{\"a\": 1}".to_vec(), b"{}".to_vec()]);
        assert!(entries(b"no archive, but long enough").is_none());
    }
}

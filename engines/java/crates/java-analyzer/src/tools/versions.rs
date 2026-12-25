//! semadex: versions, and the ranges of them that Minecraft mods write: Fabric's and Quilt's
//! `>=1.2 <2`, `~1.20.1` and `1.20.x`, and the `[47,)` of Forge and NeoForge.

use std::cmp::Ordering;

use serde_json::Value;

/// Numbers, and the words of a version before the release, such as `beta.1`.
#[derive(Debug, Clone)]
pub struct Version {
    core: Vec<u64>,
    before: Vec<String>,
}

impl Version {
    /// `None` for what has no order, such as the snapshot `23w13a`.
    pub fn parse(text: &str) -> Option<Version> {
        let text = text.trim().split('+').next()?;
        let end = text.find(|c: char| !c.is_ascii_digit() && c != '.');
        let (core, rest) = text.split_at(end.unwrap_or(text.len()));
        let odd = rest.starts_with(|c| !matches!(c, '-' | '_')) && !core.ends_with('.');
        if core.is_empty() || odd {
            return None;
        }
        let core = core.trim_end_matches('.').split('.');
        let words = rest.split(['.', '-', '_']).filter(|w| !w.is_empty());
        Some(Version {
            core: core.map(|n| n.parse().ok()).collect::<Option<_>>()?,
            before: words.map(str::to_owned).collect(),
        })
    }

    fn release(&self) -> Version {
        Version::of(self.core.clone())
    }

    fn of(core: Vec<u64>) -> Version {
        let before = Vec::new();
        Version { core, before }
    }

    /// The next one that differs at `at`: of `1.20.4` and 1 it is `1.21`.
    fn next(&self, at: usize) -> Version {
        let mut core: Vec<u64> = self.core.iter().copied().take(at + 1).collect();
        core.resize(at + 1, 0);
        core[at] += 1;
        Version::of(core)
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Version) -> Ordering {
        let at = |v: &Version, i: usize| v.core.get(i).copied().unwrap_or(0);
        for i in 0..self.core.len().max(other.core.len()) {
            match at(self, i).cmp(&at(other, i)) {
                Ordering::Equal => {}
                different => return different,
            }
        }
        match (self.before.is_empty(), other.before.is_empty()) {
            (true, false) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
            _ => {}
        }
        for (a, b) in self.before.iter().zip(&other.before) {
            let order = match (a.parse::<u64>(), b.parse::<u64>()) {
                (Ok(a), Ok(b)) => a.cmp(&b),
                (Ok(_), Err(_)) => Ordering::Less,
                (Err(_), Ok(_)) => Ordering::Greater,
                _ => a.cmp(b),
            };
            if order != Ordering::Equal {
                return order;
            }
        }
        self.before.len().cmp(&other.before.len())
    }
}

impl PartialEq for Version {
    /// `1.2` is `1.2.0`.
    fn eq(&self, other: &Version) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Version {}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Version) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// From a version to another, without the other where `below` says so.
#[derive(Debug, Clone, Default)]
struct Span {
    from: Option<(Version, bool)>,
    to: Option<(Version, bool)>,
    /// Versions before the release count as the release.
    released: bool,
}

impl Span {
    fn has(&self, v: &Version) -> bool {
        let compared = if self.released {
            v.release()
        } else {
            v.clone()
        };
        let above = |(low, own): &(Version, bool)| v > low || (*own && v == low);
        let below = |(high, own): &(Version, bool)| compared < *high || (*own && compared == *high);
        self.from.as_ref().is_none_or(above) && self.to.as_ref().is_none_or(below)
    }
}

/// Any of these, of which all parts hold.
#[derive(Debug)]
pub struct Range(Vec<Vec<Span>>);

impl Range {
    pub fn has(&self, v: &Version) -> bool {
        self.0.iter().any(|all| all.iter().all(|s| s.has(v)))
    }

    /// A text, a list of which one has to hold, or Quilt's `{"any": []}` and `{"all": []}`.
    pub fn of_fabric(value: &Value) -> Result<Range, String> {
        let any = |list: &Vec<Value>| {
            let all: Vec<Range> = list
                .iter()
                .map(Range::of_fabric)
                .collect::<Result<_, _>>()?;
            Ok(Range(all.into_iter().flat_map(|r| r.0).collect()))
        };
        match value {
            Value::String(s) => Ok(Range(vec![terms(s)?])),
            Value::Array(list) => any(list),
            Value::Object(o) if o.len() == 1 => match (o.get("any"), o.get("all")) {
                (Some(Value::Array(list)), _) => any(list),
                (_, Some(Value::Array(list))) => {
                    let mut both = vec![Vec::new()];
                    for r in list {
                        let r = Range::of_fabric(r)?;
                        let join = |a: &Vec<Span>| {
                            let a = a.clone();
                            r.0.iter().map(move |b| [&a[..], &b[..]].concat())
                        };
                        both = both.iter().flat_map(join).collect();
                    }
                    Ok(Range(both))
                }
                _ => Err("it has neither `any` nor `all`".to_owned()),
            },
            _ => Err("it is neither text nor a list".to_owned()),
        }
    }

    pub fn of_maven(text: &str) -> Result<Range, String> {
        let text = text.trim();
        if !text.starts_with(['[', '(']) {
            // A bare version is only a wish.
            return match text.contains(['[', ']', '(', ')', ',']) {
                true => Err("a range starts with [ or (".to_owned()),
                false => Ok(Range(vec![Vec::new()])),
            };
        }
        let mut out = Vec::new();
        let mut rest = text;
        loop {
            if !rest.starts_with(['[', '(']) {
                return Err(format!("`{rest}` does not start with [ or ("));
            }
            let end = rest.find([']', ')']).ok_or("a range is not closed")?;
            let (own_low, own_high) = (rest.starts_with('['), rest[end..].starts_with(']'));
            let bounds: Vec<&str> = rest[1..end].split(',').map(str::trim).collect();
            let bound = |text: &str, own: bool| match text {
                "" => Ok(None),
                _ => match Version::parse(text) {
                    Some(v) => Ok(Some((v, own))),
                    None => Err(format!("`{text}` is no version number")),
                },
            };
            let (from, to) = match bounds[..] {
                [one] if own_low && own_high && !one.is_empty() => {
                    (bound(one, true)?, bound(one, true)?)
                }
                [low, high] => (bound(low, own_low)?, bound(high, own_high)?),
                _ => return Err(format!("`{}` is no range", &rest[..=end])),
            };
            let released = false;
            out.push(vec![Span { from, to, released }]);
            rest = rest[end + 1..].trim_start();
            match rest.strip_prefix(',') {
                Some(more) => rest = more.trim_start(),
                None if rest.is_empty() => return Ok(Range(out)),
                None => return Err(format!("`{rest}` is too much")),
            }
        }
    }
}

/// `>=0.15 <1`: all of them have to hold.
fn terms(text: &str) -> Result<Vec<Span>, String> {
    let mut out = Vec::new();
    for term in text.split_whitespace().filter(|t| *t != "*") {
        let body = term.trim_start_matches(['>', '<', '=', '~', '^']);
        let sign = &term[..term.len() - body.len()];
        let parts: Vec<&str> = body
            .split(['+', '-'])
            .next()
            .unwrap_or("")
            .split('.')
            .collect();
        let wild = |p: &&str| matches!(*p, "x" | "X" | "*");
        if let Some(at) = parts.iter().position(|p| wild(&p)) {
            if !matches!(sign, "" | "=") || !parts[at..].iter().all(|p| wild(&p)) {
                return Err(format!("`{term}` is no version range"));
            }
            let Some(low) = Version::parse(&parts[..at].join(".")) else {
                continue;
            };
            out.push(Span {
                to: Some((low.next(at - 1), false)),
                from: Some((low, true)),
                released: true,
            });
            continue;
        }
        let v = Version::parse(body).ok_or_else(|| format!("`{body}` is no version number"))?;
        let mut span = Span::default();
        match sign {
            ">=" => span.from = Some((v, true)),
            ">" => span.from = Some((v, false)),
            "<=" => span.to = Some((v, true)),
            "<" => span.to = Some((v, false)),
            "" | "=" => (span.from, span.to) = (Some((v.clone(), true)), Some((v, true))),
            "~" | "^" => {
                let at = usize::from(sign == "~" && v.core.len() > 1);
                span.to = Some((v.next(at), false));
                span.from = Some((v, true));
                span.released = true;
            }
            _ => return Err(format!("`{term}` is no version range")),
        }
        out.push(span);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_hold_what_the_loaders_accept() {
        let fabric = |range: &str, v: &str| {
            let range = Range::of_fabric(&Value::from(range)).unwrap();
            range.has(&Version::parse(v).unwrap())
        };
        for (range, yes, no) in [
            (">=0.15", "0.15.0", "0.14.9"),
            (">=1.2 <2", "1.9+build.3", "2.0"),
            ("~1.20.1", "1.20.4", "1.21"),
            ("^2.1", "2.9", "3.0-beta.1"),
            ("1.20.x", "1.20.6", "1.21.0"),
            ("1.20", "1.20.0", "1.20.1"),
            (">=1.0-beta.2", "1.0-beta.10", "1.0-beta.1"),
        ] {
            assert!(fabric(range, yes), "{range} has {yes}");
            assert!(!fabric(range, no), "{range} has not {no}");
        }
        assert!(fabric("*", "0.1"));
        assert!(Range::of_fabric(&Value::from(">=x")).is_err());

        let maven = |range: &str, v: &str| {
            Range::of_maven(range)
                .unwrap()
                .has(&Version::parse(v).unwrap())
        };
        assert!(maven("[47,)", "47.2.0") && !maven("[47,)", "46"));
        assert!(maven("[1.20.1,1.21)", "1.20.1") && !maven("[1.20.1,1.21)", "1.21"));
        assert!(maven("[1.0]", "1") && maven("[1],[3,4]", "3.5") && !maven("[1],[3,4]", "2"));
        assert!(Range::of_maven("[1").is_err() && Range::of_maven("[1,2").is_err());
        assert_eq!(Version::parse("23w13a"), None);
    }
}

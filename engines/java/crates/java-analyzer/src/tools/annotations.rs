//! semadex: what carries an annotation in the libraries of a project.

use classfile::code::{Annotation, ElementValue};
use rayon::prelude::*;
use serde_json::json;

use super::{jars::class_of, names, rows, Answer, Args, Tools};

const USAGE: &str = "annotated ANNOTATION [--where key=value]... [--in LIBRARY]... [--jar JAR]... [--limit N]; ANNOTATION is a full or simple name";

pub fn run(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let mut args = Args::new(args, USAGE);
    let limit = args.limit(50)?;
    let mut filters = Vec::new();
    for w in args.values("--where") {
        let Some((k, v)) = w.split_once('=') else {
            anyhow::bail!("--where takes key=value");
        };
        filters.push((k.to_owned(), v.trim_matches('"').to_owned()));
    }
    let archives = cx.archives(&mut args)?;
    let wanted = args.done(1, 1)?.remove(0);
    let name = wanted.trim_start_matches('@').to_owned();
    let is_it = |a: &&Annotation| {
        let have = class_of(&a.desc)
            .map(|n| names::dotted(&n))
            .unwrap_or_default();
        have == name || have.ends_with(&format!(".{name}"))
    };
    let kept = |a: &&Annotation| {
        filters.iter().all(|(k, v)| {
            let value = a.elements.iter().find(|(n, _)| n == k);
            value.is_some_and(|(_, have)| equals(have, v))
        })
    };
    let lists: Vec<Vec<_>> = archives
        .par_iter()
        .map(|archive| {
            let mut out = Vec::new();
            let simple = name.rsplit('.').next().unwrap_or("");
            archive.each_with(simple, &mut |c, _| {
                let mut look = |list: &[Annotation], kind: &str, symbol: &dyn Fn() -> String| {
                    for a in list.iter().filter(is_it).filter(kept) {
                        let (symbol, text) = (symbol(), names::annotation(a));
                        let line = format!("{kind} {symbol}  {text}  [{}]", archive.name());
                        let data = json!({ "kind": kind, "symbol": symbol, "annotation": text, "archive": archive.name() });
                        out.push((line, data));
                    }
                };
                look(&c.annotations, "class", &|| names::dotted(&c.name));
                for f in &c.fields {
                    look(&f.annotations, "field", &|| format!("{}#{}", names::dotted(&c.name), f.name));
                }
                for m in &c.methods {
                    look(&m.annotations, "method", &|| names::of_method(&c, m));
                    for list in &m.parameter_annotations {
                        look(list, "parameter of", &|| names::of_method(&c, m));
                    }
                }
            });
            out
        })
        .collect();
    let found = lists.into_iter().flatten().collect();
    Ok(rows(
        found,
        limit,
        format!("nothing in the libraries carries @{name} like that"),
    ))
}

/// Whether a value is the one written: as shown, a text without its quotes, a constant by its
/// simple name, or one entry of a list.
fn equals(have: &ElementValue, want: &str) -> bool {
    match have {
        ElementValue::Str(s) => String::from_utf16_lossy(s) == want,
        ElementValue::Enum(_, name) if name == want => true,
        ElementValue::Array(list) if list.iter().any(|v| equals(v, want)) => true,
        _ => names::element(have) == want,
    }
}

//! semadex: which code inside the libraries uses a type or member, exact, from their class files.

use std::collections::HashSet;

use classfile::code::CodeClass;
use decompiler::PoolUse;
use rayon::prelude::*;
use serde_json::json;

use super::{names, rows, Answer, Args, Tools};

const USAGE: &str =
    "library-uses TYPE[#member] [--in LIBRARY]... [--jar JAR]... [--limit N]; TYPE is a full name";

pub fn run(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let mut args = Args::new(args, USAGE);
    let limit = args.limit(50)?;
    let archives = cx.archives(&mut args)?;
    let wanted = args.done(1, 1)?.remove(0);
    let (ty, member) = match wanted.split_once('#') {
        Some((t, m)) => (t, Some(m)),
        None => (wanted.as_str(), None),
    };
    let (member, params) = match member.and_then(|m| m.split_once('(')) {
        Some((m, p)) => (Some(m), Some(format!("({p}"))),
        None => (member, None),
    };
    // A call through a subtype names the subtype, so those count as well.
    let class_paths = cx.snap.analysis.class_paths()?;
    let mut owners: HashSet<String> = HashSet::from([ty.to_owned()]);
    if member.is_some() {
        for p in 0..class_paths.platform_count() as u32 {
            let view = class_paths.view(p);
            let known = view
                .summaries()
                .iter()
                .find(|s| names::dotted(&s.name) == ty);
            let mut queue: Vec<String> = known.map(|s| s.name.to_string()).into_iter().collect();
            while let Some(n) = queue.pop() {
                for s in view.direct_subtypes(&n) {
                    if owners.insert(names::dotted(&s.name)) {
                        queue.push(s.name.to_string());
                    }
                }
            }
        }
    }
    let simple = ty.rsplit('.').next().unwrap_or(ty);
    let hit = |c: &CodeClass, what: PoolUse, i: u16| -> Option<&'static str> {
        let word = match what {
            PoolUse::Constant | PoolUse::Type => "type",
            PoolUse::New => "new",
            PoolUse::Read => "read",
            PoolUse::Write => "write",
            PoolUse::Call => "call",
            PoolUse::Dynamic => "reference",
        };
        let is_member = |m: &classfile::code::MemberRef| {
            if !owners.contains(&names::dotted(&m.owner)) {
                return false;
            }
            let Some(member) = member else { return false };
            let named = m.name == member || (m.name == "<init>" && member == simple);
            let list = || names::params(&m.descriptor);
            named
                && params
                    .as_ref()
                    .is_none_or(|p| list().replace(' ', "") == p.replace(' ', ""))
        };
        match what {
            PoolUse::Constant | PoolUse::Type | PoolUse::New => {
                let class = c.pool.class_name(i)?;
                (member.is_none() && names::dotted(class.trim_start_matches(['[', 'L'])) == ty)
                    .then_some(word)
            }
            // A lambda or method reference names the method among its arguments.
            PoolUse::Dynamic => {
                let (at, ..) = c.pool.dynamic(i)?;
                let list = &c.bootstrap_methods.get(at as usize)?.arguments;
                let handles = list.iter().filter_map(|i| c.pool.method_handle(*i));
                handles
                    .into_iter()
                    .any(|h| is_member(&h.member))
                    .then_some(word)
            }
            _ => {
                let m = c.pool.member(i)?;
                match member {
                    None => (names::dotted(&m.owner) == ty).then_some(word),
                    Some(_) => is_member(&m).then_some(word),
                }
            }
        }
    };
    let lists: Vec<Vec<_>> = archives
        .par_iter()
        .map(|a| {
            let mut out = Vec::new();
            // A constructor's name is not in the class files, its type's is.
            let text = member.filter(|m| *m != simple).unwrap_or(simple);
            a.each_with(text, &mut |c, _| {
                // The type's own code is no use of it.
                if names::dotted(&c.name) == ty
                    || names::dotted(&c.name).starts_with(&format!("{ty}."))
                {
                    return;
                }
                let supers = c.super_name.iter().chain(&c.interfaces);
                if member.is_none() && supers.into_iter().any(|s| names::dotted(s) == ty) {
                    let symbol = names::dotted(&c.name);
                    let data = json!({ "use": "subtype", "symbol": symbol, "archive": a.name() });
                    out.push((format!("subtype  {symbol}  [{}]", a.name()), data));
                }
                for m in &c.methods {
                    let Some(code) = &m.code else { continue };
                    let mut words: Vec<&str> = Vec::new();
                    for (what, i) in decompiler::pool_uses(&code.bytecode) {
                        if let Some(w) = hit(&c, what, i).filter(|w| !words.contains(w)) {
                            words.push(w);
                        }
                    }
                    for w in words {
                        let symbol = names::of_method(&c, m);
                        let data = json!({ "use": w, "symbol": symbol, "archive": a.name() });
                        out.push((format!("{w}  {symbol}  [{}]", a.name()), data));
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
        format!("no library uses `{wanted}`; TYPE has to be a full name"),
    ))
}

//! What Xdebug sends: XML elements with a length in front, and PHP values inside them.

use std::io::{BufRead, Read};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

/// Levels of a value that are shown.
const DEPTH: usize = 3;
/// How much of a value Xdebug is asked for. One level more, because an enum's case is inside it.
pub const LIMITS: [(&str, usize); 3] = [("max_depth", DEPTH + 1), ("max_children", 24), ("max_data", 1000)];

/// One XML element.
#[derive(Default, Debug)]
pub struct Node {
    pub name: String,
    attributes: Vec<(String, String)>,
    pub children: Vec<Node>,
    text: String,
}

impl Node {
    fn from(n: roxmltree::Node) -> Self {
        Self {
            name: n.tag_name().name().to_owned(),
            attributes: n.attributes().map(|a| (a.name().to_owned(), a.value().to_owned())).collect(),
            children: n.children().filter(|c| c.is_element()).map(Node::from).collect(),
            text: n.children().filter(|c| c.is_text()).filter_map(|c| c.text()).collect(),
        }
    }

    pub fn parse(xml: &str) -> Option<Self> {
        // Xdebug lets through what XML forbids.
        let clean: String = xml.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t')).collect();
        let clean = clean.replace("&#0;", "");
        roxmltree::Document::parse(&clean).ok().map(|d| Self::from(d.root_element()))
    }

    pub fn get(&self, name: &str) -> &str {
        self.attributes.iter().find(|(n, _)| n == name).map_or("", |(_, v)| v)
    }

    pub fn number(&self, name: &str) -> usize {
        self.get(name).parse().unwrap_or(0)
    }

    pub fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    pub fn text(&self) -> String {
        if self.get("encoding") == "base64" {
            return String::from_utf8_lossy(&BASE64.decode(self.text.trim()).unwrap_or_default()).into_owned();
        }
        self.text.clone()
    }

    /// `name` and `classname` of a property move to elements when they hold odd characters.
    fn said(&self, name: &str) -> String {
        self.child(name).map_or_else(|| self.get(name).to_owned(), Node::text)
    }
}

/// The next packet: its length, a zero, that many bytes, and a zero.
pub fn read(r: &mut impl BufRead) -> Option<Node> {
    loop {
        let mut length = Vec::new();
        r.read_until(0, &mut length).ok()?;
        let length: usize = std::str::from_utf8(length.strip_suffix(&[0])?).ok()?.parse().ok()?;
        let mut xml = Vec::new();
        (&mut *r).take(length as u64 + 1).read_to_end(&mut xml).ok()?;
        if xml.len() <= length {
            return None;
        }
        xml.pop();
        if let Some(n) = Node::parse(&String::from_utf8_lossy(&xml)) {
            return Some(n);
        }
    }
}

pub fn encoded(code: &str) -> String {
    BASE64.encode(code)
}

/// A path as the URL Xdebug knows it by, and back.
pub fn url(path: &str) -> String {
    let mut out = String::from("file://");
    let normalized;
    let body = if path.as_bytes().get(1) == Some(&b':') && path.as_bytes()[0].is_ascii_alphabetic() {
        normalized = format!("/{}", path.replace('\\', "/"));
        &normalized
    } else if let Some(unc) = path.strip_prefix(r"\\") {
        normalized = unc.replace('\\', "/");
        &normalized
    } else {
        path
    };
    let drive_colon = body.as_bytes().first() == Some(&b'/') && body.as_bytes().get(2) == Some(&b':') && body.as_bytes()[1].is_ascii_alphabetic();
    for (idx, b) in body.bytes().enumerate() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) || (drive_colon && idx == 2 && b == b':') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn path(url: &str) -> Option<String> {
    let from = url.strip_prefix("file://")?.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < from.len() {
        let hex = from.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        match (from[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    let decoded = String::from_utf8_lossy(&out).into_owned();
    let decoded = decoded.strip_prefix("localhost").filter(|rest| rest.starts_with('/')).unwrap_or(&decoded);
    if decoded.as_bytes().first() == Some(&b'/') && decoded.as_bytes().get(2) == Some(&b':') && decoded.as_bytes()[1].is_ascii_alphabetic() {
        let mut p = decoded[1..].to_owned();
        if let Some(first) = p.as_bytes().first().copied() {
            p.replace_range(..1, &(first.to_ascii_uppercase() as char).to_string());
        }
        return Some(if cfg!(windows) { p.replace('/', "\\") } else { p });
    }
    if cfg!(windows) && !decoded.starts_with('/') && decoded.contains('/') {
        return Some(format!(r"\\{}", decoded.replace('/', "\\")));
    }
    Some(decoded.to_owned())
}

/// The name of a variable, and nothing for one that has no value yet.
pub fn variable(p: &Node) -> Option<(String, String)> {
    (p.get("type") != "uninitialized").then(|| (p.said("name"), value(p)))
}

/// A value the way PHP code would write it, objects as `Cart { items: [1, 2] }`.
pub fn value(p: &Node) -> String {
    at_level(p, 0)
}

fn at_level(p: &Node, level: usize) -> String {
    let text = || p.child("value").map_or_else(|| p.text(), Node::text);
    match p.get("type") {
        "bool" => if text() == "1" { "true" } else { "false" }.to_owned(),
        "string" => {
            let t = text();
            let size = p.number("size");
            let whole = if size > t.len() { format!("… ({size} bytes)") } else { String::new() };
            quoted(&t) + &whole
        }
        "array" => {
            let items: Vec<&Node> = p.children.iter().filter(|c| c.name == "property").collect();
            if items.is_empty() || level >= DEPTH {
                return match p.number("numchildren") {
                    0 => "[]".to_owned(),
                    n => format!("array({n})"),
                };
            }
            let list = items.iter().enumerate().all(|(i, c)| c.said("name") == i.to_string());
            let shown = items.iter().map(|c| {
                if list {
                    return at_level(c, level + 1);
                }
                let key = c.said("name");
                let number = key.parse::<i64>().is_ok_and(|n| n.to_string() == key);
                format!("{} => {}", if number { key } else { quoted(&key) }, at_level(c, level + 1))
            });
            format!("[{}{}]", shown.collect::<Vec<_>>().join(", "), rest(p, items.len()))
        }
        "object" => object(p, level),
        "null" => "null".to_owned(),
        "uninitialized" => "uninitialized".to_owned(),
        // Numbers, and `resource id='5' type='stream'`.
        _ => text(),
    }
}

fn object(p: &Node, level: usize) -> String {
    let class = p.said("classname");
    if p.get("recursive") == "1" {
        return format!("{class} {{…}} (recursion)");
    }
    let parts: Vec<&Node> = p.children.iter().filter(|c| c.name == "property").collect();
    if p.get("facet").contains("enum")
        && let Some(case) = parts.iter().find(|c| c.said("name") == "name")
    {
        return format!("{class}::{}", value(case).trim_matches('\''));
    }
    if parts.is_empty() || level >= DEPTH {
        return if p.number("numchildren") == 0 { format!("{class} {{}}") } else { format!("{class} {{…}}") };
    }
    // Static properties are the same in every object of a class; once is enough.
    let is_static = |c: &Node| c.get("facet").contains("static");
    // The trace of an exception is long, and rarely what one looks for.
    let has = |name: &str| parts.iter().any(|c| c.said("name") == name);
    let hidden: &[&str] = if has("message") && has("line") { &["::", "string", "trace", "*Exception*string", "*Exception*trace", "*Error*string", "*Error*trace"] } else { &["::"] };
    let shown = parts.iter().filter(|c| level == 0 || !is_static(c)).filter(|c| !hidden.contains(&c.said("name").as_str())).map(|c| {
        // A private property of a parent class is `*App\Parent*name`.
        let name = c.said("name");
        let name = name.strip_prefix('*').and_then(|n| n.split_once('*')).map_or(name.clone(), |(c, n)| format!("{}::{n}", c.rsplit('\\').next().unwrap_or(c)));
        let fixed = if is_static(c) { "static " } else { "" };
        format!("{fixed}{name}: {}", at_level(c, level + 1))
    });
    format!("{class} {{ {}{} }}", shown.collect::<Vec<_>>().join(", "), rest(p, parts.len()))
}

fn rest(p: &Node, shown: usize) -> String {
    match p.number("numchildren").saturating_sub(shown) {
        0 => String::new(),
        n => format!(", … {n} more"),
    }
}

fn quoted(s: &str) -> String {
    if s.contains(|c: char| c.is_control()) {
        let mut out = String::from("\"");
        for c in s.chars() {
            match c {
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '"' | '\\' | '$' => out.extend(['\\', c]),
                c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
                c => out.push(c),
            }
        }
        return out + "\"";
    }
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_read_like_php() {
        let xml = r#"<property name="$c" type="object" classname="App\Cart" children="1" numchildren="4">
            <property name="items" type="array" children="1" numchildren="40"><property name="0" type="int"><![CDATA[7]]></property></property>
            <property name="by" type="array" children="1" numchildren="1"><property name="a'b" type="bool"><![CDATA[0]]></property></property>
            <property name="*App\Base*id" facet="private" type="string" size="3" encoding="base64"><![CDATA[YQpi]]></property>
            <property name="next" type="object" classname="App\Cart" children="1" numchildren="4"></property></property>"#;
        let p = Node::parse(xml).unwrap();
        assert_eq!(value(&p), r#"App\Cart { items: [7, … 39 more], by: ['a\'b' => false], Base::id: "a\nb", next: App\Cart {…} }"#);
    }

    #[test]
    fn a_path_survives_the_way_there_and_back() {
        let odd = "/tmp/my app/é%41.php";
        assert_eq!(path(&url(odd)).as_deref(), Some(odd));
        let win_url = url(r"C:\my app\cart.php");
        assert_eq!(win_url, "file:///C:/my%20app/cart.php");
        let back = path(&win_url).unwrap();
        assert!(back == r"C:\my app\cart.php" || back == "C:/my app/cart.php", "{back}");
    }
}

//! semadex: class file names written the way source code has them.

use classfile::code::{Annotation, CodeClass, CodeMethod, ElementValue};
use classfile::signature::{
    parse_class_sig, parse_field_type, parse_method_sig, BaseType, JType, TypeArg, TypeParamSig,
};
use classfile::ConstValue;

/// `java/util/Map$Entry` as `java.util.Map.Entry`.
pub fn dotted(binary: &str) -> String {
    let (package, class) = match binary.rfind('/') {
        Some(i) => (&binary[..=i], &binary[i + 1..]),
        None => ("", binary),
    };
    // A leading or trailing `$` belongs to the name.
    let mut out = package.replace('/', ".");
    let chars: Vec<char> = class.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        let between = i > 0 && i + 1 < chars.len() && chars[i - 1] != '$' && chars[i + 1] != '$';
        out.push(if *c == '$' && between { '.' } else { *c });
    }
    out
}

pub fn type_text(ty: &JType) -> String {
    match ty {
        JType::Base(b) => match b {
            BaseType::Byte => "byte",
            BaseType::Char => "char",
            BaseType::Double => "double",
            BaseType::Float => "float",
            BaseType::Int => "int",
            BaseType::Long => "long",
            BaseType::Short => "short",
            BaseType::Boolean => "boolean",
        }
        .to_owned(),
        JType::Array(of) => type_text(of) + "[]",
        JType::Class { name, .. } => dotted(name),
        JType::TypeVar(name) => name.to_string(),
    }
}

/// A type with its type arguments.
fn full_text(ty: &JType) -> String {
    match ty {
        JType::Array(of) => full_text(of) + "[]",
        JType::Class { args, .. } if !args.is_empty() => {
            let arg = |a: &TypeArg| match a {
                TypeArg::Unbounded => "?".to_owned(),
                TypeArg::Extends(t) => format!("? extends {}", full_text(t)),
                TypeArg::Super(t) => format!("? super {}", full_text(t)),
                TypeArg::Exact(t) => full_text(t),
            };
            let args: Vec<String> = args.iter().map(arg).collect();
            format!("{}<{}>", type_text(ty), args.join(", "))
        }
        _ => type_text(ty),
    }
}

/// The `Signature` of a class, method or field, readable.
pub fn generic(signature: Option<&str>) -> String {
    let Some(s) = signature else {
        return "not generic".to_owned();
    };
    let list = |types: &[JType]| types.iter().map(full_text).collect::<Vec<_>>().join(", ");
    let params = |all: &[TypeParamSig]| {
        let one = |p: &TypeParamSig| {
            let bounds = p
                .bounds
                .iter()
                .map(full_text)
                .filter(|b| b != "java.lang.Object");
            let bounds: Vec<String> = bounds.collect();
            match bounds.is_empty() {
                true => p.name.clone(),
                false => format!("{} extends {}", p.name, bounds.join(" & ")),
            }
        };
        let all: Vec<String> = all.iter().map(one).collect();
        match all.is_empty() {
            true => String::new(),
            false => format!("<{}> ", all.join(", ")),
        }
    };
    if let Some(m) = s.contains('(').then(|| parse_method_sig(s)).flatten() {
        let ret = m.ret.as_ref().map_or("void".to_owned(), full_text);
        return format!("{}({}): {ret}", params(&m.type_params), list(&m.params));
    }
    if let Some(t) = parse_field_type(s) {
        return full_text(&t);
    }
    match parse_class_sig(s) {
        Some(c) => {
            let mut supers = vec![c.super_class];
            supers.extend(c.interfaces);
            format!("{}extends {}", params(&c.type_params), list(&supers))
        }
        None => s.to_owned(),
    }
}

/// The type a field descriptor or `V` stands for.
pub fn descriptor(desc: &str) -> String {
    if desc == "V" {
        return "void".to_owned();
    }
    parse_field_type(desc).map_or_else(|| desc.to_owned(), |t| type_text(&t))
}

/// `(java.lang.String, int)` of a method descriptor.
pub fn params(desc: &str) -> String {
    let Some(sig) = parse_method_sig(desc) else {
        return desc.to_owned();
    };
    let list: Vec<String> = sig.params.iter().map(type_text).collect();
    format!("({})", list.join(", "))
}

pub fn returns(desc: &str) -> String {
    let ret = parse_method_sig(desc).and_then(|s| s.ret);
    ret.map_or_else(|| "void".to_owned(), |t| type_text(&t))
}

/// `java.util.Map#get(java.lang.Object)`, the form the other commands take.
pub fn method(owner: &str, name: &str, desc: &str) -> String {
    let owner = dotted(owner);
    let name = if name == "<init>" {
        owner.rsplit('.').next().unwrap_or("").to_owned()
    } else {
        name.to_owned()
    };
    format!("{owner}#{name}{}", params(desc))
}

pub fn of_method(class: &CodeClass, m: &CodeMethod) -> String {
    method(&class.name, &m.name, &m.descriptor)
}

pub fn constant(value: &ConstValue) -> String {
    match value {
        ConstValue::Int(v) => v.to_string(),
        ConstValue::Long(v) => v.to_string(),
        ConstValue::Float(v) => f32::from_bits(*v).to_string(),
        ConstValue::Double(v) => f64::from_bits(*v).to_string(),
        ConstValue::Str(v) => format!("{v:?}"),
    }
}

/// `@Deprecated(since = "9")`, with the full name of the annotation.
pub fn annotation(a: &Annotation) -> String {
    let name = descriptor(&a.desc);
    if a.elements.is_empty() {
        return format!("@{name}");
    }
    let list: Vec<String> = a
        .elements
        .iter()
        .map(|(k, v)| format!("{k}={}", element(v)))
        .collect();
    format!("@{name}({})", list.join(", "))
}

pub fn element(v: &ElementValue) -> String {
    match v {
        ElementValue::Int(v) => v.to_string(),
        ElementValue::Char(c) => format!("{:?}", char::from_u32(u32::from(*c)).unwrap_or('?')),
        ElementValue::Bool(v) => v.to_string(),
        ElementValue::Long(v) => v.to_string(),
        ElementValue::Float(v) => f32::from_bits(*v).to_string(),
        ElementValue::Double(v) => f64::from_bits(*v).to_string(),
        ElementValue::Str(s) => format!("{:?}", String::from_utf16_lossy(s)),
        ElementValue::Enum(ty, name) => {
            let ty = descriptor(ty);
            format!("{}.{name}", ty.rsplit('.').next().unwrap_or(&ty))
        }
        ElementValue::Class(desc) => descriptor(desc) + ".class",
        ElementValue::Annotation(a) => annotation(a),
        ElementValue::Array(list) => {
            let list: Vec<String> = list.iter().map(element).collect();
            format!("{{{}}}", list.join(", "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_read_like_source() {
        assert_eq!(dotted("java/util/Map$Entry"), "java.util.Map.Entry");
        assert_eq!(dotted("a/$Gson$Types"), "a.$Gson.Types");
        let get = method("java/util/Map$Entry", "x", "([ILjava/util/Map$Entry;J)V");
        assert_eq!(
            get,
            "java.util.Map.Entry#x(int[], java.util.Map.Entry, long)"
        );
        assert_eq!(method("a/B$C", "<init>", "()V"), "a.B.C#C()");
        assert_eq!(returns("()[Ljava/lang/String;"), "java.lang.String[]");
    }
}

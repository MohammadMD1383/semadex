//! semadex: where the library of Kotlin differs from that of Java: types with another name, methods
//! that are properties, and what `String` can do.

use base_db::Db;
use hir::MethodId;
use ide_db::overrides::overridden_methods;
use syntax::SmolStr;

/// The type of Kotlin that a class of Java is.
pub(super) fn kotlin_class(binary: &str) -> Option<&'static str> {
    Some(match binary {
        "java/lang/Object" => "Any",
        "java/lang/String" => "String",
        "java/lang/CharSequence" => "CharSequence",
        "java/lang/Comparable" => "Comparable",
        "java/lang/Enum" => "Enum",
        "java/lang/Number" => "Number",
        "java/lang/Integer" => "Int",
        "java/lang/Long" => "Long",
        "java/lang/Short" => "Short",
        "java/lang/Byte" => "Byte",
        "java/lang/Character" => "Char",
        "java/lang/Boolean" => "Boolean",
        "java/lang/Float" => "Float",
        "java/lang/Double" => "Double",
        "java/lang/Throwable" => "Throwable",
        "java/lang/Cloneable" => "Cloneable",
        "java/lang/Iterable" => "MutableIterable",
        "java/util/Iterator" => "MutableIterator",
        "java/util/ListIterator" => "MutableListIterator",
        "java/util/Collection" => "MutableCollection",
        "java/util/List" => "MutableList",
        "java/util/Set" => "MutableSet",
        "java/util/Map" => "MutableMap",
        "java/util/Map$Entry" => "MutableMap.MutableEntry",
        "java/lang/annotation/Annotation" => "Annotation",
        _ => return None,
    })
}

/// Whether the name of a class of `java.lang` is that of a type of Kotlin which lacks its static
/// methods.
pub(super) fn is_hidden_by_kotlin(binary: &str) -> bool {
    matches!(
        binary,
        "java/lang/String"
            | "java/lang/Long"
            | "java/lang/Short"
            | "java/lang/Byte"
            | "java/lang/Boolean"
            | "java/lang/Float"
            | "java/lang/Double"
            | "java/lang/Object"
            | "java/util/List"
            | "java/util/Set"
            | "java/util/Map"
            | "java/util/Map$Entry"
            | "java/util/Collection"
            | "java/util/Iterator"
            | "java/lang/CharSequence"
            | "java/lang/Comparable"
            | "java/lang/Number"
            | "java/lang/Enum"
            | "java/lang/Throwable"
            | "java/lang/Iterable"
    )
}

pub(super) fn is_collection(binary: &str) -> bool {
    binary.starts_with("java/util/") || binary == "java/lang/Iterable"
}

/// The classes that declare a method or one that it overrides.
pub(super) fn declaring_classes(db: &dyn Db, method: MethodId) -> Vec<SmolStr> {
    let mut classes = vec![method.class.binary_name(db)];
    let above = overridden_methods(db, method).methods;
    classes.extend(above.iter().map(|it| it.method.class.binary_name(db)));
    classes
}

/// Methods of classes with a type of Kotlin whose result Kotlin takes for one that can be null.
pub(super) fn gives_null(owner: &str, name: &str, params: usize) -> bool {
    matches!(
        (owner, name, params),
        ("java/util/Map", "get" | "remove", 1)
            | (
                "java/util/Map",
                "put" | "putIfAbsent" | "computeIfPresent" | "compute" | "replace",
                2
            )
            | ("java/util/Map", "merge", 3)
            | ("java/lang/Throwable", "getMessage" | "getCause", 0)
            | ("java/lang/Throwable", "getLocalizedMessage", 0)
            | ("java/io/BufferedReader" | "java/io/Console", "readLine", 0)
            | ("java/lang/System", "getProperty" | "getenv", 1)
            | ("java/lang/Class", "getResource" | "getResourceAsStream", 1)
            | (
                "java/lang/Class",
                "getSuperclass" | "getComponentType" | "getEnclosingClass" | "getDeclaringClass",
                0
            )
            | (
                "java/lang/ClassLoader",
                "getResource" | "getResourceAsStream",
                1
            )
            | (
                "java/io/File",
                "getParent" | "getParentFile" | "list" | "listFiles",
                _
            )
            | (
                "java/nio/file/Path",
                "getParent" | "getFileName" | "getRoot",
                0
            )
            | ("java/util/Queue", "peek" | "poll", 0)
            | (
                "java/util/Deque",
                "peekFirst" | "peekLast" | "pollFirst" | "pollLast",
                0
            )
            | ("java/util/NavigableSet", "pollFirst" | "pollLast", 0)
            | (
                "java/util/NavigableSet",
                "floor" | "ceiling" | "lower" | "higher",
                1
            )
            | (
                "java/util/NavigableMap",
                "firstEntry" | "lastEntry" | "pollFirstEntry" | "pollLastEntry",
                0
            )
            | (
                "java/util/NavigableMap",
                "floorEntry"
                    | "ceilingEntry"
                    | "lowerEntry"
                    | "higherEntry"
                    | "floorKey"
                    | "ceilingKey"
                    | "lowerKey"
                    | "higherKey",
                1
            )
            | (
                "java/util/regex/Matcher" | "java/util/regex/MatchResult",
                "group",
                1
            )
            | ("java/util/Properties", "getProperty", 1)
            | ("java/lang/ThreadLocal", "get", 0)
            | ("java/lang/ref/Reference", "get", 0)
    )
}

/// The properties that a class of Java has in Kotlin.
pub(super) fn properties(binary: &str) -> &'static [&'static str] {
    match binary {
        "java/lang/Throwable" => &["message", "cause"],
        "java/util/Collection" => &["size"],
        "java/util/Map" => &["size", "keys", "values", "entries"],
        "java/util/Map$Entry" => &["key", "value"],
        "java/lang/CharSequence" => &["length"],
        "java/lang/Enum" => &["name", "ordinal", "entries"],
        _ => &[],
    }
}

/// How Kotlin writes a method of a class that has a type of Kotlin.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Member {
    Property(&'static str),
    Function(&'static str),
    Index,
    /// Nothing: `flag.booleanValue()` is `flag`.
    Itself,
    /// `(it as Object).wait()`
    OfObject,
}

pub(super) fn member(owner: &str, name: &str, params: usize, takes_int: bool) -> Option<Member> {
    use Member::*;
    Some(match (owner, name, params) {
        (
            "java/util/Collection" | "java/util/Map" | "java/util/List" | "java/util/Set",
            "size",
            0,
        ) => Property("size"),
        ("java/lang/CharSequence" | "java/lang/String", "length", 0) => Property("length"),
        ("java/lang/CharSequence" | "java/lang/String", "charAt", 1) => Index,
        ("java/util/Map", "keySet", 0) => Property("keys"),
        ("java/util/Map", "entrySet", 0) => Property("entries"),
        ("java/util/Map", "values", 0) => Property("values"),
        ("java/util/Map$Entry", "getKey", 0) => Property("key"),
        ("java/util/Map$Entry", "getValue", 0) => Property("value"),
        ("java/util/Map" | "java/util/List", "get", 1) => Index,
        ("java/util/List", "remove", 1) if takes_int => Function("removeAt"),
        ("java/util/List", "getFirst", 0) => Function("first"),
        ("java/util/List", "getLast", 0) => Function("last"),
        ("java/lang/Number", "intValue", 0) => Function("toInt"),
        ("java/lang/Number", "longValue", 0) => Function("toLong"),
        ("java/lang/Number", "doubleValue", 0) => Function("toDouble"),
        ("java/lang/Number", "floatValue", 0) => Function("toFloat"),
        ("java/lang/Number", "byteValue", 0) => Function("toByte"),
        ("java/lang/Number", "shortValue", 0) => Function("toShort"),
        ("java/lang/Boolean", "booleanValue", 0) | ("java/lang/Character", "charValue", 0) => {
            Itself
        }
        ("java/lang/Throwable", "getMessage", 0) => Property("message"),
        ("java/lang/Throwable", "getCause", 0) => Property("cause"),
        ("java/lang/Enum", "name", 0) => Property("name"),
        ("java/lang/Enum", "ordinal", 0) => Property("ordinal"),
        ("java/lang/Enum", "getDeclaringClass", 0) => Property("declaringJavaClass"),
        ("java/lang/Object", "getClass", 0) => Property("javaClass"),
        ("java/lang/Object", "notify" | "notifyAll", 0) | ("java/lang/Object", "wait", _) => {
            OfObject
        }
        _ => return None,
    })
}

/// Methods of `String` that Kotlin has with the same name, parameters and meaning.
pub(super) fn is_in_kotlin_string(name: &str, params: usize) -> bool {
    matches!(
        (name, params),
        (
            "substring" | "indexOf" | "lastIndexOf" | "startsWith",
            1 | 2
        ) | (
            "endsWith" | "contains" | "repeat" | "codePointAt" | "codePointBefore",
            1
        ) | ("contentEquals" | "compareTo" | "equals", 1)
            | (
                "replace" | "subSequence" | "codePointCount" | "offsetByCodePoints",
                2
            )
            | (
                "isEmpty" | "isBlank" | "toCharArray" | "intern" | "hashCode" | "toString",
                0
            )
            | ("chars" | "codePoints", 0)
    )
}

/// Constants of the number classes, which Kotlin has under these names.
pub(super) fn constant(binary: &str, name: &str) -> Option<String> {
    let class = kotlin_class(binary)?;
    let is_number = matches!(
        class,
        "Int" | "Long" | "Short" | "Byte" | "Float" | "Double" | "Char"
    );
    match (class, name) {
        ("Boolean", "TRUE") => Some("true".to_owned()),
        ("Boolean", "FALSE") => Some("false".to_owned()),
        (_, "MAX_VALUE" | "MIN_VALUE") if is_number => Some(format!("{class}.{name}")),
        (_, "SIZE") if is_number => Some(format!("{class}.SIZE_BITS")),
        (_, "BYTES") if is_number => Some(format!("{class}.SIZE_BYTES")),
        ("Float" | "Double", "NaN" | "POSITIVE_INFINITY" | "NEGATIVE_INFINITY") => {
            Some(format!("{class}.{name}"))
        }
        _ => None,
    }
}

/// Words that Kotlin takes for its own, where Java allows them as names.
pub(super) fn escaped(name: &str) -> String {
    let is_word = matches!(
        name,
        "as" | "fun" | "in" | "is" | "object" | "typealias" | "typeof" | "val" | "var" | "when"
    );
    if is_word || name.contains('$') || name.chars().all(|it| it == '_') {
        format!("`{name}`")
    } else {
        name.to_owned()
    }
}

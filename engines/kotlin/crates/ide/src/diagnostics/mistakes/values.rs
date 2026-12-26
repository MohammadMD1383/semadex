//! Calls, operators and literals.

use hir::{Reference, Signature};
use syntax::named_children;

use super::{
    Check, Context, Node, arguments, child, declarations, formats, is_comment, name_of, operands,
    receiver_of, regexes, without_parentheses,
};

pub(super) fn check<'a>(context: &mut Context<'a>, node: Node<'a>) {
    match node.kind() {
        "assignment" => self_assignment(context, node),
        "equality_expression" => {
            array_equality(context, node);
            mismatched_case(context, node);
            same_twice(context, node);
        }
        "comparison_expression" | "conjunction_expression" | "disjunction_expression" => {
            same_twice(context, node);
        }
        "multiplicative_expression" => division(context, node),
        "infix_expression" => shift(context, node),
        "interpolated_identifier" => {
            let array = context.inference.name_at(node.start_byte() as u32);
            let class = array.and_then(|array| context.class_name(&array.ty));
            array_to_string(context, node, class);
        }
        "interpolated_expression" => {
            if let Some(value) = named_children(node).next() {
                array_to_string(context, value, context.class_of(value));
            }
        }
        "property_declaration" => {
            swapped_names(context, node);
            never_closed(context, node);
        }
        "call_expression" => call(context, node),
        _ => {}
    }
}

/// `kotlin.Array`, `kotlin.IntArray`.
pub(super) fn is_array(class: &str) -> bool {
    matches!(
        class,
        "kotlin.Array"
            | "kotlin.BooleanArray"
            | "kotlin.ByteArray"
            | "kotlin.CharArray"
            | "kotlin.ShortArray"
            | "kotlin.IntArray"
            | "kotlin.LongArray"
            | "kotlin.FloatArray"
            | "kotlin.DoubleArray"
    )
}

fn self_assignment<'a>(context: &mut Context<'a>, node: Node<'a>) {
    let Some((target, value)) = operands(node).filter(|_| syntax::has_token(node, "=")) else {
        return;
    };
    let on_this = |one: Node<'_>| {
        receiver_of(one).is_none_or(|receiver| receiver.kind() == "this_expression")
    };
    let (Some(left), Some(right)) = (declarations::written_name(target), name_of(value)) else {
        return;
    };
    let is_name = matches!(value.kind(), "simple_identifier" | "navigation_expression");
    if !is_name || !on_this(value) || context.text(left) != context.text(right) {
        return;
    }
    let meaning = |name: Node<'_>| {
        let found = context.inference.name_at(name.start_byte() as u32)?;
        Some(found.reference.clone())
    };
    let is_same = match (meaning(left), meaning(right)) {
        (Some(Reference::Local(left)), Some(Reference::Local(right))) => left == right,
        (Some(Reference::Declaration(left)), Some(Reference::Declaration(right))) => {
            left == right && !declarations::has_setter(context, left)
        }
        _ => false,
    };
    if is_same {
        let message = format!("`{}` is assigned to itself", context.text(left));
        context.report(Check::SelfAssignment, node, message);
    }
}

/// `a == a`, `a && a`.
fn same_twice<'a>(context: &mut Context<'a>, node: Node<'a>) {
    let Some((left, right)) = operands(node) else {
        return;
    };
    if left.kind().ends_with("literal")
        || !context.is_plain(left)
        || context.squeezed(left) != context.squeezed(right)
    {
        return;
    }
    let is_logical = matches!(
        node.kind(),
        "conjunction_expression" | "disjunction_expression"
    );
    // `x != x` asks whether a number is none.
    let class = context.class_of(left);
    let may_be_nan = class
        .as_deref()
        .is_none_or(|class| matches!(class, "kotlin.Double" | "kotlin.Float" | "kotlin.Any"));
    if !is_logical && may_be_nan {
        return;
    }
    // `assertTrue(a == a)` tries `equals`.
    let is_tried = std::iter::successors(node.parent(), |one| one.parent())
        .take_while(|one| !one.kind().ends_with("statement") && one.kind() != "statements")
        .any(|one| {
            let name = name_of(one).filter(|_| one.kind() == "call_expression");
            name.is_some_and(|name| context.text(name).starts_with("assert"))
        });
    if is_tried {
        return;
    }
    // A property may give something else each time.
    let is_stable = is_logical
        || matches!(
            context.meaning(left).map(|name| &name.reference),
            Some(Reference::Local(_))
        )
        || {
            let declared = context.declaration(left);
            declared.is_some_and(|declared| !declarations::has_setter(context, declared))
        };
    if is_stable {
        context.report(
            Check::SelfComparison,
            node,
            format!("Both sides are `{}`", context.text(left)),
        );
    }
}

fn array_equality<'a>(context: &mut Context<'a>, node: Node<'a>) {
    let Some((left, right)) = operands(node) else {
        return;
    };
    let is_identity = syntax::has_token(node, "===") || syntax::has_token(node, "!==");
    let both = [left, right]
        .into_iter()
        .all(|one| context.class_of(one).is_some_and(|class| is_array(&class)));
    if both && !is_identity {
        context.report(
            Check::ArrayEquals,
            node,
            "`==` asks whether it is the same array; `contentEquals` compares the elements",
        );
    }
}

fn array_to_string<'a>(context: &mut Context<'a>, at: Node<'a>, class: Option<String>) {
    if class.is_some_and(|class| is_array(&class)) {
        context.report(
            Check::ArrayToString,
            at,
            "An array as text is something like `[I@1b6d3586`; `contentToString()` gives its elements",
        );
    }
}

/// `text.uppercase() == "abc"`.
fn mismatched_case<'a>(context: &mut Context<'a>, node: Node<'a>) {
    let Some((left, right)) = operands(node) else {
        return;
    };
    for (made, literal) in [(left, right), (right, left)] {
        let Some(text) = context
            .string(literal)
            .filter(|_| made.kind() == "call_expression")
        else {
            continue;
        };
        let has_other = match context.called(made).as_deref() {
            Some("kotlin.text.uppercase" | "kotlin.text.toUpperCase") => {
                text.chars().any(char::is_lowercase)
            }
            Some("kotlin.text.lowercase" | "kotlin.text.toLowerCase") => {
                text.chars().any(char::is_uppercase)
            }
            _ => false,
        };
        if has_other {
            let message = format!(
                "`{}` never gives this text",
                name_of(made).map_or("", |name| context.text(name))
            );
            context.report(Check::MismatchedCase, literal, message);
        }
    }
}

fn is_whole_number(class: &str) -> bool {
    matches!(
        class,
        "kotlin.Int" | "kotlin.Long" | "kotlin.Short" | "kotlin.Byte"
    )
}

fn division<'a>(context: &mut Context<'a>, node: Node<'a>) {
    let Some((left, right)) = operands(node).filter(|_| !syntax::has_token(node, "*")) else {
        return;
    };
    let is_whole = context
        .class_of(left)
        .is_some_and(|class| is_whole_number(&class));
    if is_whole && context.integer(right) == Some(0) {
        context.report(
            Check::DivisionByZero,
            right,
            "Division by zero throws an `ArithmeticException`",
        );
    }
}

fn shift<'a>(context: &mut Context<'a>, node: Node<'a>) {
    let parts: Vec<_> = named_children(node)
        .filter(|child| !is_comment(*child))
        .collect();
    let [left, word, right] = parts[..] else {
        return;
    };
    let word = context.text(word);
    if !matches!(word, "shl" | "shr" | "ushr") {
        return;
    }
    let bits = match context.class_of(left).as_deref() {
        Some("kotlin.Int") => 32,
        Some("kotlin.Long") => 64,
        _ => return,
    };
    if let Some(by) = context.integer(right).filter(|by| !(0..bits).contains(by)) {
        let message = format!(
            "This shifts by {}: of `{word}` only the lowest bits count",
            by.rem_euclid(bits)
        );
        context.report(Check::ShiftOutOfRange, right, message);
    }
}

/// `val (last, first) = name` of `class Name(val first: …, val last: …)`.
fn swapped_names<'a>(context: &mut Context<'a>, node: Node<'a>) {
    let Some(variables) = child(node, "multi_variable_declaration") else {
        return;
    };
    let value = named_children(node)
        .last()
        .and_then(|value| context.type_of(value));
    let Some(class) = value.as_ref().and_then(|value| value.class()) else {
        return;
    };
    let tree = hir::item_tree(context.db, class.class.container);
    let item = tree.item(class.class.item);
    let Signature::Class {
        primary_constructor: Some(parameters),
        ..
    } = &item.signature
    else {
        return;
    };
    if !item.modifiers.contains(hir::Modifiers::DATA) {
        return;
    }
    let parts: Vec<String> = parameters.iter().map(|one| one.name.to_string()).collect();
    for (index, variable) in named_children(variables)
        .filter(|one| one.kind() == "variable_declaration")
        .enumerate()
    {
        let Some(name) = child(variable, "simple_identifier") else {
            continue;
        };
        let written = context.text(name);
        let other = parts.iter().position(|part| part == written);
        if other.is_some_and(|other| other != index) && index < parts.len() {
            let message = format!(
                "`{written}` gets `{}` here: the parts come in the order of the class, not by name",
                parts[index]
            );
            context.report(Check::DestructuringWrongName, name, message);
        }
    }
}

fn call<'a>(context: &mut Context<'a>, node: Node<'a>) {
    let Some(name) = name_of(node) else {
        return;
    };
    let Some(called) = context.called(node) else {
        return;
    };
    let given = arguments(node);
    let first = given.as_ref().and_then(|given| given.first().copied());
    let receiver = receiver_of(node);
    let on_array = || {
        receiver
            .and_then(|receiver| context.class_of(receiver))
            .is_some_and(|class| is_array(&class))
    };
    match &*called {
        "kotlin.io.println" | "kotlin.io.print" | "kotlin.text.StringBuilder.append" => {
            // `println(CharArray)` writes the letters.
            let class = first
                .and_then(|value| context.class_of(value))
                .filter(|class| class != "kotlin.CharArray");
            if let Some(value) = first {
                array_to_string(context, value, class);
            }
        }
        "kotlin.Any.toString" | "kotlin.toString" if on_array() => {
            array_to_string(context, name, Some("kotlin.Array".to_owned()));
        }
        "kotlin.Any.hashCode" if on_array() => context.report(
            Check::ArrayToString,
            name,
            "This is not the hash of the elements, which `contentHashCode()` gives",
        ),
        "kotlin.Any.equals" if on_array() => context.report(
            Check::ArrayEquals,
            name,
            "`equals` asks whether it is the same array; `contentEquals` compares the elements",
        ),
        "kotlin.synchronized" => shared_lock(context, first),
        "kotlinx.coroutines.runBlocking" => {
            if super::control::suspend_function_around(context, node).is_some() {
                context.report(
                    Check::BlockingInSuspend,
                    name,
                    "`runBlocking` in a `suspend` function blocks the thread, which can lock up the program; call it directly, or in `coroutineScope { }`",
                );
            }
        }
        "java.lang.Thread.sleep" => {
            if super::control::suspend_function_around(context, node).is_some() {
                context.report(
                    Check::BlockingInSuspend,
                    name,
                    "`Thread.sleep` in a `suspend` function blocks the thread for every coroutine on it; use `delay`",
                );
            }
        }
        "kotlinx.coroutines.Deferred.await" => {
            let is_async = receiver.is_some_and(|receiver| {
                receiver.kind() == "call_expression"
                    && context.called(receiver).as_deref() == Some("kotlinx.coroutines.async")
            });
            if is_async {
                context.report(
                    Check::RedundantAsync,
                    name,
                    "`async { }.await()` waits at once: nothing runs at the same time; use `withContext`, or no coroutine",
                );
            }
        }
        "kotlin.Double.toInt" | "kotlin.Double.toLong" => {
            let of = receiver.and_then(|receiver| context.called(receiver));
            let is_random = matches!(
                of.as_deref(),
                Some(
                    "java.lang.Math.random"
                        | "kotlin.random.Random.nextDouble"
                        | "kotlin.random.Random.Default.nextDouble"
                )
            );
            let has_bounds = receiver
                .and_then(arguments)
                .is_none_or(|given| !given.is_empty());
            if is_random && !has_bounds {
                context.report(
                    Check::RandomCast,
                    name,
                    "A random number below 1 is always 0 as a whole one; multiply first, or use `Random.nextInt(until)`",
                );
            }
        }
        "java.math.BigDecimal" => {
            let written = first.filter(|value| value.kind() == "real_literal");
            let is_inexact = written.is_some_and(|value| {
                let number: Option<f64> = context.text(value).replace('_', "").parse().ok();
                number.is_some_and(|number| (number * f64::from(1 << 20)).fract() != 0.0)
            });
            if let Some(value) = written.filter(|_| is_inexact) {
                let message = format!(
                    "`{0}` can't be told exactly as a `Double`, and the decimal gets its error; write `BigDecimal(\"{0}\")`",
                    context.text(value)
                );
                context.report(Check::InexactDecimal, value, message);
            }
        }
        "java.text.SimpleDateFormat" | "java.time.format.DateTimeFormatter.ofPattern" => {
            let wrong = first
                .and_then(|pattern| context.string(pattern))
                .and_then(|pattern| formats::wrong_date_letter(&pattern));
            if let Some((pattern, wrong)) = first.zip(wrong) {
                context.report(Check::SuspiciousDateFormat, pattern, wrong);
            }
        }
        "kotlin.text.Regex" | "java.util.regex.Pattern.compile" => {
            if given.as_ref().is_some_and(|given| given.len() == 1) {
                pattern(context, first);
            }
        }
        "kotlin.text.toRegex" => {
            if given.as_ref().is_some_and(|given| given.is_empty()) {
                pattern(context, receiver);
            }
        }
        "kotlin.text.format" => format(context, node, given),
        "kotlin.collections.mapOf"
        | "kotlin.collections.mutableMapOf"
        | "kotlin.collections.hashMapOf"
        | "kotlin.collections.linkedMapOf" => same_keys(context, given),
        "kotlin.collections.setOf"
        | "kotlin.collections.mutableSetOf"
        | "kotlin.collections.hashSetOf"
        | "kotlin.collections.linkedSetOf" => same_elements(context, given),
        _ => {}
    }
    left_open(context, node);
}

fn shared_lock<'a>(context: &mut Context<'a>, lock: Option<Node<'a>>) {
    let Some(lock) = lock else {
        return;
    };
    let class = context.class_of(lock);
    let is_shared = class.as_deref().is_some_and(|class| {
        is_whole_number(class) || matches!(class, "kotlin.String" | "kotlin.Boolean")
    });
    if is_shared {
        context.report(
            Check::SyncOnSharedValue,
            lock,
            "Other code can have the same text or number and wait for this lock; use a `private val lock = Any()`",
        );
    }
}

fn pattern<'a>(context: &mut Context<'a>, pattern: Option<Node<'a>>) {
    let Some(literal) = pattern.filter(|_| context.on_jvm) else {
        return;
    };
    let wrong = context
        .string(literal)
        .and_then(|text| regexes::check(&text).err());
    if let Some(wrong) = wrong {
        let message = format!("This pattern throws a `PatternSyntaxException`: {wrong}");
        context.report(Check::InvalidRegex, literal, message);
    }
}

/// `"%d of %s".format(a, b)`, `String.format("%d", a)`.
fn format<'a>(context: &mut Context<'a>, node: Node<'a>, given: Option<Vec<Node<'a>>>) {
    let (Some(given), Some(receiver)) = (given, receiver_of(node)) else {
        return;
    };
    let is_locale = given.first().is_some_and(|first| {
        *first != receiver && context.class_of(*first).as_deref() == Some("java.util.Locale")
    });
    let mut values = given.into_iter().skip(usize::from(is_locale));
    let literal = match receiver.kind() {
        "simple_identifier" if context.text(receiver) == "String" => values.next(),
        _ => Some(receiver),
    };
    let Some((literal, text)) = literal.and_then(|one| Some((one, context.string(one)?))) else {
        return;
    };
    let values: Vec<_> = values.collect();
    // `null` for the locale, or anything else that isn't known here.
    let placeholders = match formats::placeholders(&text) {
        Ok(placeholders) => placeholders,
        Err(wrong) => return context.report(Check::MalformedFormatString, literal, wrong),
    };
    let needed = placeholders
        .iter()
        .map(|one| one.index + 1)
        .max()
        .unwrap_or(0);
    if values.len() < needed {
        let message = format!(
            "This format takes {needed} values and gets {}",
            values.len()
        );
        return context.report(Check::MalformedFormatString, literal, message);
    }
    for extra in &values[needed..] {
        context.report(
            Check::MalformedFormatString,
            *extra,
            "The format has no `%` for this value",
        );
    }
    for one in placeholders {
        let value = values[one.index];
        let class = context.class_of(value);
        if class
            .as_deref()
            .is_some_and(|class| formats::refuses(one.conversion, class))
        {
            let class = class.unwrap_or_default();
            let message = format!(
                "`%{}` throws on a `{}`",
                one.conversion,
                class.rsplit('.').next().unwrap_or_default()
            );
            context.report(Check::MalformedFormatString, value, message);
        }
    }
}

fn is_literal(node: Node<'_>) -> bool {
    node.kind().ends_with("literal")
}

fn same_keys<'a>(context: &mut Context<'a>, pairs: Option<Vec<Node<'a>>>) {
    let keys = pairs.into_iter().flatten().filter_map(|pair| {
        let parts: Vec<_> = named_children(pair).collect();
        match parts[..] {
            [key, to, _] if pair.kind() == "infix_expression" && context.text(to) == "to" => {
                Some(key)
            }
            _ => None,
        }
    });
    let keys: Vec<Node<'a>> = keys.collect();
    repeated(
        context,
        keys,
        Check::OverwrittenKey,
        "This key is there already: only its last value stays",
    );
}

fn same_elements<'a>(context: &mut Context<'a>, elements: Option<Vec<Node<'a>>>) {
    let elements = elements.unwrap_or_default();
    repeated(
        context,
        elements,
        Check::DuplicateElement,
        "This element is there already",
    );
}

fn repeated<'a>(context: &mut Context<'a>, all: Vec<Node<'a>>, check: Check, message: &str) {
    let mut seen: Vec<&str> = Vec::new();
    for one in all {
        let is_constant = is_literal(one)
            && one.kind() != "lambda_literal"
            && one.kind() != "object_literal"
            && (one.kind() != "string_literal" || context.string(one).is_some());
        // `Case.OPEN`, of an enum.
        let is_entry = one.kind() == "navigation_expression"
            && context.declaration(one).is_some_and(|declaration| {
                let tree = hir::item_tree(context.db, declaration.container);
                tree.item(declaration.item).kind == hir::ItemKind::EnumEntry
            });
        if !is_constant && !is_entry {
            continue;
        }
        let text = context.text(one);
        if seen.contains(&text) {
            context.report(check, one, message);
        }
        seen.push(text);
    }
}

/// What opens a file, a socket or the like.
const OPENS: &[&str] = &[
    "java.io.FileInputStream",
    "java.io.FileOutputStream",
    "java.io.FileReader",
    "java.io.FileWriter",
    "java.io.RandomAccessFile",
    "java.util.zip.ZipFile",
    "java.util.jar.JarFile",
    "java.net.Socket",
    "java.net.ServerSocket",
    "java.net.URL.openStream",
    "java.nio.file.Files.lines",
    "java.nio.file.Files.list",
    "java.nio.file.Files.walk",
    "java.nio.file.Files.find",
    "java.nio.file.Files.newBufferedReader",
    "java.nio.file.Files.newBufferedWriter",
    "java.nio.file.Files.newInputStream",
    "java.nio.file.Files.newOutputStream",
    "java.sql.DriverManager.getConnection",
    "kotlin.io.path.inputStream",
    "kotlin.io.path.outputStream",
    "kotlin.io.path.bufferedReader",
    "kotlin.io.path.bufferedWriter",
    "kotlin.io.path.reader",
    "kotlin.io.path.writer",
];
/// These open a file, or go around a stream that is open.
const OPEN_OR_WRAP: &[&str] = &[
    "kotlin.io.inputStream",
    "kotlin.io.outputStream",
    "kotlin.io.reader",
    "kotlin.io.writer",
    "kotlin.io.bufferedReader",
    "kotlin.io.bufferedWriter",
    "kotlin.io.printWriter",
    "kotlin.io.buffered",
];
const WRAPS: &[&str] = &[
    "java.io.InputStreamReader",
    "java.io.OutputStreamWriter",
    "java.io.BufferedReader",
    "java.io.BufferedWriter",
    "java.io.BufferedInputStream",
    "java.io.BufferedOutputStream",
    "java.io.DataInputStream",
    "java.io.DataOutputStream",
    "java.io.ObjectInputStream",
    "java.io.ObjectOutputStream",
    "java.io.PrintWriter",
    "java.util.zip.GZIPInputStream",
    "java.util.zip.ZipInputStream",
];
/// What reads or writes and leaves the stream open.
const LEAVES_OPEN: &[&str] = &[
    "readText",
    "readBytes",
    "readAllBytes",
    "readNBytes",
    "readLine",
    "read",
    "copyTo",
    "transferTo",
    "lineSequence",
    "lines",
    "write",
    "append",
    "appendLine",
    "print",
    "println",
    "readObject",
    "writeObject",
    "count",
    "toList",
    "forEach",
    "filter",
    "map",
    "flush",
    "entries",
    "getEntry",
    "size",
    "createStatement",
    "prepareStatement",
];

/// Whether the expression opens something that only `close` ends.
fn opens(context: &Context<'_>, value: Node<'_>) -> bool {
    let value = without_parentheses(value);
    if value.kind() != "call_expression" {
        return false;
    }
    let Some(called) = context.called(value) else {
        return false;
    };
    if OPENS.contains(&&*called) {
        return true;
    }
    if OPEN_OR_WRAP.contains(&&*called) {
        return receiver_of(value).is_some_and(|receiver| {
            context.class_of(receiver).as_deref() == Some("java.io.File")
                || opens(context, receiver)
        });
    }
    let wrapped = arguments(value).and_then(|given| given.first().copied());
    WRAPS.contains(&&*called) && wrapped.is_some_and(|wrapped| opens(context, wrapped))
}

/// `File("a").inputStream().readBytes()`: nobody has the stream to close it.
fn left_open<'a>(context: &mut Context<'a>, node: Node<'a>) {
    let (Some(name), Some(receiver)) = (name_of(node), receiver_of(node)) else {
        return;
    };
    if !context.on_jvm || !LEAVES_OPEN.contains(&context.text(name)) || !opens(context, receiver) {
        return;
    }
    let opened = name_of(without_parentheses(receiver)).map_or("", |name| context.text(name));
    let message = format!("What `{opened}` opens here is never closed: use `use {{ }}`");
    context.report(Check::ResourceNotClosed, name, message);
}

/// `val input = FileInputStream(file)` that is only read from.
fn never_closed<'a>(context: &mut Context<'a>, node: Node<'a>) {
    if !context.on_jvm
        || node
            .parent()
            .is_none_or(|block| block.kind() != "statements")
    {
        return;
    }
    let value = named_children(node)
        .last()
        .filter(|_| syntax::has_token(node, "="));
    if !value.is_some_and(|value| opens(context, value)) {
        return;
    }
    let Some(name) = child(node, "variable_declaration")
        .and_then(|variable| child(variable, "simple_identifier"))
    else {
        return;
    };
    let Some(local) = context
        .inference
        .local_declared_at(name.start_byte() as u32)
    else {
        return;
    };
    let Some(block) = node.parent() else {
        return;
    };
    let word = context.text(name);
    let mut uses = 0;
    for one in syntax::descendants(block) {
        let is_name = matches!(one.kind(), "simple_identifier" | "interpolated_identifier");
        if !is_name || context.text(one) != word || one == name {
            continue;
        }
        match context.inference.name_at(one.start_byte() as u32) {
            Some(meaning) if meaning.reference == Reference::Local(local) => {}
            // Another of that name, or the name of an argument.
            Some(_) => continue,
            None => return,
        }
        uses += 1;
        // Only as `input.read()`: anywhere else somebody else may close it.
        let reads = one.parent().is_some_and(|navigation| {
            navigation.kind() == "navigation_expression"
                && receiver_of(navigation) == Some(one)
                && name_of(navigation).is_some_and(|name| LEAVES_OPEN.contains(&context.text(name)))
        });
        if !reads {
            return;
        }
    }
    if uses > 0 {
        let message = format!("`{word}` is never closed: use `use {{ }}`");
        context.report(Check::ResourceNotClosed, name, message);
    }
}

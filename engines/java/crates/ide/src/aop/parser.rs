//! pointcut 表达式的递归下降解析。
//!
//! 结构：`||` 最松，`&&` 其次，`!` 最紧；括号改变结合顺序。designator 括号里的内容交给各自的
//! 解析函数，扫描时跳过引号里的括号，`..` 和空白不会把括号配对弄错。

use super::{
    ExecutionPattern, Param, ParamPattern, Pointcut, PointcutError, PointcutRef, TypePattern,
};

/// 本切片明确拒绝的设计符（以 `@` 开头的在名字里带上 `@`）。
const UNSUPPORTED: &[&str] = &[
    "args",
    "this",
    "target",
    "bean",
    "cflow",
    "cflowbelow",
    "if",
    "call",
    "get",
    "set",
    "initialization",
    "staticinitialization",
    "preinitialization",
    "handler",
    "adviceexecution",
    "withincode",
];

/// `execution` 签名里能写的修饰符。
const MODIFIERS: &[&str] = &[
    "public",
    "protected",
    "private",
    "static",
    "final",
    "abstract",
    "synchronized",
    "native",
    "strictfp",
    "default",
];

/// 解析 pointcut 表达式。
///
/// 支持 `execution`、`within`、`@annotation`、`@within`、具名引用、`&&` / `||` / `!` 和括号；
/// 出现其它设计符时返回 [`PointcutError::UnsupportedDesignator`]。
pub fn parse(text: &str) -> Result<Pointcut, PointcutError> {
    let mut parser = Parser { text, pos: 0 };
    parser.skip_ws();
    if parser.at_end() {
        return Err(parser.malformed("empty pointcut expression"));
    }
    let pointcut = parser.parse_or()?;
    parser.skip_ws();
    if !parser.at_end() {
        return Err(parser.malformed("unexpected characters after the pointcut"));
    }
    Ok(pointcut)
}

struct Parser<'a> {
    text: &'a str,
    pos: usize,
}

impl Parser<'_> {
    fn rest(&self) -> &str {
        &self.text[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn at_end(&self) -> bool {
        self.pos >= self.text.len()
    }

    fn skip_ws(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.bump();
        }
    }

    fn eat(&mut self, text: &str) -> bool {
        if self.rest().starts_with(text) {
            self.pos += text.len();
            true
        } else {
            false
        }
    }

    fn malformed(&self, message: impl Into<String>) -> PointcutError {
        malformed_at(self.pos, message)
    }

    fn parse_ident(&mut self) -> Option<String> {
        let start = self.pos;
        let first = self.peek()?;
        if !is_ident_start(first) {
            return None;
        }
        self.bump();
        while self.peek().is_some_and(is_ident_continue) {
            self.bump();
        }
        Some(self.text[start..self.pos].to_string())
    }

    fn parse_or(&mut self) -> Result<Pointcut, PointcutError> {
        let mut pointcut = self.parse_and()?;
        loop {
            self.skip_ws();
            if !self.eat("||") {
                return Ok(pointcut);
            }
            self.skip_ws();
            let right = self.parse_and()?;
            pointcut = Pointcut::Or(Box::new(pointcut), Box::new(right));
        }
    }

    fn parse_and(&mut self) -> Result<Pointcut, PointcutError> {
        let mut pointcut = self.parse_unary()?;
        loop {
            self.skip_ws();
            if !self.eat("&&") {
                return Ok(pointcut);
            }
            self.skip_ws();
            let right = self.parse_unary()?;
            pointcut = Pointcut::And(Box::new(pointcut), Box::new(right));
        }
    }

    fn parse_unary(&mut self) -> Result<Pointcut, PointcutError> {
        self.skip_ws();
        if self.eat("!") {
            self.skip_ws();
            return Ok(Pointcut::Not(Box::new(self.parse_unary()?)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<Pointcut, PointcutError> {
        self.skip_ws();
        let Some(c) = self.peek() else {
            return Err(self.malformed("expected a pointcut designator, named pointcut or `(`"));
        };
        match c {
            '(' => {
                self.bump();
                self.skip_ws();
                if self.peek() == Some(')') {
                    return Err(self.malformed("empty parenthesized pointcut"));
                }
                let inner = self.parse_or()?;
                self.skip_ws();
                if !self.eat(")") {
                    return Err(self.malformed("expected `)`"));
                }
                Ok(inner)
            }
            '@' => self.parse_at_designator(),
            c if is_ident_start(c) => self.parse_designator_or_reference(),
            _ => Err(self.malformed("expected a pointcut designator, named pointcut or `(`")),
        }
    }

    fn parse_at_designator(&mut self) -> Result<Pointcut, PointcutError> {
        self.bump(); // '@'
        let Some(name) = self.parse_ident() else {
            return Err(self.malformed("expected a designator name after `@`"));
        };
        if !matches!(name.as_str(), "annotation" | "within") {
            return Err(PointcutError::UnsupportedDesignator(format!("@{name}")));
        }
        self.skip_ws();
        if !self.eat("(") {
            return Err(self.malformed("expected `(` after the designator"));
        }
        let content_start = self.pos;
        let content = self.scan_paren_content(content_start)?;
        let pattern = annotation_pattern(&content, content_start, &format!("@{name}"))?;
        Ok(if name == "annotation" {
            Pointcut::MethodAnnotation(pattern)
        } else {
            Pointcut::TypeAnnotation(pattern)
        })
    }

    fn parse_designator_or_reference(&mut self) -> Result<Pointcut, PointcutError> {
        let first = self
            .parse_ident()
            .expect("the caller checked the first character");
        match first.as_str() {
            "execution" => {
                self.skip_ws();
                if !self.eat("(") {
                    return Err(self.malformed("expected `(` after `execution`"));
                }
                let content_start = self.pos;
                let content = self.scan_paren_content(content_start)?;
                Ok(Pointcut::Execution(parse_execution(
                    &content,
                    content_start,
                )?))
            }
            "within" => {
                self.skip_ws();
                if !self.eat("(") {
                    return Err(self.malformed("expected `(` after `within`"));
                }
                let content_start = self.pos;
                let content = self.scan_paren_content(content_start)?;
                Ok(Pointcut::Within(type_pattern_arg(
                    &content,
                    content_start,
                    "within",
                )?))
            }
            name if UNSUPPORTED.contains(&name) => {
                Err(PointcutError::UnsupportedDesignator(name.to_string()))
            }
            _ => self.parse_reference(first),
        }
    }

    fn parse_reference(&mut self, first: String) -> Result<Pointcut, PointcutError> {
        let mut segments = vec![first];
        loop {
            self.skip_ws();
            if !self.eat(".") {
                break;
            }
            self.skip_ws();
            let Some(segment) = self.parse_ident() else {
                return Err(self.malformed("expected a name after `.`"));
            };
            segments.push(segment);
        }
        self.skip_ws();
        if !self.eat("(") {
            return Err(self.malformed("expected `(` after the named pointcut reference"));
        }
        let content_start = self.pos;
        let content = self.scan_paren_content(content_start)?;
        if !content.trim().is_empty() {
            return if segments.len() == 1 {
                Err(PointcutError::UnsupportedDesignator(
                    segments.pop().expect("one segment"),
                ))
            } else {
                Err(malformed_at(
                    content_start,
                    "a named pointcut reference takes no arguments",
                ))
            };
        }
        Ok(Pointcut::Reference(PointcutRef { segments }))
    }

    /// 跳过已经读入 `(` 之后的内容，返回不含外层括号的文本；引号里的括号不算结构。
    fn scan_paren_content(&mut self, start: usize) -> Result<String, PointcutError> {
        let mut depth = 1usize;
        let mut quote = None;
        while let Some(c) = self.bump() {
            if let Some(q) = quote {
                if c == '\\' {
                    if self.bump().is_none() {
                        return Err(malformed_at(start, "unterminated string"));
                    }
                } else if c == q {
                    quote = None;
                }
                continue;
            }
            match c {
                '"' | '\'' => quote = Some(c),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        let end = self.pos - c.len_utf8();
                        return Ok(self.text[start..end].to_string());
                    }
                }
                _ => {}
            }
        }
        Err(malformed_at(start, "unbalanced parentheses"))
    }
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '$'
}

fn is_ident_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn malformed_at(offset: usize, message: impl Into<String>) -> PointcutError {
    PointcutError::Malformed {
        offset,
        message: message.into(),
    }
}

fn type_pattern_arg(
    content: &str,
    base: usize,
    designator: &str,
) -> Result<TypePattern, PointcutError> {
    let text = content.trim();
    if text.is_empty() {
        return Err(malformed_at(
            base,
            format!("`{designator}` needs a type pattern"),
        ));
    }
    TypePattern::new(text)
        .ok_or_else(|| malformed_at(base, format!("invalid type pattern `{text}`")))
}

/// `@annotation` / `@within` 的实参；整个实参是一对双引号时去掉引号（兼容把类型名写成字符串
/// 的写法），其余按类型模式解析。
fn annotation_pattern(
    content: &str,
    base: usize,
    designator: &str,
) -> Result<TypePattern, PointcutError> {
    let text = content.trim();
    let text = text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .map(str::trim)
        .unwrap_or(text);
    type_pattern_arg(text, base, designator)
}

/// `execution` 括号里的内容：`[修饰符] 返回类型 [声明类型.]方法名(参数) [throws ...]`。
fn parse_execution(content: &str, base: usize) -> Result<ExecutionPattern, PointcutError> {
    let text = content.trim();
    if text.is_empty() {
        return Err(malformed_at(base, "empty execution pattern"));
    }
    let leading = content.len() - content.trim_start().len();
    let text_start = base + leading;

    let Some(open) = text.find('(') else {
        return Err(malformed_at(
            text_start,
            "expected `(` after the execution method pattern",
        ));
    };
    let Some(close) = find_matching_paren(text, open) else {
        return Err(malformed_at(
            text_start + open,
            "unbalanced parentheses in execution pattern",
        ));
    };
    let head = text[..open].trim_end();
    let params = &text[open + 1..close];
    check_throws(text[close + 1..].trim(), text_start + close + 1)?;

    let tokens: Vec<&str> = head.split_whitespace().collect();
    if tokens.len() < 2 {
        return Err(malformed_at(
            text_start,
            "execution needs a return type and a method pattern",
        ));
    }
    let method = tokens[tokens.len() - 1];
    let return_type = tokens[tokens.len() - 2];
    for modifier in &tokens[..tokens.len() - 2] {
        if !MODIFIERS.contains(modifier) {
            return Err(malformed_at(
                text_start,
                format!("unsupported modifier `{modifier}`"),
            ));
        }
    }
    let return_type = TypePattern::new(return_type).ok_or_else(|| {
        malformed_at(
            text_start,
            format!("invalid return type pattern `{return_type}`"),
        )
    })?;
    let (declaring_type, method_name) = parse_method_pattern(method, text_start)?;
    let params = parse_params(params, text_start + open + 1)?;
    Ok(ExecutionPattern {
        modifiers: tokens[..tokens.len() - 2]
            .iter()
            .map(|modifier| modifier.to_string())
            .collect(),
        return_type,
        declaring_type,
        method_name,
        params,
    })
}

/// `[声明类型.]方法名`；没有点时声明类型是 `*`。
fn parse_method_pattern(text: &str, base: usize) -> Result<(TypePattern, String), PointcutError> {
    let (declaring, name) = match text.rfind('.') {
        // `com.x..*(..)`：最后一个点属于 `..`，声明类型是 `com.x..`，按 `com.x..*`
        Some(i) if i > 0 && text.as_bytes()[i - 1] == b'.' => {
            (format!("{}*", &text[..=i]), &text[i + 1..])
        }
        Some(i) => (text[..i].to_string(), &text[i + 1..]),
        None => ("*".to_string(), text),
    };
    let declaring = declaring.as_str();
    if name.is_empty() {
        return Err(malformed_at(base, "missing method name pattern"));
    }
    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '$' || c == '*')
    {
        return Err(malformed_at(
            base,
            format!("invalid method name pattern `{name}`"),
        ));
    }
    if declaring.is_empty() {
        return Err(malformed_at(base, "missing declaring type pattern"));
    }
    let declaring = TypePattern::new(declaring).ok_or_else(|| {
        malformed_at(
            base,
            format!("invalid declaring type pattern `{declaring}`"),
        )
    })?;
    Ok((declaring, name.to_string()))
}

fn parse_params(text: &str, base: usize) -> Result<ParamPattern, PointcutError> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(ParamPattern::List(Vec::new()));
    }
    if text == ".." {
        return Ok(ParamPattern::Any);
    }
    let mut params = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(malformed_at(base, "empty parameter pattern"));
        }
        if part == ".." {
            params.push(Param::AnySequence);
        } else {
            let pattern = TypePattern::new(part).ok_or_else(|| {
                malformed_at(base, format!("invalid parameter type pattern `{part}`"))
            })?;
            params.push(Param::Type(pattern));
        }
    }
    Ok(ParamPattern::List(params))
}

/// `throws` 子句只做语法接受，不参与匹配。
fn check_throws(tail: &str, base: usize) -> Result<(), PointcutError> {
    if tail.is_empty() {
        return Ok(());
    }
    let Some(rest) = tail.strip_prefix("throws") else {
        return Err(malformed_at(
            base,
            "expected nothing or `throws ...` after the parameter list",
        ));
    };
    if !rest.starts_with(char::is_whitespace) {
        return Err(malformed_at(
            base,
            "expected `throws ...` after the parameter list",
        ));
    }
    if rest.trim().is_empty() {
        return Err(malformed_at(
            base + "throws".len(),
            "expected types after `throws`",
        ));
    }
    Ok(())
}

/// 从 `text[open]` 的 `(` 找到配对的 `)`。
fn find_matching_paren(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote = None;
    let mut chars = text[open..].char_indices();
    while let Some((i, c)) = chars.next() {
        if let Some(q) = quote {
            if c == '\\' {
                chars.next();
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + i);
                }
            }
            _ => {}
        }
    }
    None
}

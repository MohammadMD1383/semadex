//! 纯语法级的功能：文件结构、折叠、扩选、括号匹配。不需要任何语义信息，索引完成前即可用。

use ide_db::SymbolKind;
use syntax::{
    ast::{self, AstNode},
    Direction, NodeOrToken, SyntaxKind, SyntaxNode, TextRange, TextSize,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructureNode {
    pub name: String,
    /// 方法的形参表与返回类型、字段的类型
    pub detail: Option<String>,
    pub kind: SymbolKind,
    pub full_range: TextRange,
    pub focus_range: TextRange,
    pub deprecated: bool,
    pub children: Vec<StructureNode>,
}

fn normalized_text(node: &SyntaxNode) -> String {
    let text = node.text().to_string();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_deprecated(node: &SyntaxNode) -> bool {
    node.children()
        .find_map(ast::ModifierList::cast)
        .is_some_and(|mods| {
            mods.annotations().any(|a| {
                a.name()
                    .is_some_and(|n| n.segments().last().is_some_and(|s| s == "Deprecated"))
            })
        })
}

fn type_decl_node(decl: &ast::TypeDecl) -> Option<StructureNode> {
    let name = decl.name()?;
    let kind = match decl {
        ast::TypeDecl::ClassDecl(_) => SymbolKind::Class,
        ast::TypeDecl::InterfaceDecl(_) => SymbolKind::Interface,
        ast::TypeDecl::EnumDecl(_) => SymbolKind::Enum,
        ast::TypeDecl::RecordDecl(_) => SymbolKind::Record,
        ast::TypeDecl::AnnotationTypeDecl(_) => SymbolKind::Annotation,
    };
    let mut children = Vec::new();
    if let Some(components) = decl.record_components() {
        for param in components.params() {
            let Some(param_name) = param.name() else {
                continue;
            };
            children.push(StructureNode {
                name: param_name.text().to_string(),
                detail: param.ty().map(|ty| normalized_text(ty.syntax())),
                kind: SymbolKind::Field,
                full_range: param.syntax().text_range(),
                focus_range: param_name.syntax().text_range(),
                deprecated: false,
                children: Vec::new(),
            });
        }
    }
    if let Some(body) = decl.body() {
        members(body.syntax(), &mut children);
    }
    Some(StructureNode {
        name: name.text().to_string(),
        detail: None,
        kind,
        full_range: decl.syntax().text_range(),
        focus_range: name.syntax().text_range(),
        deprecated: is_deprecated(decl.syntax()),
        children,
    })
}

fn callable_node(
    node: &SyntaxNode,
    name: Option<ast::Name>,
    params: Option<ast::ParamList>,
    ret: Option<ast::Type>,
    extra_dims: usize,
    kind: SymbolKind,
) -> Option<StructureNode> {
    let name = name?;
    let mut detail = params
        .map(|p| normalized_text(p.syntax()))
        .unwrap_or_else(|| "()".to_owned());
    if let Some(ret) = ret {
        detail.push_str(": ");
        detail.push_str(&normalized_text(ret.syntax()));
        // `int f()[]`
        detail.push_str(&"[]".repeat(extra_dims));
    }
    Some(StructureNode {
        name: name.text().to_string(),
        detail: Some(detail),
        kind,
        full_range: node.text_range(),
        focus_range: name.syntax().text_range(),
        deprecated: is_deprecated(node),
        children: Vec::new(),
    })
}

fn members(body: &SyntaxNode, out: &mut Vec<StructureNode>) {
    for child in body.children() {
        match child.kind() {
            SyntaxKind::ENUM_CONSTANT => {
                let Some(constant) = ast::EnumConstant::cast(child.clone()) else {
                    continue;
                };
                let Some(name) = constant.name() else {
                    continue;
                };
                out.push(StructureNode {
                    name: name.text().to_string(),
                    detail: None,
                    kind: SymbolKind::EnumConstant,
                    full_range: child.text_range(),
                    focus_range: name.syntax().text_range(),
                    deprecated: false,
                    children: Vec::new(),
                });
            }
            SyntaxKind::FIELD_DECL => {
                let Some(field) = ast::FieldDecl::cast(child.clone()) else {
                    continue;
                };
                let ty = field.ty().map(|ty| normalized_text(ty.syntax()));
                let deprecated = is_deprecated(&child);
                for declarator in field.declarators() {
                    let Some(name) = declarator.name() else {
                        continue;
                    };
                    // `int legacy[], matrix[][];`
                    let detail = ty
                        .as_ref()
                        .map(|ty| format!("{ty}{}", "[]".repeat(declarator.extra_dims())));
                    out.push(StructureNode {
                        name: name.text().to_string(),
                        detail,
                        kind: SymbolKind::Field,
                        full_range: child.text_range(),
                        focus_range: name.syntax().text_range(),
                        deprecated,
                        children: Vec::new(),
                    });
                }
            }
            SyntaxKind::METHOD_DECL => {
                let Some(method) = ast::MethodDecl::cast(child.clone()) else {
                    continue;
                };
                out.extend(callable_node(
                    &child,
                    method.name(),
                    method.param_list(),
                    method.return_type(),
                    method.extra_dims(),
                    SymbolKind::Method,
                ));
            }
            SyntaxKind::CONSTRUCTOR_DECL => {
                let Some(ctor) = ast::ConstructorDecl::cast(child.clone()) else {
                    continue;
                };
                out.extend(callable_node(
                    &child,
                    ctor.name(),
                    ctor.param_list(),
                    None,
                    0,
                    SymbolKind::Constructor,
                ));
            }
            _ => {
                if let Some(decl) = ast::TypeDecl::cast(child) {
                    out.extend(type_decl_node(&decl));
                }
            }
        }
    }
}

pub(crate) fn file_structure(cu: &ast::CompilationUnit) -> Vec<StructureNode> {
    cu.type_decls()
        .filter_map(|decl| type_decl_node(&decl))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FoldKind {
    Comment,
    Imports,
    Region,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fold {
    pub range: TextRange,
    pub kind: FoldKind,
}

/// 文件里换行符的位置，用来判断一个范围是否跨行。`SyntaxText` 上的查找每次都要遍历
/// 节点（`slice` 还要从根遍历整个文件），对大文件里的每个节点、每组注释都这样做是平方级的。
struct Newlines(Vec<TextSize>);

impl Newlines {
    fn new(root: &SyntaxNode) -> Newlines {
        let text = root.text().to_string();
        Newlines(
            text.match_indices('\n')
                .map(|(offset, _)| TextSize::from(offset as u32))
                .collect(),
        )
    }

    fn spans_lines(&self, range: TextRange) -> bool {
        let next = self.0.partition_point(|&offset| offset < range.start());
        self.0.get(next).is_some_and(|&offset| offset < range.end())
    }
}

pub(crate) fn folding_ranges(root: &SyntaxNode) -> Vec<Fold> {
    let newlines = Newlines::new(root);
    let mut res = Vec::new();
    let mut seen_import_group = false;
    let mut line_comment_group: Option<TextRange> = None;
    // `//region` … `//endregion`（以及 `// <editor-fold>` … `// </editor-fold>`）
    let mut regions: Vec<TextRange> = Vec::new();

    for element in root.descendants_with_tokens() {
        match element {
            NodeOrToken::Node(node) => match node.kind() {
                SyntaxKind::CLASS_BODY
                | SyntaxKind::BLOCK
                | SyntaxKind::SWITCH_BLOCK
                | SyntaxKind::ARRAY_INITIALIZER
                | SyntaxKind::ARG_LIST
                | SyntaxKind::PARAM_LIST
                | SyntaxKind::ANNOTATION_ARG_LIST => {
                    if newlines.spans_lines(node.text_range()) {
                        res.push(Fold {
                            range: node.text_range(),
                            kind: FoldKind::Region,
                        });
                    }
                }
                SyntaxKind::IMPORT_DECL if !seen_import_group => {
                    seen_import_group = true;
                    let last = node
                        .siblings(Direction::Next)
                        .filter(|n| n.kind() == SyntaxKind::IMPORT_DECL)
                        .last()
                        .unwrap_or_else(|| node.clone());
                    if last != node {
                        let range =
                            TextRange::new(node.text_range().start(), last.text_range().end());
                        res.push(Fold {
                            range,
                            kind: FoldKind::Imports,
                        });
                    }
                }
                _ => {}
            },
            NodeOrToken::Token(token) => match token.kind() {
                SyntaxKind::BLOCK_COMMENT | SyntaxKind::DOC_COMMENT => {
                    if token.text().contains('\n') {
                        res.push(Fold {
                            range: token.text_range(),
                            kind: FoldKind::Comment,
                        });
                    }
                }
                SyntaxKind::LINE_COMMENT if region_marker(token.text()).is_some() => {
                    flush_comment_group(&mut line_comment_group, &newlines, &mut res);
                    if region_marker(token.text()) == Some(true) {
                        regions.push(token.text_range());
                    } else if let Some(start) = regions.pop() {
                        res.push(Fold {
                            range: TextRange::new(start.start(), token.text_range().end()),
                            kind: FoldKind::Region,
                        });
                    }
                }
                SyntaxKind::LINE_COMMENT => {
                    line_comment_group = Some(match line_comment_group {
                        Some(group) => group.cover(token.text_range()),
                        None => token.text_range(),
                    });
                }
                SyntaxKind::WHITESPACE => {
                    // 空行打断连续的行注释
                    if token.text().matches('\n').count() > 1 {
                        flush_comment_group(&mut line_comment_group, &newlines, &mut res);
                    }
                }
                _ => flush_comment_group(&mut line_comment_group, &newlines, &mut res),
            },
        }
    }
    flush_comment_group(&mut line_comment_group, &newlines, &mut res);
    res.sort_by_key(|fold| (fold.range.start(), std::cmp::Reverse(fold.range.end())));
    res
}

/// 行注释是不是折叠区域的标记：`Some(true)` 开始，`Some(false)` 结束。
fn region_marker(comment: &str) -> Option<bool> {
    let body = comment.trim_start_matches('/').trim();
    if body.starts_with("endregion") || body.starts_with("</editor-fold") {
        Some(false)
    } else if body.starts_with("region") || body.starts_with("<editor-fold") {
        Some(true)
    } else {
        None
    }
}

fn flush_comment_group(group: &mut Option<TextRange>, newlines: &Newlines, out: &mut Vec<Fold>) {
    if let Some(range) = group.take() {
        if newlines.spans_lines(range) {
            out.push(Fold {
                range,
                kind: FoldKind::Comment,
            });
        }
    }
}

pub(crate) fn selection_ranges(root: &SyntaxNode, offset: TextSize) -> Vec<TextRange> {
    let Some(token) = syntax::algo::pick_ident_token(root, offset) else {
        return Vec::new();
    };
    let mut res = vec![token.text_range()];
    for node in token.parent_ancestors() {
        let range = node.text_range();
        if res.last() != Some(&range) {
            res.push(range);
        }
    }
    res
}

/// 光标紧邻一个括号时，返回与它配对的括号的位置。
pub(crate) fn matching_brace(root: &SyntaxNode, offset: TextSize) -> Option<TextSize> {
    const PAIRS: &[(SyntaxKind, SyntaxKind)] = &[
        (SyntaxKind::L_CURLY, SyntaxKind::R_CURLY),
        (SyntaxKind::L_PAREN, SyntaxKind::R_PAREN),
        (SyntaxKind::L_BRACK, SyntaxKind::R_BRACK),
    ];
    let token = syntax::algo::token_at_offset(root, offset).find(|t| {
        PAIRS
            .iter()
            .any(|(open, close)| t.kind() == *open || t.kind() == *close)
    })?;
    let parent = token.parent()?;
    let (open, close) = PAIRS
        .iter()
        .find(|(o, c)| token.kind() == *o || token.kind() == *c)?;
    let is_open = token.kind() == *open;
    let wanted = if is_open { *close } else { *open };
    // 配对的括号是同一个父节点下、嵌套深度归零处的那个
    let tokens: Vec<_> = parent
        .children_with_tokens()
        .filter_map(|element| element.into_token())
        .collect();
    let idx = tokens.iter().position(|t| *t == token)?;
    let mut depth = 0i32;
    let iter: Box<dyn Iterator<Item = &syntax::SyntaxToken>> = if is_open {
        Box::new(tokens[idx + 1..].iter())
    } else {
        Box::new(tokens[..idx].iter().rev())
    };
    for candidate in iter {
        if candidate.kind() == token.kind() {
            depth += 1;
        } else if candidate.kind() == wanted {
            if depth == 0 {
                return Some(candidate.text_range().start());
            }
            depth -= 1;
        }
    }
    None
}

/// 注释和字符串里的 `http://` / `https://` 链接：`(范围, 目标)`。
pub(crate) fn document_links(root: &SyntaxNode) -> Vec<(TextRange, String)> {
    let mut links = Vec::new();
    for token in root
        .descendants_with_tokens()
        .filter_map(NodeOrToken::into_token)
    {
        if !matches!(
            token.kind(),
            SyntaxKind::LINE_COMMENT
                | SyntaxKind::BLOCK_COMMENT
                | SyntaxKind::DOC_COMMENT
                | SyntaxKind::STRING_LITERAL
                | SyntaxKind::TEXT_BLOCK
        ) {
            continue;
        }
        let text = token.text();
        let base = token.text_range().start();
        for (start, url) in urls_in(text) {
            let start = base + TextSize::from(start as u32);
            links.push((
                TextRange::at(start, TextSize::from(url.len() as u32)),
                url.to_owned(),
            ));
        }
    }
    links
}

/// 文本里的 URL：`(字节偏移, URL)`。结尾的标点和不成对的右括号不算在内。
fn urls_in(text: &str) -> Vec<(usize, &str)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(pos) = ["https://", "http://"]
        .iter()
        .filter_map(|scheme| text[from..].find(scheme))
        .min()
    {
        let start = from + pos;
        let rest = &text[start..];
        let mut len = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`' | '{' | '}' | '\\')
            })
            .unwrap_or(rest.len());
        // 去掉句末标点和多出来的右括号（`(见 https://x.org/a)`）
        loop {
            let url = &rest[..len];
            let Some(last) = url.chars().last() else {
                break;
            };
            let unbalanced_paren =
                last == ')' && url.matches('(').count() < url.matches(')').count();
            if matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | '*') || unbalanced_paren {
                len -= last.len_utf8();
            } else {
                break;
            }
        }
        let url = &rest[..len];
        if url.len() > "https://".len() && !url.ends_with("://") {
            found.push((start, url));
        }
        from = start + len.max(1);
    }
    found
}

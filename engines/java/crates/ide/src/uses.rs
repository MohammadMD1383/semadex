//! semadex: everything the code of a file uses of the workspace, for questions about the whole
//! project: what nothing uses, and which tests can notice a change.

use base_db::{Db, SourceFile};
use hir::{class_data, Definition, Semantics};
use ide_db::{overrides::overridden_methods, search::is_library_file};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, TextRange,
};

use crate::{navigation::definition_at, rename::accessor_origin, FileId};

/// Where a declaration has its name.
pub type Declared = (FileId, TextRange);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileUses {
    /// Names of classes, fields and methods of the workspace, with what they mean.
    /// Not those in documentation.
    pub uses: Vec<(TextRange, Declared)>,
    /// The file's methods that override or implement others; `None` for one of a library
    /// or of a class that isn't known.
    pub overrides: Vec<(TextRange, Option<Declared>)>,
}

pub(crate) fn file_uses(db: &dyn Db, file: SourceFile) -> FileUses {
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let mut found = FileUses::default();
    for token in root
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
    {
        let range = token.text_range();
        if let Some(name) = token.parent().and_then(ast::Name::cast) {
            if let Some(Definition::Method(method)) = sema.classify_name(file, &name) {
                let overridden = overridden_methods(db, method);
                found
                    .overrides
                    .extend(overridden.methods.iter().map(|overridden| {
                        (range, declared(db, &Definition::Method(overridden.method)))
                    }));
                // A class above that isn't known may well have it.
                if overridden.undecided || overridden.uncertain {
                    found.overrides.push((range, None));
                }
            }
            continue;
        }
        // `this(…)`, `super(…)` and `Name::new` mean constructors.
        let is_name = matches!(
            token.kind(),
            SyntaxKind::THIS_KW | SyntaxKind::SUPER_KW | SyntaxKind::NEW_KW
        ) || token.parent().and_then(ast::NameRef::cast).is_some();
        if !is_name {
            continue;
        }
        if let Some((_, def)) = definition_at(db, file, range.start()) {
            if let Some(at) = declared(db, &def) {
                found.uses.push((range, at));
            }
        }
    }
    found
}

/// Of what a class has without writing it, the class; of an accessor by Lombok, its field.
fn declared(db: &dyn Db, def: &Definition) -> Option<Declared> {
    let class = match def {
        Definition::Class(class) => *class,
        Definition::Field(field) => field.class,
        Definition::Method(method) => {
            if let Some((field, _)) = accessor_origin(db, *method) {
                return declared(db, &Definition::Field(field));
            }
            method.class
        }
        _ => return None,
    };
    if !class_data(db, class)?.is_source {
        return None;
    }
    let source = def
        .source(db)
        .or_else(|| Definition::Class(class).source(db))
        .filter(|source| !is_library_file(db, source.file))?;
    Some((source.file.file_id(db), source.focus_range))
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_fixture::fixture;

    #[test]
    fn a_file_tells_what_it_uses() {
        let fx = fixture(
            r#"
//- /p/Shop.java
package p;
class Shop implements Runnable, Priced {
    private final int fee;
    Shop() { this(1); }
    Shop(int fee) { this.fee = fee; }
    /** Not a use: {@link #price()}. */
    public void run() { price(); "a".length(); }
    public int price() { return fee; }
    static Runnable make() { return Shop::new; }
}
//- /p/Priced.java
package p;
interface Priced { int price(); }
"#,
        );
        let file = fx.files[0].source;
        let found = file_uses(&fx.db, file);
        let text = |at: Declared| -> String {
            // The fixture has some classes of the JDK as source.
            let Some(file) = fx.files.iter().find(|file| file.file_id == at.0) else {
                return "JDK".to_owned();
            };
            let text: &str = file.source.text(&fx.db);
            let line = text[..usize::from(at.1.start())].matches('\n').count();
            format!("{}@{line}", &text[at.1])
        };
        let own = |range| text((fx.files[0].file_id, range));
        let uses: Vec<String> = found
            .uses
            .iter()
            .map(|(range, at)| format!("{} {}", own(*range), text(*at)))
            .filter(|found| !found.ends_with(" JDK"))
            .collect();
        assert_eq!(
            uses,
            [
                "Priced@1 Priced@1",
                "this@3 Shop@4",
                "fee@4 fee@2",
                "price@6 price@7",
                "fee@7 fee@2",
                "Shop@8 Shop@1",
                "new@8 Shop@3",
            ]
        );
        let overrides: Vec<String> = found
            .overrides
            .iter()
            .map(|(range, at)| format!("{} {:?}", own(*range), at.map(text)))
            .collect();
        assert_eq!(
            overrides,
            ["run@6 Some(\"JDK\")", "price@7 Some(\"price@1\")"]
        );
    }
}

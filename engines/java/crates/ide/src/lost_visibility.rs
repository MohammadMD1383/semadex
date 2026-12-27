//! semadex: what can no longer see what once files have moved to other packages.

use base_db::{Db, FileId, SourceFile};
use hir::{class_data, is_subclass_of, ClassId, Definition, Modifiers, Semantics, Visibility};
use ide_db::{definition_flags, overrides::overridden_methods, search::Reference};
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{ast, AstNode, SyntaxKind, SyntaxNode, TextSize};

use crate::move_refactoring::{container_data_is_interface, enclosing_class_at, package_of};

/// A use of `name`, at `offset` of `file`, that `package` can't see.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LostVisibility {
    pub file: FileId,
    pub offset: TextSize,
    pub name: String,
    /// None when it isn't the package that hides it.
    pub package: Option<String>,
}

/// The uses that break when each file goes to the package named with it. What moves along keeps
/// its neighbours.
pub(crate) fn lost_visibility(db: &dyn Db, moves: &[(FileId, String)]) -> Vec<LostVisibility> {
    let sema = Semantics::new(db);
    let package_of_file: FxHashMap<FileId, &str> =
        moves.iter().map(|(f, p)| (*f, p.as_str())).collect();
    // Each with the package that it leaves.
    let files: Vec<(SourceFile, &str, String)> = moves
        .iter()
        .filter_map(|(f, p)| {
            let file = base_db::source_file(db, *f)?;
            Some((file, p.as_str(), declared_package(&sema, file)))
        })
        .collect();
    let mut package_of_class: FxHashMap<ClassId, (&str, &str)> = FxHashMap::default();
    for (file, package, left) in &files {
        let root = base_db::parse(db, *file).syntax_node();
        for decl in root.descendants().filter_map(ast::TypeDecl::cast) {
            package_of_class.extend(
                sema.class_of_decl(*file, &decl)
                    .map(|c| (c, (*package, left.as_str()))),
            );
        }
    }
    let mut lost = FxHashSet::default();
    let mut roots = FxHashMap::default();

    // What they use of those that stay.
    for (file, package, left) in &files {
        let root = base_db::parse(db, *file).syntax_node();
        for name_ref in root.descendants().filter_map(ast::NameRef::cast) {
            let Some(def) = sema.classify_name_ref(*file, &name_ref) else {
                continue;
            };
            let owner = match &def {
                Definition::Class(class) => Some(*class),
                Definition::Field(_) | Definition::Method(_) => def.container_class(),
                _ => None,
            };
            // Of a class that moves too, the uses come below; a local one is seen from nowhere else.
            let moves = def
                .source(db)
                .is_some_and(|source| package_of_file.contains_key(&source.file.file_id(db)));
            let Some(owner) = owner.filter(|_| !moves) else {
                continue;
            };
            let of_interface =
                !matches!(def, Definition::Class(_)) && container_data_is_interface(db, &def);
            if of_interface || package_of(db, owner) == *package {
                continue;
            }
            // It was not the package that let it be seen.
            if package_of(db, owner) != *left {
                continue;
            }
            let hidden = match definition_flags(db, &def).visibility() {
                Visibility::Package => true,
                Visibility::Protected => {
                    !inherits_around(db, &sema, *file, name_ref.syntax(), owner)
                }
                _ => false,
            };
            if hidden {
                lost.insert(LostVisibility {
                    file: file.file_id(db),
                    offset: name_ref.syntax().text_range().start(),
                    name: name_ref.text().to_string(),
                    package: Some((*package).to_owned()),
                });
            }
        }
    }

    // What others use of them.
    for (&class, &(package, left)) in &package_of_class {
        let Some(data) = class_data(db, class) else {
            continue;
        };
        let mut members = vec![(data.flags, Definition::Class(class))];
        if !data.is_interface() {
            members.extend(data.fields.iter().enumerate().map(|(idx, field)| {
                let idx = idx as u32;
                (field.flags, Definition::Field(hir::FieldId { class, idx }))
            }));
            members.extend(data.methods.iter().enumerate().map(|(idx, method)| {
                let id = hir::MethodId {
                    class,
                    idx: idx as u32,
                };
                (method.flags, Definition::Method(id))
            }));
        }
        for (flags, def) in members {
            let is_protected = match flags.visibility() {
                Visibility::Package => false,
                Visibility::Protected => true,
                _ => continue,
            };
            if flags.contains(Modifiers::SYNTHETIC) {
                continue;
            }
            for user in ide_db::search::find_references(db, &def) {
                let from = enclosing_class_at(db, &sema, user.file_id, user.range, &mut roots);
                // An import has no class around it.
                let Some(from) = from else { continue };
                if !names(db, &sema, &user, &def) {
                    continue;
                }
                if package_of(db, from) != left {
                    continue;
                }
                let after = match package_of_file.get(&user.file_id) {
                    Some(package) => (*package).to_owned(),
                    None => package_of(db, from),
                };
                if after == package || is_protected && inherits_at(db, &sema, &user, class) {
                    continue;
                }
                lost.insert(LostVisibility {
                    file: user.file_id,
                    offset: user.range.start(),
                    name: def.name(db).map(|n| n.to_string()).unwrap_or_default(),
                    package: Some(after),
                });
            }
        }
    }
    // An override of a method that only its package sees is none in another package.
    for (&class, &(package, left)) in &package_of_class {
        let Some(data) = class_data(db, class) else {
            continue;
        };
        for idx in 0..data.methods.len() as u32 {
            let method = hir::MethodId { class, idx };
            let above = overridden_by(db, method);
            let mut pairs: Vec<_> = above.into_iter().map(|above| (method, above)).collect();
            if visibility_of(db, method) == Visibility::Package {
                let family = crate::rename::method_family(db, method).into_iter();
                let below = family.filter(|m| overridden_by(db, *m).contains(&method));
                pairs.extend(below.map(|below| (below, method)));
            }
            for (below, above) in pairs {
                let other = if below == method { above } else { below };
                // By the file: a class without a name is not among those above.
                let place = Definition::Method(other).source(db);
                let place = place.and_then(|s| package_of_file.get(&s.file.file_id(db)));
                let after = match place {
                    Some(after) => (*after).to_owned(),
                    None => package_of(db, other.class),
                };
                let hidden = visibility_of(db, above) == Visibility::Package;
                if !hidden || package_of(db, other.class) != left || after == package {
                    continue;
                }
                let Some(source) = Definition::Method(below).source(db) else {
                    continue;
                };
                lost.insert(LostVisibility {
                    file: source.file.file_id(db),
                    offset: source.focus_range.start(),
                    name: Definition::Method(above)
                        .name(db)
                        .map(|n| n.to_string())
                        .unwrap_or_default(),
                    package: if below == method {
                        Some(package.to_owned())
                    } else {
                        Some(after)
                    },
                });
            }
        }
    }
    let mut lost: Vec<LostVisibility> = lost.into_iter().collect();
    lost.sort();
    lost
}

/// Whether `user` means `def` itself, not another method of its family.
pub(crate) fn names(db: &dyn Db, sema: &Semantics<'_>, user: &Reference, def: &Definition) -> bool {
    let Definition::Method(method) = def else {
        return true;
    };
    let Some(file) = base_db::source_file(db, user.file_id) else {
        return false;
    };
    let root = base_db::parse(db, file).syntax_node();
    let named = syntax::algo::token_at_offset(&root, user.range.start())
        .right_biased()
        .and_then(|token| ast::NameRef::cast(token.parent()?))
        .and_then(|name_ref| sema.classify_name_ref(file, &name_ref));
    match named {
        Some(Definition::Method(named)) => named == *method,
        _ => true,
    }
}

fn overridden_by(db: &dyn Db, method: hir::MethodId) -> Vec<hir::MethodId> {
    let all = overridden_methods(db, method).methods;
    all.into_iter().map(|above| above.method).collect()
}

fn visibility_of(db: &dyn Db, method: hir::MethodId) -> Visibility {
    definition_flags(db, &Definition::Method(method)).visibility()
}

fn declared_package(sema: &Semantics<'_>, file: SourceFile) -> String {
    let declaration = sema.parse(file).package();
    let name = declaration.and_then(|declaration| declaration.name());
    name.map(|name| name.text().to_string()).unwrap_or_default()
}

fn inherits_at(db: &dyn Db, sema: &Semantics<'_>, user: &Reference, owner: ClassId) -> bool {
    let Some(file) = base_db::source_file(db, user.file_id) else {
        return false;
    };
    let root = base_db::parse(db, file).syntax_node();
    let token = syntax::algo::token_at_offset(&root, user.range.start()).right_biased();
    let node = token.and_then(|token| token.parent());
    node.is_some_and(|node| inherits_around(db, sema, file, &node, owner))
}

/// Whether a class around `node`, one without a name too, extends `owner`. The class in
/// `new Base() { … }` counts: it may call a protected constructor.
fn inherits_around(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    owner: ClassId,
) -> bool {
    node.ancestors().any(|around| {
        let class = if around.kind() == SyntaxKind::NEW_EXPR {
            let has_body = around
                .children()
                .any(|c| c.kind() == SyntaxKind::CLASS_BODY);
            let named = around
                .children()
                .filter_map(ast::Type::cast)
                .flat_map(|ty| ty.syntax().descendants().filter_map(ast::NameRef::cast))
                .filter_map(|name| match sema.classify_name_ref(file, &name)? {
                    Definition::Class(class) => Some(class),
                    Definition::Method(method) => Some(method.class),
                    _ => None,
                });
            named.last().filter(|_| has_body)
        } else {
            ast::TypeDecl::cast(around).and_then(|decl| sema.class_of_decl(file, &decl))
        };
        class.is_some_and(|class| class == owner || is_subclass_of(db, class, owner))
    })
}

#[cfg(test)]
mod tests {
    use test_fixture::fixture;

    fn lost(files: &str, moves: &[(usize, &str)]) -> Vec<String> {
        let fixture = fixture(files);
        let moves: Vec<_> = moves
            .iter()
            .map(|(file, package)| (fixture.files[*file].file_id, (*package).to_owned()))
            .collect();
        let lost = super::lost_visibility(&fixture.db, &moves);
        let number = |id| fixture.files.iter().position(|f| f.file_id == id).unwrap();
        lost.iter()
            .map(|one| {
                format!(
                    "{} {} from {}",
                    number(one.file),
                    one.name,
                    one.package.clone().unwrap_or_default()
                )
            })
            .collect()
    }

    const SHOP: &str = r#"
//- /shop/Cart.java
package shop;
public class Cart {
    Item item = new Item() { void sell() { } };
    void add() { Runnable all = new Runnable() { public void run() { class Own { } new Own(); } }; }
    protected Cart() { }
    static Object text = new java.util.AbstractList<String>() {
        public String get(int at) { return null; }
        public int size() { removeRange(0, 1); return 0; }
    };
}
//- /shop/Item.java
package shop;
class Item { void sell() { } }
//- /shop/Use.java
package shop;
class Use extends Cart {
    void add() { new Cart() { }; }
}
//- /shop/Other.java
package shop;
public class Other { public Cart cart; void use(Cart cart) { cart.add(); } }
"#;

    #[test]
    fn what_the_package_no_longer_shows_is_named() {
        assert_eq!(
            lost(SHOP, &[(0, "other")]),
            [
                "0 Item from other",
                "0 Item from other",
                "2 add from shop",
                "3 add from shop"
            ]
        );
        assert_eq!(
            lost(SHOP, &[(1, "other")]),
            ["0 Item from shop", "0 Item from shop", "0 sell from shop"]
        );
    }

    #[test]
    fn what_moves_together_still_sees_each_other() {
        let all = [(0, "other"), (1, "other"), (2, "other"), (3, "other")];
        assert_eq!(lost(SHOP, &all), [""; 0]);
        assert_eq!(lost(SHOP, &all[..3]), ["3 add from shop"]);
    }
}

//! semadex: classes and members of the JDK that came after the release that a module is for. With
//! `--release 8` they are errors. With only `-source 8 -target 8`, `javac` takes them, and the
//! program fails on Java 8.

use std::path::PathBuf;

use base_db::{jdk_release, Db};
use hir::{class_header, ClassId, Definition, MethodId, Resolution, Ty};
use rustc_hash::FxHashSet;
use syntax::{
    ast::{self, AstNode},
    TextRange,
};

use crate::{language_level, view::View, Diagnostic, DiagnosticCode, Severity};

struct Check<'a, 'db> {
    view: &'a View<'db>,
    level: u32,
    /// The JDK's own release.
    newest: u32,
    symbols: PathBuf,
    severity: Severity,
}

pub(crate) fn newer_api(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    let Some(check) = Check::new(view) else {
        return;
    };
    let db = view.db;
    let mut imported = FxHashSet::default();
    for node in view.nodes() {
        let Some(import) = ast::ImportDecl::cast(node.clone()) else {
            continue;
        };
        let names = import.syntax().descendants().filter_map(ast::NameRef::cast);
        let Some(last) = names.last() else { continue };
        if let Some(Definition::Class(class)) = view.sema.classify_name_ref(view.file, &last) {
            imported.insert(class);
            check.class(class, last.syntax().text_range(), out);
        }
    }
    for body in &view.bodies {
        let result = body.result(view);
        for (range, resolution) in result.resolutions() {
            match resolution {
                Resolution::Class(class) => {
                    // What is imported is told once, where it is imported.
                    if !imported.contains(class) {
                        check.class(*class, range, out);
                    }
                }
                Resolution::Method(method) => check.method(*method, range, out),
                Resolution::Field(field) => {
                    let Some(data) = hir::field_data(db, *field) else {
                        continue;
                    };
                    let name = data.name.to_string();
                    let had = |class: &jdk_release::ClassAt| class.fields.contains(&name);
                    check.member(field.class, &name, range, &had, out);
                }
                _ => {}
            }
        }
        for new in body.node.descendants().filter_map(ast::NewExpr::cast) {
            let (Some(args), Some(ast::Type::ClassType(ty))) = (new.arg_list(), new.ty()) else {
                continue;
            };
            let info = result.call_info(args.syntax().text_range());
            if let (Some(made), Some(name)) = (info.and_then(|i| i.chosen), ty.name_ref()) {
                check.method(made, name.syntax().text_range(), out);
            }
        }
    }
}

impl<'a, 'db> Check<'a, 'db> {
    /// `None` when the module is for the release of the JDK itself, or nothing tells what the
    /// older one had.
    fn new(view: &'a View<'db>) -> Option<Check<'a, 'db>> {
        let db = view.db;
        let level = language_level::level_of(db, view.file)?;
        let newest = level.jdk?;
        if level.level >= newest {
            return None;
        }
        let workspace = base_db::workspace(db);
        let project = workspace.project(db);
        let base_db::FileKind::Workspace {
            module: Some(module),
            ..
        } = workspace.files(db).get(view.file.file_id(db))?.kind
        else {
            return None;
        };
        // The JDK's API is read as of the release then, when all modules are for the same one.
        let limit = project.api_release();
        if limit == Some(level.level) {
            return None;
        }
        // `src/main/java9` of a jar for several releases.
        let path = view.file.dir(db).replace('\\', "/");
        let is_versioned = path.split('/').any(|part| {
            let number = part.strip_prefix("java").or(part.strip_prefix("jdk"));
            number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        });
        let platform = view.platform.index();
        let home = &workspace.class_paths(db).jdk(project, platform)?.home;
        let symbols = home.join("lib/ct.sym");
        if is_versioned || !jdk_release::is_told(&symbols, level.level) {
            return None;
        }
        Some(Check {
            view,
            level: level.level,
            newest,
            symbols,
            severity: match project.modules.get(module.0 as usize)?.api_release {
                Some(_) => Severity::Error,
                None => Severity::Warning,
            },
        })
    }

    /// The name of a class that every JDK of a release has. Others, as `sun.misc.Unsafe`, aren't
    /// told of the old ones.
    fn name(&self, class: ClassId) -> Option<String> {
        let db = self.view.db;
        let name = class.binary_name(db);
        let is_api = name.starts_with("java/") || name.starts_with("javax/");
        let container = match hir::class_origin(db, class)? {
            hir::ClassOrigin::Binary { container } => container,
            hir::ClassOrigin::Source { .. } => return None,
        };
        let paths = base_db::workspace(db).class_paths(db);
        (is_api && paths.is_jdk_container(container)).then(|| name.to_string())
    }

    fn at(&self, release: u32, name: &str) -> Option<std::sync::Arc<jdk_release::ClassAt>> {
        jdk_release::class_at(&self.symbols, release, name)
    }

    fn class(&self, class: ClassId, range: TextRange, out: &mut Vec<Diagnostic>) {
        let Some(name) = self.name(class) else { return };
        if self.at(self.level, &name).is_some() {
            return;
        }
        let since = self.since(|release| self.at(release, &name).is_some());
        let shown = class_header(self.view.db, class).map(|data| data.name.to_string());
        self.report(
            range,
            &shown.unwrap_or_else(|| name.to_string()),
            since,
            out,
        );
    }

    fn method(&self, method: MethodId, range: TextRange, out: &mut Vec<Diagnostic>) {
        let db = self.view.db;
        let Some(data) = hir::method_data(db, method) else {
            return;
        };
        let is_made = data.is_constructor;
        let name = match is_made {
            true => "<init>".to_owned(),
            false => data.name.to_string(),
        };
        let sig = hir::method_sig(db, method);
        let platform = self.view.platform;
        let taken: Vec<Option<String>> = sig
            .params
            .iter()
            .map(|ty| type_name(db, &ty.erasure(db, platform)))
            .collect();
        let had = |class: &jdk_release::ClassAt| {
            class.methods.iter().any(|(other, types)| {
                let same = |(one, other): (&Option<String>, &String)| {
                    one.as_ref().is_none_or(|one| one == other)
                };
                *other == name && types.len() == taken.len() && taken.iter().zip(types).all(same)
            })
        };
        let shown = match is_made {
            true => format!("new {}(…)", data.name),
            false => name.clone(),
        };
        self.member(method.class, &shown, range, &had, out);
    }

    /// Reports a member that neither its class nor what that extends had.
    fn member(
        &self,
        class: ClassId,
        shown: &str,
        range: TextRange,
        had: &dyn Fn(&jdk_release::ClassAt) -> bool,
        out: &mut Vec<Diagnostic>,
    ) {
        let db = self.view.db;
        let Some(name) = self.name(class) else { return };
        let Some(own) = self.at(self.level, &name) else {
            return;
        };
        if had(&own) {
            return;
        }
        let ty = Ty::class(class);
        let above: Vec<String> = hir::all_super_tys(db, self.view.platform, &ty)
            .iter()
            .filter_map(|ty| match ty {
                Ty::Class(class, _) => self.name(*class),
                _ => None,
            })
            .collect();
        let has = |release| {
            let mut classes = above.iter().filter_map(|name| self.at(release, name));
            classes.any(|class| had(&class))
        };
        if !has(self.level) {
            self.report(range, shown, self.since(has), out);
        }
    }

    /// The first release after that of the module in which something is.
    fn since(&self, has: impl Fn(u32) -> bool) -> u32 {
        let mut between = self.level + 1..self.newest;
        let told = |release: &u32| jdk_release::is_told(&self.symbols, *release) && has(*release);
        between.find(told).unwrap_or(self.newest)
    }

    fn report(&self, range: TextRange, what: &str, since: u32, out: &mut Vec<Diagnostic>) {
        out.push(Diagnostic {
            range,
            message: format!(
                "`{what}` came with Java {since}, and this module is for Java {}",
                self.level
            ),
            severity: self.severity,
            code: DiagnosticCode::NewerApi,
            unused: false,
        });
    }
}

/// The simple name of a type without its arguments, as [`jdk_release::ClassAt`] has it.
fn type_name(db: &dyn Db, ty: &Ty) -> Option<String> {
    Some(match ty {
        Ty::Primitive(primitive) => primitive.name().to_owned(),
        Ty::Class(class, _) => {
            let name = class.binary_name(db);
            name.rsplit(['/', '$']).next()?.to_owned()
        }
        Ty::Array(element) => format!("{}[]", type_name(db, element)?),
        _ => return None,
    })
}

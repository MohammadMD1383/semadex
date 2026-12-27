//! Multi-file test fixtures, so tests read like the workspaces they model:
//!
//! ```text
//! //- /common/src/main/kotlin/a/Money.kt module=:common
//! package a
//! class Money
//! //- /api/src/main/kotlin/b/Use.kt module=:api deps=:common
//! package b
//! import a.Money
//! val price: Mon$0ey = TODO()
//! ```
//!
//! Each `//- /path` line starts a file. `module=:name` (default `:app`) and
//! `set=name` (default `main`) say which source set it belongs to;
//! `classpath=partial` marks the source set's classpath as only partly
//! resolved by the build; `werror` compiles it with warnings as errors,
//! `api=2.0` against that Kotlin API version, `optin=a.Beta` opting in to
//! that marker;
//! `deps=:a,:b/test` lists the source sets it sees (`/main` by default);
//! `root=/app` makes that directory the source set's root, so a file's
//! directory below it implies its package (`/app/a/b/X.kt`: `a.b`), as a
//! Gradle source root does — else the file's own directory is a root.
//! `role=library` makes the file a library's, opened by navigating into it,
//! and `role=outside` one outside every source root: neither belongs to a
//! source set. A file under `/build` is generated, the fixture's modules
//! all being in `/`. A single `$0` marks the cursor; it is removed from the
//! text.

use std::path::PathBuf;
use std::sync::Arc;

use project_model::{
    Classpath, CompilerOptions, ModelOrigin, Module, ModuleId, Platform, ProjectModel, SourceRoot,
    SourceSet as ModelSourceSet, SourceSetId, SourceSetKind,
};
use syntax::Language;
use vfs::{FileId, Vfs};

use crate::{FileChange, FileRole, RootDatabase, SourceDatabase};

/// The cursor marker inside fixture text.
pub const CURSOR: &str = "$0";

pub struct Fixture {
    pub database: RootDatabase,
    pub vfs: Vfs,
    /// The file and byte offset of `$0`, when the fixture has one.
    pub cursor: Option<(FileId, usize)>,
}

struct FixtureFile {
    path: PathBuf,
    module: String,
    set: String,
    dependencies: Vec<(String, String)>,
    classpath: Classpath,
    compiler: CompilerOptions,
    /// The source root the file is under, when given.
    root: Option<PathBuf>,
    /// Set for a file in no source set: a library's, or one outside.
    standalone: Option<FileRole>,
    text: String,
}

/// The source root of the file at `path`; a `*.main.kts` is its own.
fn source_root_of(model: &ProjectModel, path: &std::path::Path) -> Option<SourceRoot> {
    let root = model.source_root_of(path)?;
    let is_script = path.to_string_lossy().ends_with(".main.kts");
    let origin = if is_script {
        project_model::RootOrigin::Script
    } else {
        root.origin
    };
    Some(SourceRoot { origin, ..root })
}

impl Fixture {
    pub fn parse(fixture: &str) -> Fixture {
        let files = split(fixture);
        let model = model_of(&files);
        let mut vfs = Vfs::default();
        let mut cursor = None;
        let mut changes = Vec::new();
        for file in &files {
            let mut text = file.text.clone();
            let marker = text.find(CURSOR);
            if marker.is_some() {
                text = text.replacen(CURSOR, "", 1);
            }
            let file_id = vfs.set_contents(&file.path, Some(Arc::from(text.as_str())));
            if let Some(offset) = marker {
                cursor = Some((file_id, offset));
            }
            changes.push(FileChange {
                file: file_id,
                text: Some(Arc::from(text.as_str())),
                language: Language::of_path(&file.path).unwrap_or(Language::Kotlin),
                role: match (file.standalone, source_root_of(&model, &file.path)) {
                    (Some(standalone), _) => standalone,
                    (None, Some(root)) => FileRole::InSourceSet(root),
                    (None, None) => FileRole::Outside,
                },
                directory_package: model.directory_package(&file.path),
            });
        }
        let mut database = RootDatabase::default();
        database.apply_change(changes);
        database.set_project_model(Arc::new(model));
        Fixture {
            database,
            vfs,
            cursor,
        }
    }

    /// Replaces the text of the fixture file at `path`, as an editor would.
    pub fn edit(&mut self, path: &str, text: &str) {
        let file_id = self.file(path);
        let source = self
            .database
            .source_file(file_id)
            .expect("a fixture file is in the database");
        let change = FileChange {
            file: file_id,
            text: Some(Arc::from(text)),
            language: source.language(&self.database),
            role: source.role(&self.database),
            directory_package: source.directory_package(&self.database).clone(),
        };
        self.vfs
            .set_contents(std::path::Path::new(path), Some(Arc::from(text)));
        self.database.apply_change(vec![change]);
    }

    pub fn cursor(&self) -> (FileId, usize) {
        self.cursor.expect("the fixture has a `$0` cursor")
    }

    pub fn file(&self, path: &str) -> FileId {
        self.vfs
            .file_id(std::path::Path::new(path))
            .unwrap_or_else(|| panic!("no fixture file {path}"))
    }
}

fn split(fixture: &str) -> Vec<FixtureFile> {
    let mut files: Vec<FixtureFile> = Vec::new();
    for line in fixture.lines() {
        let Some(header) = line.trim_start().strip_prefix("//- ") else {
            if let Some(file) = files.last_mut() {
                file.text.push_str(line);
                file.text.push('\n');
            }
            continue;
        };
        let mut words = header.split_whitespace();
        let path = PathBuf::from(words.next().expect("a fixture file header names a path"));
        let mut file = FixtureFile {
            path,
            module: ":app".to_owned(),
            set: "main".to_owned(),
            dependencies: Vec::new(),
            classpath: Classpath::Complete,
            compiler: CompilerOptions::default(),
            root: None,
            standalone: None,
            text: String::new(),
        };
        for word in words {
            if let Some(module) = word.strip_prefix("module=") {
                file.module = module.to_owned();
            } else if let Some(set) = word.strip_prefix("set=") {
                file.set = set.to_owned();
            } else if word == "classpath=partial" {
                file.classpath = Classpath::Partial;
            } else if word == "werror" {
                file.compiler.warnings_as_errors = true;
            } else if let Some(version) = word.strip_prefix("api=") {
                file.compiler.api_version = Some(version.to_owned());
            } else if let Some(version) = word.strip_prefix("lang=") {
                file.compiler.language_version = Some(version.to_owned());
            } else if word == "explicit-api" {
                file.compiler.explicit_api = project_model::WarningLevel::Error;
            } else if let Some(release) = word.strip_prefix("jdk=") {
                file.compiler.jdk_release = release.parse().ok();
            } else if let Some(marker) = word.strip_prefix("optin=") {
                file.compiler.opt_in.push(marker.to_owned());
            } else if word == "role=library" {
                file.standalone = Some(FileRole::Library);
            } else if word == "role=outside" {
                file.standalone = Some(FileRole::Outside);
            } else if let Some(root) = word.strip_prefix("root=") {
                file.root = Some(PathBuf::from(root));
            } else if let Some(dependencies) = word.strip_prefix("deps=") {
                file.dependencies = dependencies
                    .split(',')
                    .map(|dependency| match dependency.split_once('/') {
                        Some((module, set)) => (module.to_owned(), set.to_owned()),
                        None => (dependency.to_owned(), "main".to_owned()),
                    })
                    .collect();
            }
        }
        files.push(file);
    }
    files
}

/// A model with one source set per distinct `(module, set)` of the files;
/// each file's directory is its source set's directory.
fn model_of(files: &[FixtureFile]) -> ProjectModel {
    let mut modules: Vec<Module> = Vec::new();
    let mut source_sets: Vec<ModelSourceSet> = Vec::new();
    let mut declared_dependencies: Vec<(SourceSetId, Vec<(String, String)>)> = Vec::new();
    let in_source_sets = files.iter().filter(|file| file.standalone.is_none());
    for file in in_source_sets {
        let module_index = match modules.iter().position(|module| module.name == file.module) {
            Some(index) => index,
            None => {
                modules.push(Module {
                    name: file.module.clone(),
                    directory: PathBuf::from("/"),
                    build_directory: PathBuf::from("/build"),
                    source_sets: Vec::new(),
                });
                modules.len() - 1
            }
        };
        let existing = modules[module_index]
            .source_sets
            .iter()
            .copied()
            .find(|id| source_sets[id.0 as usize].name == file.set);
        let id = match existing {
            Some(id) => id,
            None => {
                let id = SourceSetId(source_sets.len() as u32);
                source_sets.push(ModelSourceSet {
                    unresolved: Vec::new(),
                    id,
                    module: ModuleId(module_index as u32),
                    name: file.set.clone(),
                    kind: SourceSetKind::of_name(&file.set),
                    platform: Platform::of_name(&file.set),
                    directories: Vec::new(),
                    dependencies: Vec::new(),
                    libraries: Vec::new(),
                    classpath: file.classpath,
                    // A fixture is a whole build: it says its options.
                    compiler: CompilerOptions {
                        declared: true,
                        ..CompilerOptions::default()
                    },
                });
                modules[module_index].source_sets.push(id);
                id
            }
        };
        // Any of a source set's files may say its classpath is partial, or
        // give its compiler options.
        if file.classpath == Classpath::Partial {
            source_sets[id.0 as usize].classpath = Classpath::Partial;
        }
        if file.compiler != CompilerOptions::default() {
            source_sets[id.0 as usize].compiler = CompilerOptions {
                declared: true,
                ..file.compiler.clone()
            };
        }
        let directory = file
            .root
            .clone()
            .or_else(|| file.path.parent().map(PathBuf::from))
            .unwrap_or_default();
        let directories = &mut source_sets[id.0 as usize].directories;
        if !directories.contains(&directory) {
            directories.push(directory);
        }
        declared_dependencies.push((id, file.dependencies.clone()));
    }
    for (id, dependencies) in declared_dependencies {
        for (module, set) in dependencies {
            let target = modules
                .iter()
                .find(|candidate| candidate.name == module)
                .and_then(|candidate| {
                    candidate
                        .source_sets
                        .iter()
                        .copied()
                        .find(|candidate_set| source_sets[candidate_set.0 as usize].name == set)
                })
                .unwrap_or_else(|| panic!("fixture dependency {module}/{set} has no files"));
            let own = &mut source_sets[id.0 as usize].dependencies;
            if !own.contains(&target) {
                own.push(target);
            }
        }
    }
    // A test source set sees its module's main one, as Gradle sets it up.
    let snapshot: Vec<(SourceSetId, ModuleId, SourceSetKind)> = source_sets
        .iter()
        .map(|set| (set.id, set.module, set.kind))
        .collect();
    for source_set in &mut source_sets {
        if source_set.kind == SourceSetKind::Main {
            continue;
        }
        for (id, module, kind) in &snapshot {
            let same_module_main = *module == source_set.module && *kind == SourceSetKind::Main;
            if same_module_main && !source_set.dependencies.contains(id) {
                source_set.dependencies.push(*id);
            }
        }
    }
    ProjectModel::new(
        PathBuf::from("/"),
        ModelOrigin::Exported,
        modules,
        source_sets,
        None,
    )
}

/// The few `kotlin` and `java` declarations tests lean on, written as
/// sources: enough of the standard library for calls, generics and lambdas.
pub const MINI_STDLIB: &str = r#"
//- /lib/kotlin/Any.kt
package kotlin
open class Any {
    open fun toString(): String = TODO()
    open fun hashCode(): Int = TODO()
}
class String : CharSequence, Comparable<String> {
    val length: Int = 0
    fun plus(other: Any?): String = TODO()
}
interface CharSequence
interface Comparable<in T> {
    fun compareTo(other: T): Int
}
fun interface Comparator<T> {
    fun compare(a: T, b: T): Int
}
class Int : Number(), Comparable<Int> {
    fun plus(other: Int): Int = TODO()
    operator fun inc(): Int = TODO()
    operator fun dec(): Int = TODO()
}
class Long : Number()
class Double : Number()
class Float : Number()
class Byte : Number()
annotation class Suppress(vararg val names: String)
abstract class Number
class Boolean
class Unit
class Nothing
class Array<T>(val size: Int) {
    fun get(index: Int): T = TODO()
}
class IntArray(val size: Int)
abstract class Enum<E : Enum<E>>(val name: String, val ordinal: Int)
fun <T> T.also(block: (T) -> Unit): T {
    contract { callsInPlace(block, InvocationKind.EXACTLY_ONCE) }
    return TODO()
}
fun <T, R> T.let(block: (T) -> R): R {
    contract { callsInPlace(block, InvocationKind.EXACTLY_ONCE) }
    return TODO()
}
fun <T> T.apply(block: T.() -> Unit): T {
    contract { callsInPlace(block, InvocationKind.EXACTLY_ONCE) }
    return TODO()
}
fun <R> run(block: () -> R): R {
    contract { callsInPlace(block, InvocationKind.EXACTLY_ONCE) }
    return TODO()
}
fun TODO(): Nothing = TODO()
annotation class RequiresOptIn(val message: String = "", val level: Level = Level.ERROR) {
    enum class Level { WARNING, ERROR }
}
annotation class OptIn(vararg val markerClass: Any)
fun <T, R> with(receiver: T, block: T.() -> R): R {
    contract { callsInPlace(block, InvocationKind.EXACTLY_ONCE) }
    return TODO()
}
fun <T : Any> requireNotNull(value: T?): T {
    contract { returns() implies (value != null) }
    return TODO()
}
fun <T : Any> checkNotNull(value: T?): T {
    contract { returns() implies (value != null) }
    return TODO()
}
fun require(value: Boolean) {
    contract { returns() implies value }
}
fun check(value: Boolean) {
    contract { returns() implies value }
}
fun assert(value: Boolean) {}
fun CharSequence?.isNullOrEmpty(): Boolean {
    contract { returns(false) implies (this@isNullOrEmpty != null) }
    return TODO()
}
fun println(message: Any?) {}
fun println(message: Int) {}
data class Pair<out A, out B>(val first: A, val second: B)
infix fun <A, B> A.to(that: B): Pair<A, B> = TODO()
//- /lib/kotlin/jvm/JvmName.kt
package kotlin.jvm
annotation class JvmName(val name: String)
//- /lib/kotlin/collections/Collections.kt
package kotlin.collections
interface Iterable<out T> {
    fun iterator(): Iterator<T>
}
interface Iterator<out T> {
    fun next(): T
}
interface Collection<out E> : Iterable<E> {
    val size: Int
}
interface List<out E> : Collection<E> {
    fun get(index: Int): E
    fun first(): E
}
interface MutableList<E> : List<E> {
    fun add(element: E): Boolean
}
interface MutableMap<K, V> : Map<K, V>
interface Map<K, out V> {
    fun get(key: K): V?
    interface Entry<out K, out V> {
        val key: K
        val value: V
    }
}
typealias ArrayList<E> = java.util.ArrayList<E>
fun <T> listOf(vararg elements: T): List<T> = TODO()
fun <T> emptyList(): List<T> = TODO()
fun <T, R> Iterable<T>.map(transform: (T) -> R): List<R> = TODO()
fun <T> Iterable<T>.filter(predicate: (T) -> Boolean): List<T> = TODO()
fun <T> Iterable<T>.any(predicate: (T) -> Boolean): Boolean = TODO()
fun <T> Iterable<T>.forEach(action: (T) -> Unit) {}
fun <T> Iterable<T>.sortedWith(comparator: Comparator<in T>): List<T> = TODO()
fun <T> compareBy(vararg selectors: (T) -> Comparable<*>?): Comparator<T> = TODO()
//- /lib/java/lang/Object.java
package java.lang;
public class Object {}
//- /lib/java/lang/String.java
package java.lang;
public final class String {}
//- /lib/java/util/List.java
package java.util;
public interface List<E> {}
//- /lib/java/util/ArrayList.java
package java.util;
public class ArrayList<E> implements List<E> {
    public E remove(int index) { return null; }
}
"#;

impl Fixture {
    /// `fixture` with [`MINI_STDLIB`] alongside.
    pub fn with_mini_stdlib(fixture: &str) -> Fixture {
        Fixture::parse(&format!("{MINI_STDLIB}{fixture}"))
    }
}

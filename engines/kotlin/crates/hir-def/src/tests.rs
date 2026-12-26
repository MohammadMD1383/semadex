use base_db::SourceDatabase;
use base_db::fixture::Fixture;
use expect_test::{Expect, expect};
use intern::Path;

use crate::file_item_tree;
use crate::item_tree::ItemKind;
use crate::resolver::{Resolution, resolve_import_path, resolve_type_path};

fn check_item_tree(fixture: &str, expected: Expect) {
    let fixture = Fixture::parse(fixture);
    let db = &fixture.database;
    let file = db.all_files()[0];
    expected.assert_eq(&file_item_tree(db, file).pretty());
}

/// Resolves the type name `path` written at the fixture's `$0` and
/// describes the result as `path:Name` (or the other outcomes).
fn check_type(fixture: &str, path: &str, expected: Expect) {
    let fixture = Fixture::parse(fixture);
    let (file_id, offset) = fixture.cursor();
    let db = &fixture.database;
    let file = db.source_file(file_id).unwrap();
    let resolution = resolve_type_path(db, file, &Path::parse(path), offset);
    expected.assert_eq(&describe(&fixture, &resolution));
}

fn describe(fixture: &Fixture, resolution: &Resolution) -> String {
    let db = &fixture.database;
    let location = |location: &crate::ItemLocation| {
        let tree = crate::item_tree(db, location.container);
        let place = match location.file() {
            Some(file) => fixture.vfs.path(file.file_id(db)).display().to_string(),
            None => format!("library {}", tree.package),
        };
        format!("{place}:{}", tree.item(location.item).name)
    };
    match resolution {
        Resolution::Declaration(found) => location(found),
        Resolution::TypeParameter { owner, index } => {
            let tree = crate::item_tree(db, owner.container);
            let item = tree.item(owner.item);
            format!(
                "type parameter {} of {}",
                item.type_parameters[*index].name, item.name
            )
        }
        Resolution::Ambiguous(found) => {
            let found: Vec<String> = found.iter().map(location).collect();
            format!("ambiguous: {}", found.join(", "))
        }
        Resolution::Package(path) => format!("package {path}"),
        Resolution::Unresolved => "unresolved".to_owned(),
    }
}

#[test]
fn kotlin_item_tree() {
    check_item_tree(
        r#"
//- /src/Sample.kt
@file:JvmName("Sample")
package com.example.app

import java.util.UUID
import com.example.other.Helper as Aid
import com.example.util.*

typealias Mapper<T> = (T) -> String

enum class Color(val code: Int) { RED(1), GREEN(2); fun hex(): String = "" }
fun interface Check { fun run(): Boolean }
sealed interface Shape
@Deprecated("old") annotation class Marker
data class Point<T : Comparable<T>>(val x: T, private var y: Int = 0, label: String) : Shape, Base(1) {
    constructor(x: T) : this(x, 0, "")
    val size: Int get() = 1
    internal fun <R> map(vararg values: R, block: T.(R) -> Unit = {}): List<R>? = null
    companion object { const val ZERO = 0 }
    inner class Nested
    object Single
}
private val top: Map<String, List<out Number>>? = null
fun String.shout(): String = uppercase()
suspend fun load(id: UUID, retry: suspend () -> Unit): Result<com.example.Model>? = null
"#,
        expect![[r#"
            package com.example.app
            import java.util.UUID
            import com.example.other.Helper as Aid
            import com.example.util.*
            typealias Mapper<T> = (T) -> String
            enum class Color(code: Int)
              val code: Int
              entry RED
              entry GREEN
              fun hex(): String
            fun interface Check
              abstract fun run(): Boolean
            sealed interface Shape
            @Deprecated annotation class Marker
            data class Point<T : Comparable<T>>(x: T, y: Int = …, label: String) : Shape, Base
              val x: T
              private var y: Int
              constructor Point(x: T)
              val size: Int
              internal fun map<R>(vararg values: R, block: T.(R) -> Unit = …): List<R>?
              companion object Companion
                const val ZERO
              inner class Nested
              object Single
            private val top: Map<String, List<out Number>>?
            fun String.shout(): String
            suspend fun load(id: UUID, retry: suspend () -> Unit): Result<com.example.Model>?
        "#]],
    );
}

#[test]
fn a_comment_between_suspend_and_its_function_type_keeps_it_suspending() {
    check_item_tree(
        r#"
//- /src/Retry.kt
package app
fun retry(block: suspend /* later */ () -> Unit) {}
"#,
        expect![[r#"
            package app
            fun retry(block: suspend () -> Unit)
        "#]],
    );
}

#[test]
fn written_deprecations_keep_their_message_replacement_and_level() {
    let fixture = Fixture::parse(
        r#"
//- /src/Old.kt
package app
annotation class Deprecation(val reason: String)
class Holder(@Deprecated("Use size") val count: Int) {
    @Deprecated("Use b", ReplaceWith("b()"), level = DeprecationLevel.ERROR)
    fun a() {}
    @Deprecated(level = HIDDEN, message = "m" + "n") val c = 1
    @java.lang.Deprecated fun javaStyle() {}
    @Deprecation("not this one") fun lookalike() {}
    fun fresh() {}
}
"#,
    );
    let db = &fixture.database;
    let file = db.all_files()[0];
    let tree = file_item_tree(db, file);
    let described: Vec<String> = tree
        .indexed_items()
        .filter(|(_, item)| item.kind != ItemKind::Constructor)
        .map(|(id, item)| match tree.deprecation(id) {
            Some(deprecation) => format!(
                "{} {:?} {:?} {:?} {:?}",
                item.name,
                deprecation.level,
                deprecation.origin,
                deprecation.message,
                deprecation.replace_with
            ),
            None => format!("{} -", item.name),
        })
        .collect();
    expect![[r#"
        Deprecation -
        reason -
        Holder -
        count Warning Kotlin Some("Use size") None
        a Error Kotlin Some("Use b") Some("b()")
        c Hidden Kotlin None None
        javaStyle Warning Java None None
        lookalike -
        fresh -"#]]
    .assert_eq(&described.join("\n"));
}

#[test]
fn written_opt_in_markers_and_annotation_classes() {
    let fixture = Fixture::parse(
        r#"
//- /src/Api.kt
package app
@RequiresOptIn(level = RequiresOptIn.Level.WARNING, message = "Still changing")
annotation class Beta
@RequiresOptIn
annotation class Internal
annotation class Plain
@Beta @Plain fun beta() {}
@Internal @Deprecated("x") @Suppress("UNUSED") class Hidden
fun plain() {}
"#,
    );
    let db = &fixture.database;
    let file = db.all_files()[0];
    let tree = file_item_tree(db, file);
    let described: Vec<String> = tree
        .indexed_items()
        .filter(|(_, item)| item.kind != ItemKind::Constructor)
        .map(|(id, item)| {
            let marker = tree
                .opt_in_marker(id)
                .map(|marker| format!(" marker {:?} {:?}", marker.level, marker.message))
                .unwrap_or_default();
            let annotations: Vec<String> = tree
                .annotations(id)
                .iter()
                .map(|path| path.to_string())
                .collect();
            format!("{} {annotations:?}{marker}", item.name)
        })
        .collect();
    expect![[r#"
        Beta ["RequiresOptIn"] marker Warning Some("Still changing")
        Internal ["RequiresOptIn"] marker Error None
        Plain []
        beta ["Beta", "Plain"]
        Hidden ["Internal"]
        plain []"#]]
    .assert_eq(&described.join("\n"));
}

#[test]
fn java_item_tree() {
    check_item_tree(
        r#"
//- /src/Repo.java
package com.example.data;

import java.util.*;
import java.util.function.Function;

public interface Repo<T, ID> extends Base<T>, java.io.Serializable {
    int LIMIT = 10;
    Optional<T> findById(ID id);
    <R> List<R> map(Function<? super T, ? extends R> mapper, String... tags);
    enum Mode { FAST, SAFE; public static Mode parse(String text) { return FAST; } }
    class Impl implements Repo<String, Long> {
        private final Map<String, int[]> cache = null;
        Impl(int size) {}
        @Deprecated protected void evict() {}
    }
}
"#,
        expect![[r#"
            package com.example.data
            import java.util.*
            import java.util.function.Function
            interface Repo<T, ID> : Base<T>, java.io.Serializable
              static final val LIMIT: int
              abstract fun findById(id: ID): Optional<T>
              abstract fun map<R>(mapper: Function<in T, out R>, vararg tags: String): List<R>
              enum class Mode
                static entry FAST
                static entry SAFE
                static fun parse(text: String): Mode
              class Impl : Repo<String, Long>
                private final val cache: Map<String, int[]>
                package-private constructor Impl(size: int)
                protected @Deprecated fun evict(): void
        "#]],
    );
}

#[test]
fn a_namesake_in_a_module_the_file_doesnt_depend_on_is_invisible() {
    check_type(
        r#"
//- /common/a/Money.kt module=:common
package a
class Money
//- /other/a/Money.kt module=:other
package a
class Money(val cents: Long)
//- /api/b/Use.kt module=:api deps=:common
package b
import a.Money
val price: Money$0? = null
"#,
        "Money",
        expect!["/common/a/Money.kt:Money"],
    );
}

#[test]
fn the_same_class_in_two_visible_modules_is_ambiguous() {
    check_type(
        r#"
//- /one/a/Money.kt module=:one
package a
class Money
//- /two/a/Money.kt module=:two
package a
class Money
//- /api/b/Use.kt module=:api deps=:one,:two
package b
import a.Money
val price: Money$0? = null
"#,
        "Money",
        expect!["ambiguous: /one/a/Money.kt:Money, /two/a/Money.kt:Money"],
    );
}

#[test]
fn explicit_import_beats_same_package_which_beats_star_import() {
    let fixture = r#"
//- /app/x/Id.kt
package x
class Id
//- /app/y/Id.kt
package y
class Id
//- /app/z/Id.kt
package z
class Id
//- /app/x/Use.kt
package x
import y.Id
import z.*
val id: Id$0? = null
"#;
    check_type(fixture, "Id", expect!["/app/y/Id.kt:Id"]);
    check_type(
        &fixture.replace("import y.Id\n", ""),
        "Id",
        expect!["/app/x/Id.kt:Id"],
    );
}

#[test]
fn two_star_imports_with_the_name_are_ambiguous() {
    check_type(
        r#"
//- /app/y/Id.kt
package y
class Id
//- /app/z/Id.kt
package z
class Id
//- /app/x/Use.kt
package x
import y.*
import z.*
val id: Id$0? = null
"#,
        "Id",
        expect!["ambiguous: /app/y/Id.kt:Id, /app/z/Id.kt:Id"],
    );
}

#[test]
fn a_type_parameter_shadows_a_class_of_the_same_name() {
    check_type(
        r#"
//- /app/x/T.kt
package x
class T
class Box<T>(val item: T$0)
"#,
        "T",
        expect!["type parameter T of Box"],
    );
}

#[test]
fn nested_classes_of_enclosing_classes_and_their_supertypes() {
    let fixture = r#"
//- /app/x/Base.kt
package x
open class Base { class State }
class State
//- /app/x/Screen.kt
package x
class Screen : Base() {
    class Event
    fun handle(event: Event, state: State$0) {}
}
"#;
    check_type(fixture, "State", expect!["/app/x/Base.kt:State"]);
    check_type(fixture, "Event", expect!["/app/x/Screen.kt:Event"]);
}

#[test]
fn a_supertype_cycle_ends_and_still_finds_what_is_outside_it() {
    let fixture = r#"
//- /app/x/Cycle.kt
package x
open class Holder { class Found }
open class A : B, D, Holder
open class B : A, D, Holder
open class D : A, B, Holder
class Use : A {
    val found: Found? = null
    val missing: Missing$0? = null
}
"#;
    let started = std::time::Instant::now();
    check_type(fixture, "Missing", expect!["unresolved"]);
    check_type(fixture, "Found", expect!["/app/x/Cycle.kt:Found"]);
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn a_nested_class_reached_through_a_diamond_is_one_class() {
    check_type(
        r#"
//- /app/x/Diamond.kt
package x
open class Root { class Key }
open class Left : Root
open class Right : Root
class Leaf : Left, Right {
    val key: Key$0? = null
}
"#,
        "Key",
        expect!["/app/x/Diamond.kt:Key"],
    );
}

/// semadex: as kotlinc: only a class's nested classes are its subclasses' too.
#[test]
fn a_class_nested_in_an_interface_is_not_inherited() {
    check_type(
        r#"
//- /app/x/Query.kt
package x
interface Query { class Key }
class Direct : Query {
    val key: Key$0? = null
}
"#,
        "Key",
        expect!["unresolved"],
    );
}

#[test]
fn a_class_at_the_start_of_its_file_resolves_its_supertypes_outside_itself() {
    let fixture = r#"
//- /app/Screen.kt
class Screen : First, Second, Third {
    val state: State$0? = null
}
open class First
open class Second
open class Third { class State }
"#;
    let started = std::time::Instant::now();
    check_type(fixture, "State", expect!["/app/Screen.kt:State"]);
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn qualified_names_resolve_by_package_or_by_outer_class() {
    let fixture = r#"
//- /app/a/b/Outer.kt
package a.b
class Outer { class Inner }
//- /app/c/Use.kt
package c
import a.b.Outer
val first: a.b.Outer.Inner? = null
val second: Outer.Inner$0? = null
"#;
    check_type(
        fixture,
        "a.b.Outer.Inner",
        expect!["/app/a/b/Outer.kt:Inner"],
    );
    check_type(fixture, "Outer.Inner", expect!["/app/a/b/Outer.kt:Inner"]);
    check_type(fixture, "a.b", expect!["package a.b"]);
}

#[test]
fn main_code_does_not_see_test_code_and_tests_see_main() {
    let fixture = r#"
//- /app/main/x/Clock.kt
package x
class Clock
//- /app/test/x/FakeClock.kt set=test
package x
class FakeClock
val clock: Clock$0? = null
//- /app/main/x/Use.kt
package x
val fake: FakeClock? = null
"#;
    check_type(fixture, "Clock", expect!["/app/main/x/Clock.kt:Clock"]);
    let main_fixture = Fixture::parse(fixture);
    let db = &main_fixture.database;
    let use_file = db
        .source_file(main_fixture.file("/app/main/x/Use.kt"))
        .unwrap();
    let resolution = resolve_type_path(db, use_file, &Path::parse("FakeClock"), 30);
    assert_eq!(resolution, Resolution::Unresolved);
}

#[test]
fn private_and_internal_declarations_stay_where_they_belong() {
    let fixture = r#"
//- /lib/x/Hidden.kt module=:lib
package x
private class Secret
internal class Local
//- /lib/x/Peer.kt module=:lib
package x
val local: Local$0? = null
//- /app/x/Use.kt module=:app deps=:lib
package x
val secret: Secret? = null
val local: Local? = null
"#;
    check_type(fixture, "Local", expect!["/lib/x/Hidden.kt:Local"]);
    let parsed = Fixture::parse(fixture);
    let db = &parsed.database;
    let peer = db.source_file(parsed.file("/lib/x/Peer.kt")).unwrap();
    let user = db.source_file(parsed.file("/app/x/Use.kt")).unwrap();
    assert_eq!(
        resolve_type_path(db, peer, &Path::parse("Secret"), 20),
        Resolution::Unresolved
    );
    assert_eq!(
        resolve_type_path(db, user, &Path::parse("Local"), 40),
        Resolution::Unresolved
    );
}

#[test]
fn kotlin_sees_java_classes_and_imports_name_functions_too() {
    let fixture = r#"
//- /app/x/Gateway.java
package x;
public class Gateway { public static class Request {} }
//- /app/y/Util.kt
package y
fun helper() {}
//- /app/z/Use.kt
package z
import x.Gateway
import x.Gateway.Request
import y.helper
val request: Request$0? = null
"#;
    check_type(fixture, "Request", expect!["/app/x/Gateway.java:Request"]);
    check_type(fixture, "Gateway", expect!["/app/x/Gateway.java:Gateway"]);
    let parsed = Fixture::parse(fixture);
    let db = &parsed.database;
    let user = db.source_file(parsed.file("/app/z/Use.kt")).unwrap();
    let helper = resolve_import_path(db, user, &Path::parse("y.helper"));
    expect!["/app/y/Util.kt:helper"].assert_eq(&describe(&parsed, &helper));
}

#[test]
fn kotlin_default_imports_outrank_the_platform_ones() {
    let fixture = r#"
//- /lib/kotlin/String.kt
package kotlin
class String
class Exception
//- /lib/java/lang/String.java
package java.lang;
public final class String {}
//- /lib/java/lang/Thread.java
package java.lang;
public class Thread {}
//- /app/x/Use.kt
package x
val name: String$0? = null
val thread: Thread? = null
"#;
    check_type(fixture, "String", expect!["/lib/kotlin/String.kt:String"]);
    check_type(
        fixture,
        "Thread",
        expect!["/lib/java/lang/Thread.java:Thread"],
    );
}

/// The newest cached compiled JAR of `group:artifact` whose sources JAR is
/// cached too (Gradle keeps each file under its own hash directory), with
/// that sources JAR.
fn cached_jar_with_sources(
    group: &str,
    artifact: &str,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let root = std::path::Path::new(&home)
        .join(".gradle/caches/modules-2/files-2.1")
        .join(group)
        .join(artifact);
    let mut versions: Vec<std::path::PathBuf> = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .map(|version| version.path())
        .collect();
    versions.sort();
    versions.into_iter().rev().find_map(|version| {
        let number = version.file_name()?.to_string_lossy().into_owned();
        let in_version = |file: &str| {
            std::fs::read_dir(&version)
                .into_iter()
                .flatten()
                .flatten()
                .map(|hash| hash.path().join(file))
                .find(|candidate| candidate.is_file())
        };
        let jar = in_version(&format!("{artifact}-{number}.jar"))?;
        let sources = in_version(&format!("{artifact}-{number}-sources.jar"))?;
        Some((jar, sources))
    })
}

/// The newest cached compiled JAR of `group:artifact` in the Gradle cache.
fn cached_jar(group: &str, artifact: &str) -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let root = std::path::Path::new(&home)
        .join(".gradle/caches/modules-2/files-2.1")
        .join(group)
        .join(artifact);
    let mut jars: Vec<std::path::PathBuf> = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .flat_map(|version| {
            std::fs::read_dir(version.path())
                .into_iter()
                .flatten()
                .flatten()
        })
        .flat_map(|hash| {
            std::fs::read_dir(hash.path())
                .into_iter()
                .flatten()
                .flatten()
        })
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            name.ends_with(".jar")
                && !name.ends_with("-sources.jar")
                && !name.ends_with("-javadoc.jar")
        })
        .collect();
    jars.sort();
    jars.pop()
}

#[test]
fn library_types_resolve_through_the_classpath_and_a_workspace_class_wins() {
    let Some(jar) = cached_jar("org.jetbrains.kotlin", "kotlin-stdlib") else {
        eprintln!("skipped: no kotlin-stdlib in the Gradle cache");
        return;
    };
    let mut parsed = Fixture::parse(
        r#"
//- /app/x/Pair.kt
package x
class Pair
val text: String? = null
val list: MutableList<Int>? = null
val array: ArrayList<Int>? = null
val pair: Pair? = null
val entry: Map.Entry<String, Int>? = null
"#,
    );
    let source = base_db::LibrarySource {
        archive: jar,
        kind: base_db::ArchiveKind::Jar,
        sources: None,
    };
    let indexed = crate::library::index_library(&source).expect("kotlin-stdlib indexes");
    parsed
        .database
        .set_libraries(vec![(source, indexed)], vec![vec![0]], None);
    let db = &parsed.database;
    let file = db.all_files()[0];
    let resolve =
        |path: &str| describe(&parsed, &resolve_type_path(db, file, &Path::parse(path), 0));
    assert_eq!(resolve("String"), "library kotlin:String");
    assert_eq!(
        resolve("MutableList"),
        "library kotlin.collections:MutableList"
    );
    assert_eq!(resolve("ArrayList"), "library kotlin.collections:ArrayList");
    assert_eq!(resolve("Map.Entry"), "library kotlin.collections:Entry");
    // `kotlin.Pair` is a default import, but the file's own package wins.
    assert_eq!(resolve("Pair"), "/app/x/Pair.kt:Pair");
}

#[test]
fn a_library_file_shown_is_read_again_from_its_archive_by_its_entry() {
    let Some((jar, sources)) = cached_jar_with_sources("org.jetbrains.kotlin", "kotlin-stdlib")
    else {
        eprintln!("skipped: no kotlin-stdlib with its sources JAR in the Gradle cache");
        return;
    };
    // With its sources, and without them (its declarations rendered).
    for sources in [Some(sources), None] {
        let mut parsed = Fixture::parse("//- /app/x/Use.kt\npackage x\n");
        let source = base_db::LibrarySource {
            archive: jar.clone(),
            kind: base_db::ArchiveKind::Jar,
            sources: sources.clone(),
        };
        let indexed = crate::library::index_library(&source).expect("kotlin-stdlib indexes");
        parsed
            .database
            .set_libraries(vec![(source, indexed)], vec![vec![0]], None);
        let db = &parsed.database;
        let file = db.all_files()[0];
        let archives = crate::library::library_archives(db);
        let expected: Vec<std::path::PathBuf> = std::iter::once(jar.clone())
            .chain(sources.clone())
            .collect();
        assert_eq!(archives, expected);
        let array_deque = crate::def_map::visible_top_level(
            db,
            file,
            &Path::parse("kotlin.collections"),
            intern::Name::new("ArrayDeque"),
        )[0];
        let shown = crate::library::library_declaration_source(db, array_deque)
            .expect("ArrayDeque is shown");
        let rendered = shown.entry.starts_with("decompiled/");
        assert_eq!(rendered, sources.is_none(), "{}", shown.entry);
        let read_again = crate::library::library_entry_text(db, &shown.archive, &shown.entry);
        assert_eq!(read_again, Some(shown.text.clone()), "{}", shown.entry);
        let elsewhere = crate::library::library_entry_text(db, &shown.archive, "kotlin/Nowhere.kt");
        assert_eq!(elsewhere, None);
    }
}

#[test]
fn library_sources_are_found_in_archives_laid_out_by_source_set() {
    let Some((jar, sources)) = cached_jar_with_sources("org.jetbrains.kotlin", "kotlin-stdlib")
    else {
        eprintln!("skipped: no kotlin-stdlib with its sources JAR in the Gradle cache");
        return;
    };
    let mut parsed = Fixture::parse("//- /app/x/Use.kt\npackage x\n");
    let source = base_db::LibrarySource {
        archive: jar,
        kind: base_db::ArchiveKind::Jar,
        sources: Some(sources),
    };
    let indexed = crate::library::index_library(&source).expect("kotlin-stdlib indexes");
    parsed
        .database
        .set_libraries(vec![(source, indexed)], vec![vec![0]], None);
    let db = &parsed.database;
    let file = db.all_files()[0];
    let declaration = |package: &str, name: &str| {
        crate::def_map::visible_top_level(db, file, &Path::parse(package), intern::Name::new(name))
            .into_iter()
            .next()
            .unwrap_or_else(|| panic!("{package}.{name} is declared"))
    };
    // The generated `_Arrays.kt`, `_Collections.kt`, … live under
    // `commonMain/generated/`, not `kotlin/collections/`.
    let map_not_null = crate::library::library_declaration_source(
        db,
        declaration("kotlin.collections", "mapNotNull"),
    )
    .expect("mapNotNull's source is found");
    assert!(
        map_not_null.entry.contains("generated/_"),
        "{}",
        map_not_null.entry
    );
    let text = &map_not_null.text
        [map_not_null.name_range.start as usize..map_not_null.name_range.end as usize];
    assert_eq!(text, "mapNotNull");
    // The built-in classes: declared in files named otherwise, some outside
    // their package's directory (a JVM `actual` first, where there is one).
    for (package, name, file) in [
        ("kotlin.collections", "List", "/kotlin/Collections.kt"),
        ("kotlin.collections", "Map", "/kotlin/Collections.kt"),
        ("kotlin", "Int", "/kotlin/Primitives.kt"),
        ("kotlin", "String", "/kotlin/String.kt"),
    ] {
        let found = crate::library::library_declaration_source(db, declaration(package, name))
            .unwrap_or_else(|| panic!("{package}.{name}'s source is found"));
        assert!(
            found.entry.ends_with(file),
            "{package}.{name}: {}",
            found.entry
        );
        let text = &found.text[found.name_range.start as usize..found.name_range.end as usize];
        assert_eq!(text, name);
    }
}

#[test]
fn edits_that_leave_declarations_alone_recompute_nothing_built_on_them() {
    let mut fixture = Fixture::parse(
        r#"
//- /app/x/A.kt
package x
fun first() = 1
class Later { fun inside() {} }
//- /app/x/B.kt
package x
class Other
"#,
    );
    let later_id = |fixture: &Fixture| {
        let db = &fixture.database;
        let file = db.source_file(fixture.file("/app/x/A.kt")).unwrap();
        let tree = file_item_tree(db, file);
        tree.indexed_items()
            .find(|(_, item)| item.name.as_str() == "Later")
            .map(|(id, _)| id)
            .unwrap()
    };
    let def_map = |fixture: &Fixture| {
        let db = &fixture.database;
        let file = db.source_file(fixture.file("/app/x/A.kt")).unwrap();
        let set = file.source_set(db).unwrap();
        let source_set = db.workspace().source_sets(db)[set.0 as usize];
        crate::source_set_def_map(db, source_set)
    };
    let before = def_map(&fixture);
    let later_before = later_id(&fixture);

    // A reload with the same model keeps every source set's input.
    let model = fixture
        .database
        .workspace()
        .model(&fixture.database)
        .clone();
    fixture.database.set_project_model(model);
    assert!(std::sync::Arc::ptr_eq(&before, &def_map(&fixture)));

    // A body edit that also moves every declaration below it.
    fixture.edit(
        "/app/x/A.kt",
        "package x\n\n\nfun first() = 2 + 40\nclass Later { fun inside() { val moved = 1 } }\n",
    );
    assert!(
        std::sync::Arc::ptr_eq(&before, &def_map(&fixture)),
        "the definition map is reused, not recomputed"
    );
    assert_eq!(later_id(&fixture), later_before);

    // A new declaration above: the map changes, `Later` keeps its id.
    fixture.edit(
        "/app/x/A.kt",
        "package x\nfun added() {}\nfun first() = 1\nclass Later { fun inside() {} }\n",
    );
    assert!(!std::sync::Arc::ptr_eq(&before, &def_map(&fixture)));
    assert_eq!(later_id(&fixture), later_before);
}

#[test]
fn overloads_and_same_named_members_get_distinct_ids() {
    let fixture = Fixture::parse(
        r#"
//- /app/x/A.kt
package x
fun pay(amount: Int) {}
fun pay(amount: Long) {}
class Pay { fun pay() {} }
"#,
    );
    let db = &fixture.database;
    let file = db.source_file(fixture.file("/app/x/A.kt")).unwrap();
    let tree = file_item_tree(db, file);
    let mut ids: Vec<crate::ItemId> = tree.indexed_items().map(|(id, _)| id).collect();
    let count = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), count);
}

#[test]
fn equal_types_written_anywhere_are_one_shared_value() {
    let fixture = Fixture::parse(
        r#"
//- /app/x/A.kt
package x
fun first(): Map<String, List<Int>>? = null
//- /app/x/C.kt
package x
fun third(): Map<String, List<Int>>? = null
fun fourth(): Map<String, List<Long>>? = null
"#,
    );
    let db = &fixture.database;
    let return_types: Vec<intern::Interned<crate::item_tree::TypeRef>> =
        ["/app/x/A.kt", "/app/x/C.kt"]
            .iter()
            .flat_map(|path| {
                let file = db.source_file(fixture.file(path)).unwrap();
                let tree = file_item_tree(db, file);
                tree.indexed_items()
                    .filter_map(|(_, item)| match &item.signature {
                        crate::item_tree::Signature::Function { return_type, .. } => *return_type,
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
    let [first, third, fourth] = return_types[..] else {
        panic!("three functions, got {return_types:?}");
    };
    assert!(
        std::ptr::eq(&*first, &*third),
        "one value for equal types in two files"
    );
    assert!(!std::ptr::eq(&*first, &*fourth), "unequal types stay apart");
}

#[test]
fn a_tree_read_back_from_its_bytes_is_the_same_tree() {
    use crate::item_tree::ItemTree;

    let fixture = Fixture::parse(
        r#"
//- /src/Api.kt
package app
import kotlin.contracts.contract
@RequiresOptIn(message = "Still changing") annotation class Beta
@Beta class Holder<T : Comparable<T>>(@Deprecated("Use size") val count: Int) : Base(), Runnable {
    @Deprecated("Use b", ReplaceWith("b()")) fun a(vararg names: String, block: suspend Holder<T>.(Int) -> Map<String, List<T>>?) {}
    companion object { const val LIMIT = 1 }
    override fun run() {}
}
fun requireName(name: String?): String {
    contract { returns() implies (name != null) }
    return name!!
}
//- /src/Base.java
package app;
public abstract class Base { protected static int[] values(String... names) { return null; } }
"#,
    );
    let db = &fixture.database;
    let mut contracts = 0;
    for file in db.all_files() {
        let tree = file_item_tree(db, file);
        contracts += tree
            .indexed_items()
            .filter(|(id, _)| tree.contract(*id).is_some())
            .count();
        let bytes = tree.to_bytes().unwrap();
        let read = ItemTree::from_bytes(&bytes).unwrap();
        assert_eq!(read, *tree);
        assert_eq!(read.pretty(), tree.pretty());
        assert!(ItemTree::from_bytes(&bytes[..bytes.len() / 2]).is_none());
    }
    assert_eq!(contracts, 1, "a contract went through too");
}

#[test]
fn a_library_package_is_read_from_the_store_while_its_archive_is_as_it_was() {
    use std::sync::Arc;

    use base_db::{ArchiveKind, ArchiveStamp, Library, LibraryPackage, LibrarySource};

    use crate::library::library_package_tree;
    use crate::library_tree_store::KeptTree;

    let fixture = Fixture::parse(
        r#"
//- /src/Client.kt
package app
class Client { fun connect(timeout: Int): Boolean = true }
"#,
    );
    let kept = (*file_item_tree(&fixture.database, fixture.database.all_files()[0])).clone();
    let store = std::env::temp_dir().join(format!("kotlin-analyzer-trees-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    // The archive isn't there: what is read comes from the store.
    let source = LibrarySource {
        archive: std::path::PathBuf::from("/nowhere/client.jar"),
        kind: ArchiveKind::Jar,
        sources: None,
    };
    let stamp = ArchiveStamp {
        modified: None,
        length: 7,
    };
    KeptTree::new(&store, &source, stamp, &Path::parse("app")).write(&kept);

    let mut db = base_db::RootDatabase::default();
    db.set_library_tree_store(Some(store.clone()));
    let package_of = |db: &base_db::RootDatabase, stamp: ArchiveStamp| {
        let library = Library::new(db, Arc::new(source.clone()), Arc::default(), stamp);
        LibraryPackage::new(
            db,
            library,
            Path::parse("app"),
            Arc::new([]),
            Arc::new([]),
            None,
        )
    };
    let as_kept = package_of(&db, stamp);
    assert_eq!(*library_package_tree(&db, as_kept), kept);
    // Rewritten since (another length): not what was kept.
    let rewritten = package_of(&db, ArchiveStamp { length: 8, ..stamp });
    assert!(library_package_tree(&db, rewritten).is_empty());
    // No store: the archive alone.
    db.set_library_tree_store(None);
    assert!(library_package_tree(&db, as_kept).is_empty());
    let _ = std::fs::remove_dir_all(&store);
}

#[test]
fn which_files_can_name_a_declaration() {
    let fixture = Fixture::parse(
        r#"
//- /lib/x/Hidden.kt module=:lib
package x
private class Secret
internal class Local
class Open
//- /lib/x/Peer.kt module=:lib
package x
//- /app/x/Use.kt module=:app deps=:lib
package x
//- /other/x/Far.kt module=:other
package x
"#,
    );
    let db = &fixture.database;
    let file = |path: &str| db.source_file(fixture.file(path)).unwrap();
    let hidden = file("/lib/x/Hidden.kt");
    let declared = |name: &str| {
        let tree = file_item_tree(db, hidden);
        let (id, _) = tree
            .indexed_items()
            .find(|(_, item)| item.name.as_str() == name)
            .unwrap();
        crate::ItemLocation::in_file(hidden, id)
    };
    let sees = |path: &str, name: &str| crate::def_map::sees(db, file(path), declared(name));
    assert!(sees("/lib/x/Hidden.kt", "Secret"));
    assert!(!sees("/lib/x/Peer.kt", "Secret"));
    assert!(sees("/lib/x/Peer.kt", "Local"));
    assert!(!sees("/app/x/Use.kt", "Local"));
    assert!(sees("/app/x/Use.kt", "Open"));
    assert!(
        !sees("/other/x/Far.kt", "Open"),
        "a module that doesn't depend on it"
    );
}

#[test]
fn a_release_missing_from_ct_sym_falls_back_to_the_newest_one_before_it() {
    use crate::library::newest_release_at_most;
    // JDK 21's ct.sym: releases 8 to 20 (`K`) in full, 21 (`L`) in two
    // entries — the current API is in the runtime image.
    let mut jdk_21 = vec!["META-INF", "META-INF"];
    // Each class covers every release, in one entry or several.
    jdk_21.extend(["8", "9A", "BCDEFGHIJK"].repeat(10));
    jdk_21.extend(["89ABCDEFGHIJK"].repeat(10));
    jdk_21.extend(["KL", "L"]);
    let newest = |requested| newest_release_at_most(jdk_21.iter().copied(), requested);
    assert_eq!(newest('L'), Some('K'));
    assert_eq!(newest('B'), Some('B'));
    assert_eq!(newest('9'), Some('9'));
    // META-INF's letters aren't releases: nothing for Java 7.
    assert_eq!(newest('7'), None);
    // A ct.sym that has its own release in full keeps it.
    let jdk_25 = ["BCDEFGHIJKLMNOP", "P"];
    assert_eq!(newest_release_at_most(jdk_25.into_iter(), 'P'), Some('P'));
}

#[test]
fn only_jvm_source_sets_see_the_jdk() {
    let mut parsed = Fixture::parse(
        r#"
//- /shared/jvm/x/Jvm.kt module=:shared set=jvmMain
package x
//- /shared/js/x/Js.kt module=:shared set=jsMain
package x
"#,
    );
    let jdk = base_db::LibrarySource {
        archive: std::path::PathBuf::from("/jdk/lib/ct.sym"),
        kind: base_db::ArchiveKind::JdkSymbols {
            release: 'L',
            known: base_db::JdkRelease::Declared,
        },
        sources: None,
    };
    let indexed = base_db::IndexedLibrary {
        packages: vec![base_db::IndexedPackage {
            package: Path::parse("java.lang"),
            names: vec![intern::Name::new("Object")],
            entries: Vec::new(),
            module: None,
        }],
        stamp: base_db::ArchiveStamp::default(),
    };
    parsed
        .database
        .set_libraries(vec![(jdk, indexed)], vec![Vec::new(), Vec::new()], Some(0));
    let db = &parsed.database;
    let jvm = db.source_file(parsed.file("/shared/jvm/x/Jvm.kt")).unwrap();
    let js = db.source_file(parsed.file("/shared/js/x/Js.kt")).unwrap();
    let java_lang = Path::parse("java.lang");
    assert!(crate::def_map::package_exists(db, jvm, &java_lang));
    assert!(!crate::def_map::package_exists(db, js, &java_lang));
}

#[test]
fn a_packages_names_come_in_spelling_order_whatever_was_interned_first() {
    // Interned in the reverse of their spelling order (unique names, so no
    // other test interned them before).
    let later = format!("ZzzOrderCheck{}", std::process::id());
    let earlier = format!("AaaOrderCheck{}", std::process::id());
    intern::Name::new(&later);
    intern::Name::new(&earlier);
    let fixture = Fixture::parse(&format!(
        "//- /app/order/Names.kt\npackage order\nclass {later}\nclass {earlier}\n"
    ));
    let db = &fixture.database;
    let file = db.source_file(fixture.file("/app/order/Names.kt")).unwrap();
    let names: Vec<String> = crate::def_map::package_names(db, file, &Path::parse("order"))
        .iter()
        .map(|name| name.to_string())
        .collect();
    assert_eq!(names, [earlier, later]);
}

#[test]
fn a_library_without_sources_opens_as_its_declarations_rendered() {
    let Some((stdlib, _)) = cached_jar_with_sources("org.jetbrains.kotlin", "kotlin-stdlib") else {
        eprintln!("skipped: no kotlin-stdlib in the Gradle cache");
        return;
    };
    let Some((slf4j, slf4j_sources)) = cached_jar_with_sources("org.slf4j", "slf4j-api") else {
        eprintln!("skipped: no slf4j-api in the Gradle cache");
        return;
    };
    let mut parsed = Fixture::parse("//- /app/x/Use.kt\npackage x\n");
    let library = |archive: std::path::PathBuf, sources: Option<std::path::PathBuf>| {
        let source = base_db::LibrarySource {
            archive,
            kind: base_db::ArchiveKind::Jar,
            sources,
        };
        let indexed = crate::library::index_library(&source).expect("indexes");
        (source, indexed)
    };
    // slf4j without its sources; the standard library with a sources JAR
    // that isn't its own — slf4j's, which declares nothing of it.
    parsed.database.set_libraries(
        vec![library(stdlib, Some(slf4j_sources)), library(slf4j, None)],
        vec![vec![0, 1]],
        None,
    );
    let db = &parsed.database;
    let file = db.all_files()[0];
    let source_of = |package: &str, name: &str| {
        let declaration = crate::def_map::visible_top_level(
            db,
            file,
            &Path::parse(package),
            intern::Name::new(name),
        )
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("{package}.{name} is declared"));
        let found = crate::library::library_declaration_source(db, declaration)
            .unwrap_or_else(|| panic!("{package}.{name} has a text"));
        let named = &found.text[found.name_range.start as usize..found.name_range.end as usize];
        assert_eq!(named, name, "where the cursor lands");
        found
    };

    // Kotlin, from `@Metadata`: the source file's declarations together.
    let pair = source_of("kotlin", "Pair");
    assert_eq!(pair.entry, "decompiled/kotlin/Tuples.kt");
    assert!(matches!(
        &pair.origin,
        crate::library::SourceOrigin::Decompiled(crate::decompiled::MissingSources::NotInArchive { archive_name })
            if archive_name.starts_with("slf4j-api")
    ));
    for expected in [
        "// Decompiled by kotlin-analyzer from kotlin-stdlib-",
        "its sources (slf4j-api-",
        "under the library's own license",
        "package kotlin\n",
        "import java.io.Serializable\n",
        "// bodies are shown as Java, decompiled, in comments where they can be,\n// and parameters with defaults marked /* = … */.\n",
        "data class Pair<out A, out B> : Serializable {\n    constructor(first: A, second: B) {\n        // Decompiled to Java:\n        // this.first = first;\n        // this.second = second;\n    }\n\n    val first: A\n",
        "    fun copy(first: A /* = … */, second: B /* = … */): Pair<A, B> {\n        // Decompiled to Java:\n        // return new Pair(first, second);\n    }\n",
        // An extension's receiver is its method's first parameter.
        "infix fun <A, B> A.to(that: B): Pair<A, B> {\n    // Decompiled to Java:\n    // return new Pair($this$to, that);\n}\n",
    ] {
        assert!(
            pair.text.contains(expected),
            "{expected:?} in\n{}",
            pair.text
        );
    }
    // A top-level function lands in its file's text too.
    assert_eq!(
        source_of("kotlin", "to").entry,
        "decompiled/kotlin/Tuples.kt"
    );

    // Java, from the class file.
    let logger = source_of("org.slf4j", "Logger");
    assert_eq!(logger.entry, "decompiled/org/slf4j/Logger.java");
    assert!(matches!(
        logger.origin,
        crate::library::SourceOrigin::Decompiled(crate::decompiled::MissingSources::NoArchive)
    ));
    for expected in [
        "it comes without a sources jar.\n// The declarations are shown as the class files record them;\n// bodies are decompiled where they can be, others left out.\n",
        "package org.slf4j;\n",
        "import org.slf4j.event.Level;\n",
        "public interface Logger {\n",
        "    void info(String p0);\n",
        "    default LoggingEventBuilder atLevel(Level level) {\n        if (this.isEnabledForLevel(level)) {\n",
        "    void info(String p0, Object... p1);\n",
    ] {
        assert!(
            logger.text.contains(expected),
            "{expected:?} in\n{}",
            logger.text
        );
    }
    let level = source_of("org.slf4j.event", "Level");
    assert!(
        level
            .text
            .contains("public enum Level {\n    ERROR, WARN, INFO, DEBUG, TRACE;\n"),
        "{}",
        level.text
    );
    // Bodies decompiled, their parameters named as they name them.
    let factory = source_of("org.slf4j", "LoggerFactory");
    for expected in [
        "    public static Logger getLogger(String name) {\n        ILoggerFactory iLoggerFactory = LoggerFactory.getILoggerFactory();\n        return iLoggerFactory.getLogger(name);\n    }\n",
        "    public static Logger getLogger(Class<?> clazz) {\n        Logger logger = LoggerFactory.getLogger(clazz.getName());\n",
    ] {
        assert!(
            factory.text.contains(expected),
            "{expected:?} in\n{}",
            factory.text
        );
    }
}

/// A Java class whose methods all run straight through: each decompiled.
const STRAIGHT_JAVA: &str = r#"package demo;

public class Account {
    public final String owner;
    public long balance;
    public static int created;
    public static String prefix;

    static {
        prefix = "ACC-";
        created = 0;
    }

    public Account(String owner, long balance) {
        this.owner = owner;
        this.balance = balance;
        created = created + 1;
    }

    public Account(String owner) {
        this(owner, 100L);
    }

    public String getOwner() { return owner; }
    public String describe() { return prefix + owner + ": " + balance; }
    public String labelled(int count) { return "count " + count + " of " + owner; }
    public long doubled() { return balance * 2; }
    public void deposit(long amount) { balance = balance + amount; }
    public static Account open(String owner) {
        Account account = new Account(owner);
        account.deposit(5);
        return account;
    }
    public int mixed(int a, int b) {
        int sum = a + b;
        sum += 3;
        return (sum << 2) ^ (a % 3) - -b;
    }
    public double ratio(int a, double b) { return a / b; }
    public boolean isRich() { return true; }
    public char initial() { return 'A'; }
    public float fraction() { return 0.25F; }
    public String text() { return "quote\" tab\t newline\n unicode é \\ end"; }
    public int length(int[] values) { return values.length; }
    public int first(int[] values) { return values[0]; }
    public void setFirst(int[] values, int value) { values[0] = value; }
    public int narrow(long value) { return (int) value; }
    public boolean isString(Object value) { return value instanceof String; }
    public Class<?> type() { return String.class; }
    public String built(int a) {
        StringBuilder builder = new StringBuilder();
        builder.append(a);
        return builder.toString();
    }
    public void fail(String message) { throw new IllegalStateException(message); }
    public long negate(long value) { return -value; }
    public int[] array(int size) { return new int[size]; }
    public long widened(int value) { return value; }
}
"#;

/// A Java class whose methods branch and loop.
const BRANCHING_JAVA: &str = r#"package demo;

import java.util.List;

public class Flow {
    public static String sign(int value) {
        if (value > 0) {
            return "positive";
        } else if (value < 0) {
            return "negative";
        } else {
            return "zero";
        }
    }

    public static int clamp(int value, int low, int high) {
        return value < low ? low : value > high ? high : value;
    }

    public static boolean between(int value, int low, int high) {
        return value >= low && value <= high;
    }

    public static boolean outside(int value, int low, int high) {
        return value < low || value > high;
    }

    public static String describe(String text) {
        String shown = text == null || text.isEmpty() ? "empty" : text;
        if (text != null && text.length() > 3 && !text.startsWith("x")) {
            shown = shown + "!";
        }
        return shown;
    }

    public static int sumTo(int limit) {
        int sum = 0;
        for (int index = 0; index < limit; index++) {
            if (index % 3 == 0) {
                continue;
            }
            if (sum > 100) {
                break;
            }
            sum += index;
        }
        return sum;
    }

    public static int digits(long value) {
        int count = 0;
        do {
            value = value / 10;
            count++;
        } while (value != 0);
        return count;
    }

    public static int firstPair(int[][] grid, int wanted) {
        int found = -1;
        outer:
        for (int row = 0; row < grid.length; row++) {
            for (int column = 0; column < grid[row].length; column++) {
                if (grid[row][column] == wanted) {
                    found = row * 100 + column;
                    break outer;
                }
            }
        }
        return found;
    }

    public static String day(int number) {
        String name;
        switch (number) {
            case 1:
                name = "monday";
                break;
            case 2:
            case 3:
                name = "midweek";
                break;
            case 7:
                return "sunday";
            default:
                name = "other";
        }
        return name;
    }

    public static int fallThrough(int number) {
        int total = 0;
        switch (number) {
            case 1:
                total += 1;
            case 2:
                total += 10;
                break;
            case 100:
                total = 100;
                break;
        }
        return total;
    }

    public static int score(String word) {
        switch (word) {
            case "one":
                return 1;
            case "two":
                return 2;
            default:
                return word.length();
        }
    }

    public static String compare(double left, double right) {
        if (left < right) {
            return "less";
        }
        if (left >= right) {
            return "not less";
        }
        return "unordered";
    }

    public static boolean bigger(long left, long right) {
        return left > right;
    }

    public static int total(int[] values) {
        int sum = 0;
        for (int value : values) {
            sum += value;
        }
        return sum;
    }

    public static int longest(List<String> words) {
        int best = 0;
        for (String word : words) {
            if (word.length() > best) {
                best = word.length();
            }
        }
        return best;
    }

    public static String parity(int value) {
        String result;
        if ((value & 1) == 0) {
            result = "even";
        } else {
            result = "odd";
        }
        return result;
    }

    public static int countDown(int from) {
        int steps = 0;
        while (from > 0) {
            from -= from > 10 ? 3 : 1;
            steps++;
        }
        return steps;
    }

    public static boolean flag(boolean first, boolean second) {
        boolean both = first && second;
        boolean either = first | second;
        return both ^ either;
    }

    public static int[] squares() {
        return new int[] { 1, 4, 9 };
    }

    public static int[] sparse() {
        return new int[] { 0, 5, 0 };
    }

    public static String[] names() {
        return new String[] { "a", null, "c" };
    }

    public static char[] letters() {
        return new char[] { 'x', 'y' };
    }

    public static boolean[] flags() {
        return new boolean[] { true, false, true };
    }

    public static int takeNext(int[] values, int start) {
        int index = start;
        int first = values[index++];
        return first * 10 + index;
    }
}
"#;

/// A Java class of lambdas and method references.
const FUNCTIONAL_JAVA: &str = r#"package demo;

import java.util.ArrayList;
import java.util.List;
import java.util.function.BiFunction;
import java.util.function.Function;
import java.util.function.Predicate;
import java.util.function.Supplier;

public class Functions {
    public int base;

    public Functions(int base) {
        this.base = base;
    }

    public static Function<Integer, Integer> adder(int amount) {
        return value -> value + amount;
    }

    public Supplier<Integer> doubledBase() {
        return () -> base * 2;
    }

    public static List<String> upper(List<String> words) {
        List<String> result = new ArrayList<>();
        words.forEach(word -> result.add(word.toUpperCase()));
        return result;
    }

    public static Function<String, Integer> length() {
        return String::length;
    }

    public static Supplier<List<String>> listMaker() {
        return ArrayList::new;
    }

    public static BiFunction<Integer, Integer, Integer> larger() {
        return Math::max;
    }

    public Function<Integer, Integer> plusBase() {
        return this::plus;
    }

    public int plus(int value) {
        return value + base;
    }

    public static Predicate<String> startsWith(String prefix) {
        return text -> {
            if (text == null) {
                return false;
            }
            return text.startsWith(prefix);
        };
    }

    public static Function<Integer, Function<Integer, Integer>> curried() {
        return first -> second -> first * second;
    }

    public static Runnable counter(int[] box) {
        return () -> {
            box[0] = box[0] + 1;
        };
    }
}
"#;

/// A Java class that catches.
const CATCHING_JAVA: &str = r#"package demo;

public class Catching {
    public static int parse(String text) {
        try {
            return Integer.parseInt(text);
        } catch (NumberFormatException failure) {
            return -1;
        }
    }

    public static String classify(Object value) {
        String result;
        try {
            String text = (String) value;
            result = "text " + text.length();
        } catch (ClassCastException wrongType) {
            result = "not text";
        } catch (NullPointerException missing) {
            result = "missing";
        }
        return result;
    }

    public static int either(int[] values, int index) {
        try {
            return values[index] / values[0];
        } catch (ArithmeticException | ArrayIndexOutOfBoundsException failure) {
            return failure instanceof ArithmeticException ? -2 : -3;
        }
    }

    public static int sumParsed(String[] texts) {
        int sum = 0;
        for (String text : texts) {
            try {
                sum += Integer.parseInt(text);
            } catch (NumberFormatException ignored) {
                sum += 100;
            }
        }
        return sum;
    }

    public static String rethrow(String text) {
        try {
            return text.trim();
        } catch (NullPointerException failure) {
            throw new IllegalArgumentException("no text", failure);
        }
    }

    public static int nested(String first, String second) {
        int result = 0;
        try {
            result = Integer.parseInt(first);
            try {
                result += Integer.parseInt(second);
            } catch (NumberFormatException inner) {
                result += 1000;
            }
        } catch (NumberFormatException outer) {
            result = -1;
        }
        return result;
    }
}
"#;

/// A Java class of what javac compiles less directly: increments of
/// fields as values, `assert`, varargs, `switch` on an enum.
const EXTRAS_JAVA: &str = r#"package demo;

import java.util.Arrays;

public class Extras {
    public enum Mode { FAST, SAFE, LAZY }

    public int count;
    public static int created;

    public int nextCount() {
        return count++;
    }

    public int bumpCount() {
        return ++count;
    }

    public static int nextCreated() {
        return created++;
    }

    public static int checked(int value) {
        assert value >= 0 : "negative: " + value;
        return value * 2;
    }

    public static String joined(String separator, String... parts) {
        return String.join(separator, parts);
    }

    public static String described(int count) {
        return String.format("%d items, %s", count, "ok");
    }

    public static String listed() {
        return joined("-", "a", "b", "c") + Arrays.asList(1, 2, 3) + "[" + joined(",") + "]";
    }

    public static String mode(Mode mode) {
        switch (mode) {
            case FAST:
                return "fast";
            case SAFE:
                return "safe";
            default:
                return "other";
        }
    }
}
"#;

/// Calls every method of `Account`, printing what each gives.
const STRAIGHT_JAVA_DRIVER: &str = r#"import demo.Account;
import demo.Flow;
import demo.Functions;
import demo.Catching;
import demo.Extras;

public class Main {
    public static void main(String[] arguments) {
        Account account = new Account("ann", 10L);
        Account opened = Account.open("bob");
        System.out.println(account.getOwner() + "|" + account.describe() + "|" + account.labelled(3));
        System.out.println(account.doubled() + "|" + opened.balance + "|" + Account.created + "|" + Account.prefix);
        account.deposit(7);
        System.out.println(account.balance + "|" + account.mixed(7, 4) + "|" + account.ratio(1, 4.0));
        System.out.println(account.isRich() + "|" + account.initial() + "|" + account.fraction() + "|" + account.text());
        int[] values = account.array(3);
        account.setFirst(values, 9);
        System.out.println(account.length(values) + "|" + account.first(values) + "|" + account.narrow(1L << 33 | 5));
        System.out.println(account.isString("x") + "|" + account.isString(1) + "|" + account.type().getName() + "|" + account.built(42));
        System.out.println(account.negate(5) + "|" + account.widened(-3));
        for (int value : new int[] { -5, 0, 7, 15, 150 }) {
            System.out.println(Flow.sign(value) + "|" + Flow.clamp(value, 0, 10) + "|" + Flow.between(value, 0, 10) + "|"
                + Flow.outside(value, 0, 10) + "|" + Flow.sumTo(value) + "|" + Flow.digits(value) + "|" + Flow.day(value % 8) + "|"
                + Flow.fallThrough(value % 3) + "|" + Flow.parity(value) + "|" + Flow.countDown(value) + "|" + Flow.bigger(value, 7));
        }
        for (String text : new String[] { null, "", "ab", "xyzzy", "hello", "one", "two" }) {
            System.out.println(Flow.describe(text) + "|" + (text == null ? "-" : String.valueOf(Flow.score(text))));
        }
        System.out.println(Flow.compare(1, 2) + "|" + Flow.compare(2, 1) + "|" + Flow.compare(Double.NaN, 1));
        System.out.println(Flow.firstPair(new int[][] { { 1, 2 }, { 3, 4 } }, 4) + "|" + Flow.firstPair(new int[][] { { 1 } }, 9));
        System.out.println(Flow.total(new int[] { 1, 2, 3 }) + "|" + Flow.longest(java.util.Arrays.asList("a", "abc", "ab")));
        System.out.println(Flow.flag(true, true) + "|" + Flow.flag(true, false) + "|" + Flow.flag(false, false) + "|" + Flow.fallThrough(100));
        System.out.println(java.util.Arrays.toString(Flow.squares()) + java.util.Arrays.toString(Flow.sparse())
            + java.util.Arrays.toString(Flow.names()) + java.util.Arrays.toString(Flow.letters())
            + java.util.Arrays.toString(Flow.flags()) + "|" + Flow.takeNext(new int[] { 3, 4 }, 1));
        Functions functions = new Functions(5);
        System.out.println(Functions.adder(3).apply(4) + "|" + functions.doubledBase().get() + "|"
            + Functions.upper(java.util.Arrays.asList("a", "b")) + "|" + Functions.length().apply("four") + "|"
            + Functions.listMaker().get().size() + "|" + Functions.larger().apply(3, 9) + "|"
            + functions.plusBase().apply(1) + "|" + Functions.startsWith("ab").test("abc")
            + Functions.startsWith("ab").test(null) + "|" + Functions.curried().apply(6).apply(7));
        System.out.println(Catching.parse("12") + "|" + Catching.parse("x") + "|" + Catching.classify("abc") + "|"
            + Catching.classify(5) + "|" + Catching.classify(null) + "|" + Catching.either(new int[] { 2, 8 }, 1) + "|"
            + Catching.either(new int[] { 0, 8 }, 1) + "|" + Catching.either(new int[] { 2 }, 5) + "|"
            + Catching.sumParsed(new String[] { "1", "x", "2" }) + "|" + Catching.rethrow(" a ") + "|"
            + Catching.nested("1", "2") + "|" + Catching.nested("1", "y") + "|" + Catching.nested("z", "2"));
        try {
            Catching.rethrow(null);
        } catch (IllegalArgumentException failure) {
            System.out.println("rethrown " + failure.getMessage() + " " + failure.getCause().getClass().getSimpleName());
        }
        Extras extras = new Extras();
        System.out.println(extras.nextCount() + "|" + extras.nextCount() + "|" + extras.bumpCount() + "|" + extras.count + "|"
            + Extras.nextCreated() + Extras.nextCreated() + "|" + Extras.checked(4) + "|" + Extras.described(3) + "|"
            + Extras.listed() + "|" + Extras.mode(Extras.Mode.FAST) + Extras.mode(Extras.Mode.SAFE) + Extras.mode(Extras.Mode.LAZY));
        try {
            Extras.checked(-1);
        } catch (AssertionError failure) {
            System.out.println("asserted " + failure.getMessage());
        }
        int[] box = { 1 };
        Functions.counter(box).run();
        System.out.println(box[0]);
        try {
            account.fail("boom");
        } catch (IllegalStateException failure) {
            System.out.println("caught " + failure.getMessage());
        }
    }
}
"#;

/// Runs `command`, its standard output on success; `None` if it can't run.
fn run_tool(command: &mut std::process::Command) -> Option<String> {
    let output = command.output().ok()?;
    assert!(
        output.status.success(),
        "{command:?} failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[test]
fn a_kotlin_librarys_bodies_show_as_java_in_comments() {
    let Some((stdlib, _)) = cached_jar_with_sources("org.jetbrains.kotlin", "kotlin-stdlib") else {
        eprintln!("skipped: no kotlin-stdlib in the Gradle cache");
        return;
    };
    let mut parsed = Fixture::parse("//- /app/x/Use.kt\npackage x\n");
    let source = base_db::LibrarySource {
        archive: stdlib,
        kind: base_db::ArchiveKind::Jar,
        sources: None,
    };
    let indexed = crate::library::index_library(&source).expect("indexes");
    parsed
        .database
        .set_libraries(vec![(source, indexed)], vec![vec![0]], None);
    let db = &parsed.database;
    let file = db.all_files()[0];
    let text_of = |package: &str, name: &str| {
        let declaration = crate::def_map::visible_top_level(
            db,
            file,
            &Path::parse(package),
            intern::Name::new(name),
        )
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("{package}.{name} is declared"));
        crate::library::library_declaration_source(db, declaration)
            .unwrap_or_else(|| panic!("{package}.{name} has a text"))
            .text
    };
    // Where `expected` starts, the text from there, for a readable failure.
    let assert_has = |text: &str, expected: &str| {
        let first_line = expected.lines().next().unwrap_or(expected);
        let around = text.find(first_line).map_or("(not there)", |start| {
            &text[start.saturating_sub(300)..(start + 400).min(text.len())]
        });
        assert!(text.contains(expected), "{expected:?}, found:\n{around}");
    };

    // A multi-file facade's function: its code is in the facade's part
    // (`CollectionsKt__CollectionsKt`), not the facade, which only calls it.
    let collections = text_of("kotlin.collections", "emptyList");
    assert_has(
        &collections,
        "fun <T> emptyList(): List<T> {\n    // Decompiled to Java:\n    // return (List) EmptyList.INSTANCE;\n}\n",
    );

    // Overloads told apart by Kotlin's types as the JVM has them: `Int` an
    // `int`, `Long` a `long`.
    let ranges = text_of("kotlin.ranges", "coerceAtLeast");
    assert_has(
        &ranges,
        "fun Int.coerceAtLeast(minimumValue: Int): Int {\n    // Decompiled to Java:\n    // return $this$coerceAtLeast < minimumValue ? minimumValue : $this$coerceAtLeast;\n}\n",
    );
    assert_has(
        &ranges,
        "fun Long.coerceAtLeast(minimumValue: Long): Long {\n    // Decompiled to Java:\n    // return $this$coerceAtLeast < minimumValue ? minimumValue : $this$coerceAtLeast;\n}\n",
    );

    // A suspend function's method, a state machine taking a `Continuation`
    // more, is not its body: none shown.
    let continuation = text_of("kotlin.coroutines", "suspendCoroutine");
    assert_has(&continuation, "suspendCoroutine(");
    let suspend_line = continuation
        .lines()
        .find(|line| line.contains("fun <T> suspendCoroutine("))
        .expect("suspendCoroutine is rendered");
    assert!(
        suspend_line.ends_with("{ /* compiled code */ }"),
        "{suspend_line}"
    );
}

#[test]
fn decompiled_straight_bodies_compile_again_and_behave_the_same() {
    let root = std::env::temp_dir().join(format!("ka-decompiled-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for directory in [
        "src/demo",
        "classes",
        "main",
        "decompiled/demo",
        "decompiled-classes",
    ] {
        std::fs::create_dir_all(root.join(directory)).unwrap();
    }
    std::fs::write(root.join("src/demo/Account.java"), STRAIGHT_JAVA).unwrap();
    std::fs::write(root.join("src/demo/Flow.java"), BRANCHING_JAVA).unwrap();
    std::fs::write(root.join("src/demo/Functions.java"), FUNCTIONAL_JAVA).unwrap();
    std::fs::write(root.join("src/demo/Catching.java"), CATCHING_JAVA).unwrap();
    std::fs::write(root.join("src/demo/Extras.java"), EXTRAS_JAVA).unwrap();
    std::fs::write(root.join("Main.java"), STRAIGHT_JAVA_DRIVER).unwrap();
    let javac = |arguments: &[&std::ffi::OsStr]| {
        run_tool(std::process::Command::new("javac").args(arguments))
    };
    let path = |relative: &str| root.join(relative).into_os_string();
    let compiled = javac(&[
        "-g".as_ref(),
        "-d".as_ref(),
        &path("classes"),
        &path("src/demo/Account.java"),
        &path("src/demo/Flow.java"),
        &path("src/demo/Functions.java"),
        &path("src/demo/Catching.java"),
        &path("src/demo/Extras.java"),
    ]);
    if compiled.is_none() {
        eprintln!("skipped: no javac");
        return;
    }
    let Some(_) = run_tool(
        std::process::Command::new("jar")
            .arg("cf")
            .arg(root.join("account.jar"))
            .arg("-C")
            .arg(root.join("classes"))
            .arg("."),
    ) else {
        eprintln!("skipped: no jar");
        return;
    };
    // The class as a library without sources: its file, rendered.
    let mut parsed = Fixture::parse("//- /app/x/Use.kt\npackage x\n");
    let source = base_db::LibrarySource {
        archive: root.join("account.jar"),
        kind: base_db::ArchiveKind::Jar,
        sources: None,
    };
    let indexed = crate::library::index_library(&source).unwrap();
    parsed
        .database
        .set_libraries(vec![(source, indexed)], vec![vec![0]], None);
    let db = &parsed.database;
    let file = db.all_files()[0];
    let render = |name: &str| {
        let class = crate::def_map::visible_top_level(
            db,
            file,
            &Path::parse("demo"),
            intern::Name::new(name),
        )
        .into_iter()
        .next()
        .unwrap();
        crate::library::library_declaration_source(db, class).unwrap()
    };
    let rendered = render("Account");
    let flow = render("Flow");
    assert!(
        !flow.text.contains("compiled code"),
        "every body decompiled:\n{}",
        flow.text
    );
    std::fs::write(root.join("decompiled/demo/Flow.java"), flow.text.as_bytes()).unwrap();
    let functions = render("Functions");
    assert!(
        !functions.text.contains("compiled code"),
        "every body decompiled:\n{}",
        functions.text
    );
    std::fs::write(
        root.join("decompiled/demo/Functions.java"),
        functions.text.as_bytes(),
    )
    .unwrap();
    let catching = render("Catching");
    assert!(
        !catching.text.contains("compiled code"),
        "every body decompiled:\n{}",
        catching.text
    );
    std::fs::write(
        root.join("decompiled/demo/Catching.java"),
        catching.text.as_bytes(),
    )
    .unwrap();
    let extras = render("Extras");
    for expected in [
        "        return this.count++;\n",
        "        return ++this.count;\n",
        "        return Extras.created++;\n",
        "        assert value >= 0 : \"negative: \" + value;\n",
        "Extras.joined(\"-\", \"a\", \"b\", \"c\")",
        "Arrays.asList(1, 2, 3)",
        "Extras.joined(\",\")",
        "String.format(\"%d items, %s\", count, \"ok\")",
        "            case FAST:\n",
    ] {
        assert!(
            extras.text.contains(expected),
            "{expected:?} in\n{}",
            extras.text
        );
    }
    assert!(!extras.text.contains("compiled code"), "{}", extras.text);
    assert!(
        !extras.text.contains("$assertionsDisabled"),
        "{}",
        extras.text
    );
    std::fs::write(
        root.join("decompiled/demo/Extras.java"),
        extras.text.as_bytes(),
    )
    .unwrap();
    assert!(
        !rendered.text.contains("compiled code"),
        "every body decompiled:\n{}",
        rendered.text
    );
    for expected in [
        "        this(owner, 100L);\n",
        "        return \"\" + Account.prefix + this.owner + \": \" + this.balance;\n",
        "        sum += 3;\n",
        "        return sum << 2 ^ a % 3 - -b;\n",
        "        return true;\n",
        "        return 'A';\n",
        "    static {\n        Account.prefix = \"ACC-\";\n",
    ] {
        assert!(
            rendered.text.contains(expected),
            "{expected:?} in\n{}",
            rendered.text
        );
    }
    std::fs::write(
        root.join("decompiled/demo/Account.java"),
        rendered.text.as_bytes(),
    )
    .unwrap();

    // The program compiled once, against the original; run with it, then
    // with the decompiled class compiled again in its place.
    javac(&[
        "-cp".as_ref(),
        &path("classes"),
        "-d".as_ref(),
        &path("main"),
        &path("Main.java"),
    ]);
    javac(&[
        "-d".as_ref(),
        &path("decompiled-classes"),
        &path("decompiled/demo/Account.java"),
        &path("decompiled/demo/Flow.java"),
        &path("decompiled/demo/Functions.java"),
        &path("decompiled/demo/Catching.java"),
        &path("decompiled/demo/Extras.java"),
    ]);
    let run = |classes: &str| {
        let classpath = std::env::join_paths([root.join(classes), root.join("main")]).unwrap();
        run_tool(
            std::process::Command::new("java")
                .arg("-ea")
                .arg("-cp")
                .arg(classpath)
                .arg("Main"),
        )
        .unwrap()
    };
    let original = run("classes");
    assert_eq!(run("decompiled-classes"), original);
    assert!(original.contains("caught boom"), "{original}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn every_rendered_java_file_of_a_library_parses() {
    let Some((slf4j, _)) = cached_jar_with_sources("org.slf4j", "slf4j-api") else {
        eprintln!("skipped: no slf4j-api in the Gradle cache");
        return;
    };
    let mut parsed = Fixture::parse("//- /app/x/Use.kt\npackage x\n");
    let source = base_db::LibrarySource {
        archive: slf4j,
        kind: base_db::ArchiveKind::Jar,
        sources: None,
    };
    let indexed = crate::library::index_library(&source).unwrap();
    let names: Vec<(Path, intern::Name)> = indexed
        .packages
        .iter()
        .flat_map(|package| {
            package
                .names
                .iter()
                .map(|name| (package.package.clone(), *name))
        })
        .collect();
    parsed
        .database
        .set_libraries(vec![(source, indexed)], vec![vec![0]], None);
    let db = &parsed.database;
    let file = db.all_files()[0];
    let (mut rendered, mut with_bodies) = (0, 0);
    for (package, name) in names {
        let Some(declaration) = crate::def_map::visible_top_level(db, file, &package, name)
            .into_iter()
            .next()
        else {
            continue;
        };
        let Some(found) = crate::library::library_declaration_source(db, declaration) else {
            continue;
        };
        rendered += 1;
        with_bodies += usize::from(found.text.contains("        return "));
        let parse = syntax::parse(found.text.clone(), syntax::Language::Java);
        assert!(
            parse.errors().is_empty(),
            "{}: {:?}\n{}",
            found.entry,
            parse.errors(),
            found.text
        );
    }
    assert!(
        rendered > 20 && with_bodies > 10,
        "{rendered} files, {with_bodies} with bodies"
    );
}

#[test]
fn the_first_library_on_the_classpath_that_declares_a_name_has_it() {
    use base_db::{ArchiveKind, ArchiveStamp, IndexedLibrary, IndexedPackage, LibrarySource};

    use crate::library_tree_store::KeptTree;
    use crate::{ItemContainer, def_map::visible_top_level};

    // Both libraries declare `lib.Client`; their trees come from the store
    // (the archives aren't there).
    let declares_client = Fixture::parse(
        r#"
//- /src/lib/Client.kt
package lib
class Client
"#,
    );
    let client_tree = (*file_item_tree(
        &declares_client.database,
        declares_client.database.all_files()[0],
    ))
    .clone();
    let store = std::env::temp_dir().join(format!("kotlin-analyzer-first-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    let stamp = ArchiveStamp {
        modified: None,
        length: 1,
    };
    let library = |name: &str| LibrarySource {
        archive: std::path::PathBuf::from(format!("/nowhere/{name}.jar")),
        kind: ArchiveKind::Jar,
        sources: None,
    };
    let (early, late) = (library("early"), library("late"));
    let indexed = IndexedLibrary {
        packages: vec![IndexedPackage {
            package: Path::parse("lib"),
            names: vec![intern::Name::new("Client")],
            entries: Vec::new(),
            module: None,
        }],
        stamp,
    };
    for source in [&early, &late] {
        KeptTree::new(&store, source, stamp, &Path::parse("lib")).write(&client_tree);
    }
    let found_in = |order: Vec<usize>| -> Vec<String> {
        let mut parsed = Fixture::parse(
            r#"
//- /app/x/Use.kt
package x
"#,
        );
        parsed.database.set_library_tree_store(Some(store.clone()));
        parsed.database.set_libraries(
            vec![
                (late.clone(), indexed.clone()),
                (early.clone(), indexed.clone()),
            ],
            vec![order],
            None,
        );
        let db = &parsed.database;
        let file = db.all_files()[0];
        visible_top_level(db, file, &Path::parse("lib"), intern::Name::new("Client"))
            .iter()
            .map(|location| match location.container {
                ItemContainer::Library(package) => {
                    package.library(db).source(db).archive.display().to_string()
                }
                ItemContainer::File(_) => "a file".to_owned(),
            })
            .collect()
    };
    assert_eq!(found_in(vec![1, 0]), ["/nowhere/early.jar"]);
    assert_eq!(found_in(vec![0, 1]), ["/nowhere/late.jar"]);
    let _ = std::fs::remove_dir_all(&store);
}

#[test]
fn functions_of_one_name_in_several_libraries_are_overloads() {
    use base_db::{ArchiveKind, ArchiveStamp, IndexedLibrary, IndexedPackage, LibrarySource};

    use crate::library_tree_store::KeptTree;
    use crate::{ItemContainer, def_map::visible_top_level};

    let declares = Fixture::parse("\n//- /src/lib/Make.kt\npackage lib\nfun make() {}\n");
    let database = &declares.database;
    let tree = (*file_item_tree(database, database.all_files()[0])).clone();
    let store = std::env::temp_dir().join(format!("kotlin-analyzer-many-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    let stamp = ArchiveStamp {
        modified: None,
        length: 1,
    };
    let name = intern::Name::new("make");
    // An older version of `one.jar` has the same facade class.
    let libraries = [
        ("one", "lib/OneKt"),
        ("two", "lib/TwoKt"),
        ("old", "lib/OneKt"),
    ];
    let sources = libraries.map(|(archive, facade)| {
        let source = LibrarySource {
            archive: std::path::PathBuf::from(format!("/nowhere/{archive}.jar")),
            kind: ArchiveKind::Jar,
            sources: None,
        };
        let mut tree = tree.clone();
        let item = tree.named(None, name)[0];
        tree.compiled_classes = Box::new([(item, facade.into())]);
        KeptTree::new(&store, &source, stamp, &Path::parse("lib")).write(&tree);
        let indexed = IndexedLibrary {
            packages: vec![IndexedPackage {
                package: Path::parse("lib"),
                names: vec![name],
                entries: Vec::new(),
                module: None,
            }],
            stamp,
        };
        (source, indexed)
    });
    let mut parsed = Fixture::parse("\n//- /app/x/Use.kt\npackage x\n");
    parsed.database.set_library_tree_store(Some(store.clone()));
    parsed
        .database
        .set_libraries(sources.to_vec(), vec![vec![0, 1, 2]], None);
    let db = &parsed.database;
    let found = visible_top_level(db, db.all_files()[0], &Path::parse("lib"), name);
    let archives: Vec<String> = found
        .iter()
        .map(|location| match location.container {
            ItemContainer::Library(package) => {
                let source = package.library(db).source(db);
                source.archive.display().to_string()
            }
            ItemContainer::File(_) => "a file".to_owned(),
        })
        .collect();
    assert_eq!(archives, ["/nowhere/one.jar", "/nowhere/two.jar"]);
    let _ = std::fs::remove_dir_all(&store);
}

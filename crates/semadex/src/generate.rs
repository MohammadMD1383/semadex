//! Has the build of a Java or Kotlin project write its generated sources, and does no more of the build than that takes.

use crate::affected;
use crate::coverage::Scratch;
use crate::error::{Error, Result};
use crate::session::{self, stamp};
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Finds the tasks: what the source folders are made by, and those that the build knows by name only.
const SCRIPT: &str = include_str!("generate.gradle");
/// Where builds write source.
const WRITTEN: [&str; 3] = ["build/generated", "target/generated-sources", "target/generated-test-sources"];
const BUILDS: [&str; 3] = ["build.gradle", "build.gradle.kts", "pom.xml"];
/// So many lines of a build that failed.
const TAIL: usize = 30;

type Files = BTreeMap<PathBuf, (i64, i64, u64, u64)>;

pub fn run(ws: &Workspace, args: &[String]) -> Result<Value> {
    let build = args.strip_prefix(&["--".to_owned()]).unwrap_or(args);
    if let Some(a) = build.first().filter(|a| !a.starts_with('-')) {
        return Err(Error::usage(format!("generate takes only arguments for Gradle or Maven, such as `-- --offline`, not `{a}`")));
    }
    let is_maven = ws.root.join("pom.xml").exists();
    let is_gradle = ["settings.gradle", "settings.gradle.kts", "build.gradle", "build.gradle.kts"].iter().any(|f| ws.root.join(f).exists());
    if !is_maven && !is_gradle {
        return Err(Error::usage("generate needs a Gradle or Maven build in the project's root"));
    }
    let before = written(&ws.root);
    let scratch = Scratch::new("generate")?;
    let mut c = if is_gradle { gradle(ws, &scratch.0)? } else { maven(ws) };
    c.args(build).current_dir(&ws.root).stdin(Stdio::null()).env("NO_COLOR", "1").env("TERM", "dumb");
    let out = c.output().map_err(|e| Error::io(c.get_program().display(), e))?;
    let after = written(&ws.root);
    let mut text = told(&ws.root, &before, &after);
    if !out.status.success() {
        let output = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        let lines: Vec<&str> = output.lines().filter(|l| !l.starts_with("Picked up ") && !l.trim().is_empty()).collect();
        // What follows is advice about the build tool.
        let shown = lines.iter().take_while(|l| !l.starts_with("* Try:") && !l.contains("[Help 1]")).take(TAIL).copied().collect::<Vec<_>>().join("\n");
        text = format!("{text}\nthe build failed, so there may be more to come:\n{shown}");
    }
    let changed: Vec<String> = after.iter().filter(|(p, s)| before.get(*p) != Some(s)).map(|(p, _)| ws.shown(p)).collect();
    Ok(json!({"ok": out.status.success(), "text": text, "data": {"files": after.len(), "changed": changed}}))
}

fn written(root: &Path) -> Files {
    let modules = session::walk(root, |p| p.file_name().is_some_and(|n| BUILDS.iter().any(|b| n == *b)));
    let dirs = modules.iter().filter_map(|b| b.parent()).flat_map(|m| WRITTEN.iter().map(|w| m.join(w)));
    let is_source = |p: &Path| p.extension().is_some_and(|e| e == "java" || e == "kt");
    dirs.filter(|d| d.is_dir()).flat_map(|d| session::walk_all(&d, is_source)).filter_map(|p| stamp(&p).map(|s| (p, s))).collect()
}

/// How many files there are, by the folder that the build writes to.
fn told(root: &Path, before: &Files, after: &Files) -> String {
    if after.is_empty() {
        return "this build writes no sources".into();
    }
    let mut dirs: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (p, s) in after {
        let shown = crate::platform::slash(p.strip_prefix(root).unwrap_or(p));
        let n = dirs.entry(source_root(p, &shown)).or_default();
        n.0 += 1;
        n.1 += usize::from(before.get(p) != Some(s));
    }
    let new: usize = dirs.values().map(|n| n.1).sum();
    let mut lines = vec![match new {
        0 => format!("all {} generated files were up to date", after.len()),
        _ => format!("{new} of {} generated files are new or changed", after.len()),
    }];
    lines.extend(dirs.iter().map(|(d, (all, new))| if *new == 0 { format!("  {d}: {all}") } else { format!("  {d}: {all}, {new} new or changed") }));
    lines.join("\n")
}

/// The folder above the packages.
fn source_root(path: &Path, shown: &str) -> String {
    let package = session::read(path).map(|t| crate::stubs::package_of(&t)).unwrap_or_default();
    let depth = if package.is_empty() { 1 } else { package.split('.').count() + 1 };
    crate::platform::slash(Path::new(shown).ancestors().nth(depth).unwrap_or(Path::new("")))
}

fn gradle(ws: &Workspace, scratch: &Path) -> Result<Command> {
    let script = scratch.join("generate.gradle");
    std::fs::write(&script, SCRIPT).map_err(|e| Error::io(script.display(), e))?;
    let mut c = crate::platform::command(&affected::gradle(ws), Some(&ws.root));
    c.arg("--init-script").arg(&script).args(["--console=plain", "-q", "--continue", "--no-configuration-cache", "-Dorg.gradle.daemon.idletimeout=600000", "-Dorg.gradle.configureondemand=false", ":semadexGenerate"]);
    Ok(c)
}

/// Annotation processors run in the compiler, and a module's plugins may need the classes of another one.
fn maven(ws: &Workspace) -> Command {
    let poms = session::walk(&ws.root, |p| p.ends_with("pom.xml"));
    let compiles = poms.len() > 1 || poms.iter().filter_map(|p| session::read(p).ok()).any(|t| ["annotationProcessorPaths", "processor</artifactId>", "compiler</artifactId>", "-apt</artifactId>", "org.immutables", "auto-value", "jpamodelgen", "<goal>kapt"].iter().any(|w| t.contains(w)));
    let mut c = crate::platform::command(&affected::maven(ws), Some(&ws.root));
    c.args(["-B", "-q", "--fail-at-end", if compiles { "test-compile" } else { "generate-test-sources" }]);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_files_are_counted_by_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |p: &str, t: &str| {
            let p = root.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        };
        write("app/build.gradle.kts", "");
        assert_eq!(told(root, &written(root), &written(root)), "this build writes no sources");
        write("app/build/generated/ksp/main/kotlin/a/b/C.kt", "package a.b\n");
        let before = written(root);
        write("app/build/generated/proto/main/java/D.java", "class D {}\n");
        write("app/build/other/E.java", "class E {}\n");
        let told = told(root, &before, &written(root));
        assert_eq!(told, "1 of 2 generated files are new or changed\n  app/build/generated/ksp/main/kotlin: 1\n  app/build/generated/proto/main/java: 1, 1 new or changed");
    }
}

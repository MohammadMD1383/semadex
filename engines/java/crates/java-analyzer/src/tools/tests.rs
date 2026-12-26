//! The questions, asked about small libraries that `javac` compiles here.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::{Args, Pattern};
use crate::tests::{write_jar, Client, TempProject};

struct Libraries {
    project: TempProject,
    client: Client,
}

/// The classes of some source files as a jar in `lib/`, with other files next to them.
fn compile(project: &TempProject, jar: &str, sources: &[(&str, &str)], files: &[(&str, &str)]) {
    let home = std::env::var_os("JAVA_HOME").map(PathBuf::from).unwrap();
    let (from, to) = (
        project.path(&format!("src-{jar}")),
        project.path(&format!("out-{jar}")),
    );
    let mut paths = Vec::new();
    for (name, text) in sources {
        let path = from.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        paths.push(path);
    }
    let javac = format!("javac{}", std::env::consts::EXE_SUFFIX);
    let mut command = std::process::Command::new(home.join("bin").join(javac));
    command.args(["-g", "-parameters", "-cp"]);
    command.arg(project.path("lib/base.jar"));
    let status = command.arg("-d").arg(&to).args(&paths).status().unwrap();
    assert!(status.success());
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    collect(&to, &to, &mut entries);
    entries.extend(
        files
            .iter()
            .map(|(n, t)| (n.to_string(), t.as_bytes().to_vec())),
    );
    let entries: Vec<(&str, Vec<u8>)> = entries
        .iter()
        .map(|(n, b)| (n.as_str(), b.clone()))
        .collect();
    write_jar(&project.path(&format!("lib/{jar}.jar")), &entries);
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let path = e.unwrap().path();
        if path.is_dir() {
            collect(root, &path, out);
        } else {
            let name = path.strip_prefix(root).unwrap().to_string_lossy();
            out.push((name.replace('\\', "/"), std::fs::read(&path).unwrap()));
        }
    }
}

const OLD: &str = "package lib;
public class Api implements Runnable {
    public static final int LIMIT = 1;
    public String name = \"an api text\";
    public void run() {}
    public void gone() {}
    public long size(int from) { return 0; }
    public void open(String path) {}
    public void quiet() {}
    void hidden() {}
}
";
const NEW: &str = "package lib;
public class Api {
    public static final int LIMIT = 2;
    public String name = \"an api text\";
    public void run() {}
    public int size(int from) { return 0; }
    public void open(String file) {}
    @Deprecated public void quiet() {}
    public void fresh() throws java.io.IOException {}
}
";
const SHAPE: &str = "package lib;\npublic interface Shape { double area(); }\n";
const WIDER: &str = "package lib;\npublic interface Shape { double area(); double edge(); default void draw() {} }\n";
const USER: &str = "package user;
public class Caller implements lib.Shape {
    public double area() { new lib.Api().gone(); return new lib.Api().size(1); }
}
";

/// Nothing without a JDK, as for the other tests that need one.
fn libraries() -> Option<Libraries> {
    std::env::var_os("JAVA_HOME")?;
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/base.jar\", \"../lib/user.jar\"]\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Use.java", "package app;\n\nclass Use {}\n"),
    ]);
    let files = [
        (
            "META-INF/MANIFEST.MF",
            "Manifest-Version: 1.0\nAutomatic-Module-Name: lib.base\n",
        ),
        (
            "META-INF/services/java.lang.Runnable",
            "# the only one\nlib.Api\n",
        ),
        ("lib/messages.properties", "greeting=hello there\n"),
    ];
    compile(
        &project,
        "base",
        &[("lib/Api.java", OLD), ("lib/Shape.java", SHAPE)],
        &files,
    );
    compile(
        &project,
        "next",
        &[("lib/Api.java", NEW), ("lib/Shape.java", WIDER)],
        &[],
    );
    compile(&project, "user", &[("user/Caller.java", USER)], &[]);
    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    client.open(
        &project.url("app/src/app/Use.java"),
        "package app;\n\nclass Use {}\n",
    );
    // The class path is known now.
    client.wait_server_request("workspace/semanticTokens/refresh");
    Some(Libraries { project, client })
}

impl Libraries {
    fn ask(&mut self, task: &str, args: &[&str]) -> Value {
        let params = json!({ "task": task, "args": args, "cwd": self.project.root });
        self.client.request_raw("semadex/task", params)
    }

    fn lines(&mut self, task: &str, args: &[&str]) -> Vec<String> {
        let answer = self.ask(task, args);
        let text = answer["text"].as_str().unwrap();
        text.lines().map(str::to_owned).collect()
    }
}

#[test]
fn an_api_diff_names_what_breaks_callers() {
    let Some(mut l) = libraries() else { return };
    let sides = ["lib/base.jar", "lib/next.jar"];
    let answer = l.ask("api-diff", &sides);
    let items = answer["data"]["items"].as_array().unwrap();
    let mut found: Vec<String> = items
        .iter()
        .map(|i| {
            ["severity", "rule", "symbol"]
                .map(|k| i[k].as_str().unwrap())
                .join(" ")
        })
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            "breaking INTERFACE_METHOD_ADDED lib.Shape#edge()",
            "breaking MEMBER_REMOVED lib.Api#gone()",
            "breaking RETURN_TYPE_CHANGED lib.Api#size(int)",
            "breaking SUPERTYPE_REMOVED lib.Api",
            "info DEPRECATED_ADDED lib.Api#quiet()",
            "info FIELD_CONSTANT_VALUE_CHANGED lib.Api#LIMIT",
            "info MEMBER_ADDED lib.Api#fresh()",
            "info MEMBER_ADDED lib.Shape#draw()",
            "info PARAMETER_NAME_CHANGED lib.Api#open(java.lang.String)",
        ]
    );
    assert_eq!(answer["ok"], true);
    let gate = l.ask(
        "api-diff",
        &[&sides[..], &["--fail-on", "breaking"]].concat(),
    );
    assert_eq!(gate["ok"], false);
    // What nobody uses is left out. A change to a type counts wherever the type is used.
    let used = l.ask(
        "api-diff",
        &[&sides[..], &["--used-by", "lib/user.jar"]].concat(),
    );
    let mut used: Vec<&str> = (used["data"]["items"].as_array().unwrap().iter())
        .map(|i| i["symbol"].as_str().unwrap())
        .collect();
    used.sort();
    assert_eq!(
        used,
        [
            "lib.Api",
            "lib.Api#gone()",
            "lib.Api#size(int)",
            "lib.Shape#edge()"
        ]
    );
}

/// Mixins name what they change as text: private members, and in a published mod by the names
/// of its reference map.
#[test]
fn a_mixin_uses_what_it_names() {
    let Some(mut l) = libraries() else { return };
    let part = |package: &str, body: &str| {
        format!("package org.spongepowered.asm.mixin{package};\n{body}\n")
    };
    let keep = "@java.lang.annotation.Retention(java.lang.annotation.RetentionPolicy.CLASS)";
    let mixin = part("", &format!("{keep} public @interface Mixin {{ Class<?>[] value() default {{}}; String[] targets() default {{}}; }}"));
    let shadow = part("", &format!("{keep} public @interface Shadow {{}}"));
    let accessor = part(
        ".gen",
        &format!("{keep} public @interface Accessor {{ String value() default \"\"; }}"),
    );
    let at = part(
        ".injection",
        &format!("{keep} public @interface At {{ String value(); String target() default \"\"; }}"),
    );
    let inject = part(
        ".injection",
        &format!("{keep} public @interface Inject {{ String[] method(); At[] at(); }}"),
    );
    let first = "package mod;
import org.spongepowered.asm.mixin.*;
import org.spongepowered.asm.mixin.injection.*;
@Mixin(lib.Api.class)
abstract class ApiMixin {
    @Inject(method = \"hidden\", at = @At(\"HEAD\"))
    void onHidden() {}
    @Inject(method = \"work\", at = @At(value = \"INVOKE\", target = \"Llib/Api;gone()V\"))
    void onWork() {}
}
";
    let second = "package mod;
import org.spongepowered.asm.mixin.*;
import org.spongepowered.asm.mixin.gen.*;
@Mixin(targets = \"lib.Api\")
interface ApiAccess {
    @Accessor(\"LIMIT\") static int limit() { return 0; }
    @Accessor static void setName(String name) {}
}
";
    let third = "package mod;
@org.spongepowered.asm.mixin.Mixin(lib.Api.class)
abstract class Quiet {
    @org.spongepowered.asm.mixin.Shadow public abstract void quiet();
}
";
    let names = r#"{ "mappings": { "mod/ApiMixin": { "work": "Llib/Api;size(I)J" } } }"#;
    let sources = [
        ("org/spongepowered/asm/mixin/Mixin.java", mixin.as_str()),
        ("org/spongepowered/asm/mixin/Shadow.java", &shadow),
        ("org/spongepowered/asm/mixin/gen/Accessor.java", &accessor),
        ("org/spongepowered/asm/mixin/injection/At.java", &at),
        ("org/spongepowered/asm/mixin/injection/Inject.java", &inject),
        ("mod/ApiMixin.java", first),
        ("mod/ApiAccess.java", second),
        ("mod/Quiet.java", third),
    ];
    compile(&l.project, "mod", &sources, &[("mod.refmap.json", names)]);
    let args = ["lib/base.jar", "lib/next.jar", "--used-by", "lib/mod.jar"];
    let answer = l.ask("api-diff", &args);
    let mut found: Vec<String> = (answer["data"]["items"].as_array().unwrap().iter())
        .map(|i| {
            let by = i["usedBy"].as_array().unwrap().iter();
            let by: Vec<&str> = by.map(|u| u.as_str().unwrap()).collect();
            format!("{} by {}", i["symbol"].as_str().unwrap(), by.join(", "))
        })
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            "lib.Api by mod.ApiAccess, mod.ApiMixin, mod.Quiet",
            "lib.Api#LIMIT by mod.ApiAccess",
            "lib.Api#gone() by mod.ApiMixin",
            "lib.Api#hidden() by mod.ApiMixin",
            "lib.Api#quiet() by mod.Quiet",
            "lib.Api#size(int) by mod.ApiMixin",
        ]
    );
}

#[test]
fn libraries_answer_what_is_in_them() {
    let Some(mut l) = libraries() else { return };
    assert_eq!(
        l.lines("literals", &["api text"]),
        ["lib.Api#Api(): \"an api text\"  [base.jar]"]
    );
    assert_eq!(
        l.lines("literals", &["hello"]),
        ["lib/messages.properties: greeting=hello there  [base.jar]"]
    );
    assert_eq!(
        l.lines("services", &[]),
        ["java.lang.Runnable: lib.Api  [base.jar]"]
    );
    // Only modules that say so in a `module-info`; the other names are in the manifests.
    assert_eq!(
        l.lines("modules", &["lib.base"]),
        ["no library is such a module"]
    );
    assert!(l.lines("manifest", &["Automatic*"])[0].contains("lib.base"));
    assert_eq!(
        l.lines("resources", &["*.properties"]),
        ["lib/messages.properties  [base.jar]"]
    );
    assert_eq!(
        l.lines("library-uses", &["lib.Api#gone"]),
        ["call  user.Caller#area()  [user.jar]"]
    );
    assert_eq!(
        l.lines(
            "annotated",
            &["java.lang.Deprecated", "--jar", "lib/next.jar"]
        ),
        ["method lib.Api#quiet()  @java.lang.Deprecated  [next.jar]"]
    );
    assert_eq!(l.ask("literals", &["no such text"])["ok"], false);
    let sample = l.lines("samples", &["lib.Api#gone"]);
    assert!(sample[0].starts_with("user.Caller#area()"), "{sample:?}");
    assert!(sample
        .iter()
        .any(|l| l.starts_with('>') && l.contains("gone()")));
    assert_eq!(
        l.lines("flow", &["user.Caller#area"]),
        ["user.Caller#area()", "  3: return computed conversion"]
    );
    let history = ["--history", "lib/base.jar", "--history", "lib/next.jar"];
    let since = l.lines("since", &[&["lib.Api#fresh"], &history[..]].concat());
    assert!(since[0].contains("next"), "{since:?}");
}

#[test]
fn patterns_match_parts_or_with_stars_the_whole() {
    assert!(Pattern::of("json").matches("gson-json.jar"));
    assert!(Pattern::of("*.mixins.json").matches("a/b.mixins.json"));
    assert!(!Pattern::of("*.json").matches("a.json5"));
    assert!(Pattern::of("a*b*c?").matches("a-b-b-cd"));
    assert!(Pattern::of("ABC").ignoring_case(true).matches("xabcx"));
}

#[test]
fn arguments_are_taken_out_by_name() {
    let list = ["a", "--in", "x", "--in=y", "--all", "b"].map(str::to_owned);
    let mut args = Args::new(list.to_vec(), "");
    assert_eq!(args.values("--in"), ["x", "y"]);
    assert!(args.flag("--all"));
    assert_eq!(args.done(2, 2).unwrap(), ["a", "b"]);
}

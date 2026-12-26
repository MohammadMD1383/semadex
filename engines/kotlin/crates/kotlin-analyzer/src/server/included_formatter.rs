//! Kotlin formatted without another program: ktrs's library, which writes
//! what ktfmt and ktlint write. A project whose Gradle or Maven build
//! formats with one of them gets the same here, with the build's settings;
//! any other project gets ktlint's rules in IntelliJ's code style, which
//! changes the least in code nobody formatted by a tool.

use std::path::{Path, PathBuf};

use ktrs_fmt::{FormattingOptions, GOOGLE_FORMAT, KOTLINLANG_FORMAT, META_FORMAT};
use ktrs_fmt::{TrailingCommaManagementStrategy, format as ktfmt};
use ktrs_lint::editorconfig::{
    CODE_STYLE_PROPERTY, CODE_STYLE_PROPERTY_TYPE, EXPERIMENTAL_RULES_EXECUTION_PROPERTY,
    KtlintVersion as RulesOf, PropertyRef, with_ktlint_version,
};
use ktrs_lint::engine::EditorConfigPropertyRegistry;
use ktrs_lint::{
    AutocorrectDecision, Code, EditorConfigDefaults, EditorConfigOverride, KtLintException,
    KtLintRuleEngine,
};
use ktrs_project::{FormatTool, KtfmtSettings, KtfmtStyle, KtlintConfig, KtlintVersion};

/// What a project's Kotlin is formatted with.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Choice {
    Ktfmt(KtfmtSettings),
    Ktlint(KtlintConfig),
    /// Nothing in the project says.
    IntelliJ,
}

impl Choice {
    /// What the build that `file` belongs to formats with, as its files say
    /// now.
    pub(super) fn of(file: &Path) -> Choice {
        // ktrs remembers a build until it's told that a file of it changed;
        // reading it again takes a few milliseconds.
        let known = ktrs_project::detect(file);
        ktrs_project::invalidate(&known.root.join("pom.xml"));
        let project = ktrs_project::detect(file);
        match (project.format, project.ktlint) {
            (Some(FormatTool::Ktfmt(settings)), _) => Choice::Ktfmt(settings),
            (_, Some(config)) => Choice::Ktlint(config),
            _ if has_ktlint_settings(file) => Choice::Ktlint(plain()),
            _ => Choice::IntelliJ,
        }
    }

    /// For the log.
    pub(super) fn name(&self) -> &'static str {
        match self {
            Choice::Ktfmt(_) => "ktfmt",
            Choice::Ktlint(_) => "ktlint",
            Choice::IntelliJ => "intellij",
        }
    }

    /// `text`, the text of `file`, formatted; or why it can't be, for the
    /// user.
    pub(super) fn format(&self, file: &Path, text: &str) -> Result<String, String> {
        match self {
            Choice::Ktfmt(settings) => ktfmt(text, &options(settings))
                .map_err(|error| error.to_string().replacen("error: ", "", 1)),
            Choice::Ktlint(config) => ktlint(config, EditorConfigDefaults::empty(), file, text),
            Choice::IntelliJ => ktlint(&plain(), intellij_style(), file, text),
        }
    }
}

/// ktlint without settings of the build. With the rules of 1.8, because
/// those of 2.0 fail on some correct files ("Stack should be empty").
fn plain() -> KtlintConfig {
    KtlintConfig {
        version: KtlintVersion::V1_8,
        android: None,
        experimental: None,
        editorconfig_overrides: Vec::new(),
        rule_sets: Vec::new(),
    }
}

/// Whether an `.editorconfig` that applies to `file` sets something for
/// ktlint: the project runs it outside of the build.
fn has_ktlint_settings(file: &Path) -> bool {
    file.ancestors().skip(1).any(|folder| {
        let settings = std::fs::read_to_string(folder.join(".editorconfig"));
        settings.is_ok_and(|settings| {
            settings
                .lines()
                .any(|line| line.trim_start().starts_with("ktlint_"))
        })
    })
}

fn options(settings: &KtfmtSettings) -> FormattingOptions {
    let mut options = match settings.style {
        KtfmtStyle::Meta => META_FORMAT,
        KtfmtStyle::Google => GOOGLE_FORMAT,
        KtfmtStyle::Kotlinlang => KOTLINLANG_FORMAT,
    };
    let set = |option: &mut i32, setting: Option<u32>| {
        let setting = setting.and_then(|setting| i32::try_from(setting).ok());
        if let Some(setting) = setting.filter(|setting| *setting > 0) {
            *option = setting;
        }
    };
    set(&mut options.max_width, settings.max_width);
    set(&mut options.block_indent, settings.block_indent);
    set(
        &mut options.continuation_indent,
        settings.continuation_indent,
    );
    if let Some(remove) = settings.remove_unused_imports {
        options.remove_unused_imports = remove;
    }
    if let Some(manage) = settings.manage_trailing_commas {
        options.trailing_comma_management_strategy = match manage {
            true => TrailingCommaManagementStrategy::Complete,
            false => TrailingCommaManagementStrategy::None,
        };
    }
    options
}

/// IntelliJ's code style, unless an `.editorconfig` names another.
fn intellij_style() -> EditorConfigDefaults {
    let types = ktrs_editorconfig::PropertyTypeRegistry::with_defaults([
        &CODE_STYLE_PROPERTY_TYPE as &'static dyn ktrs_editorconfig::AnyPropertyType
    ]);
    let text = "[*.{kt,kts}]\nktlint_code_style = intellij_idea\n";
    let value = ktrs_editorconfig::parse(text, "", &types).unwrap_or_default();
    EditorConfigDefaults {
        value: value.into(),
    }
}

/// Everything ktlint corrects by itself, corrected. Rules of others, from
/// jars, are left out: they are JVM code.
fn ktlint(
    config: &KtlintConfig,
    defaults: EditorConfigDefaults,
    file: &Path,
    text: &str,
) -> Result<String, String> {
    let rules = ktrs_lint::rules::standard_rule_providers();
    let mut settings: Vec<(PropertyRef, Option<String>)> = Vec::new();
    if config.android == Some(true) {
        let style = Some("android_studio".to_owned());
        settings.push(((&*CODE_STYLE_PROPERTY).into(), style));
    }
    if let Some(experimental) = config.experimental {
        let value = if experimental { "enabled" } else { "disabled" };
        let property = (&*EXPERIMENTAL_RULES_EXECUTION_PROPERTY).into();
        settings.push((property, Some(value.to_owned())));
    }
    let known = EditorConfigPropertyRegistry::new(&rules);
    for (name, value) in &config.editorconfig_overrides {
        if let Ok(property) = known.find(name) {
            settings.push((property, Some(value.clone())));
        }
    }
    let settings = match settings.is_empty() {
        true => EditorConfigOverride::empty(),
        false => EditorConfigOverride::from(settings),
    };
    let version = match config.version {
        KtlintVersion::V1_8 => RulesOf::V1_8,
        KtlintVersion::V2_0 => RulesOf::V2_0,
    };
    let settings = with_ktlint_version(settings, version);
    let engine = KtLintRuleEngine::with_editor_config(rules, defaults, settings)
        .with_engine_warnings(std::sync::Arc::new(|_, _| {}));
    let code = Code::from_file_content(file, text.to_owned());
    let formatted = engine.format(&code, &mut |error| match error.can_be_auto_corrected {
        true => AutocorrectDecision::AllowAutocorrect,
        false => AutocorrectDecision::NoAutocorrect,
    });
    // The `.editorconfig` files are read again the next time.
    engine.trim_memory();
    formatted.map_err(|error| match error {
        KtLintException::Parse(error) => {
            format!("{}:{}: {}", error.line, error.col, error.message)
        }
        KtLintException::Rule(error) => format!("{}: {}", error.message, error.cause),
        KtLintException::EditorConfig(error) => format!(".editorconfig: {error}"),
        KtLintException::IllegalState(why) => why,
        KtLintException::MissedTokens(_) => "it can't be parsed".to_owned(),
    })
}

/// [`Choice::format`] on a thread with room for deeply nested code, given up
/// after `timeout`. `None`: it took longer.
pub(super) fn format(
    file: PathBuf,
    text: String,
    timeout: std::time::Duration,
) -> Option<(&'static str, Result<String, String>)> {
    // A rule that fails does so with a panic, which ktrs catches.
    ktrs_lint::engine::silence_caught_rule_panics();
    let (answer, answered) = std::sync::mpsc::channel();
    let started = std::thread::Builder::new()
        .name("format".to_owned())
        .stack_size(64 << 20)
        .spawn(move || {
            let choice = Choice::of(&file);
            let formatted = choice.format(&file, &text);
            let _ = answer.send((choice.name(), formatted));
        });
    if let Err(error) = started {
        return Some(("none", Err(error.to_string())));
    }
    match answered.recv_timeout(timeout) {
        Ok(answer) => Some(answer),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
        // The panic is in the log.
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Some(("none", Err("the formatter failed".to_owned())))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "package a\n\nfun  f(x: Int) = when (x) {\n    1->2\n    else -> 3\n}\n";

    /// `TEXT` formatted in a project with these files, and by what.
    fn formatted(name: &str, files: &[(&str, &str)]) -> (&'static str, String) {
        let process = std::process::id();
        let root = std::env::temp_dir().join(format!("semadex-formatter-{name}-{process}"));
        let _ = std::fs::remove_dir_all(&root);
        for (path, text) in [("settings.gradle.kts", "")].iter().chain(files) {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let file = root.join("src/main/kotlin/A.kt");
        let answer = format(file, TEXT.to_owned(), std::time::Duration::from_secs(60));
        std::fs::remove_dir_all(&root).unwrap();
        let (by, text) = answer.expect("it is fast");
        (by, text.expect("it can be formatted"))
    }

    #[test]
    fn the_build_says_which_formatter_and_style() {
        let spotless = "plugins { id(\"com.diffplug.spotless\") version \"8.1.0\" }\n";
        let with = |step: &str| format!("{spotless}spotless {{ kotlin {{ {step} }} }}\n");
        // Two spaces, and the body on a line of its own.
        let google = "package a\n\nfun f(x: Int) =\n  when (x) {\n    1 -> 2\n    else -> 3\n  }\n";
        assert_eq!(
            formatted(
                "google",
                &[("build.gradle.kts", &with("ktfmt().googleStyle()"))]
            ),
            ("ktfmt", google.to_owned())
        );
        let official = "package a\n\nfun f(x: Int) =\n    when (x) {\n        1 -> 2\n        else -> 3\n    }\n";
        assert_eq!(
            formatted(
                "ktlint",
                &[("build.gradle.kts", &with("ktlint(\"1.8.0\")"))]
            ),
            ("ktlint", official.to_owned())
        );
        // Settings in the build count.
        let step = "ktlint(\"1.8.0\").editorConfigOverride(mapOf(\"ktlint_code_style\" to \"intellij_idea\"))";
        let gentle = "package a\n\nfun f(x: Int) = when (x) {\n    1 -> 2\n    else -> 3\n}\n";
        assert_eq!(
            formatted("override", &[("build.gradle.kts", &with(step))]),
            ("ktlint", gentle.to_owned())
        );
        // ktlint without the build.
        let settings = "[*.kt]\nktlint_standard_no-wildcard-imports = disabled\n";
        assert_eq!(
            formatted("editorconfig", &[(".editorconfig", settings)]),
            ("ktlint", official.to_owned())
        );
    }

    #[test]
    fn a_project_without_a_formatter_keeps_its_lines() {
        let gentle = "package a\n\nfun f(x: Int) = when (x) {\n    1 -> 2\n    else -> 3\n}\n";
        assert_eq!(formatted("none", &[]), ("intellij", gentle.to_owned()));
        // The indentation is the project's own.
        let two = "root = true\n[*]\nindent_size = 2\n";
        assert_eq!(
            formatted("indent", &[(".editorconfig", two)]).1,
            gentle.replace("    ", "  ")
        );
    }
}

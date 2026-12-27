//! Formatting. A project with its own formatter gets that one, so the result is what its
//! checks expect; otherwise tsrs formats.

use crate::{Engine, failure, text};
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

struct Tool {
    name: &'static str,
    configs: &'static [&'static str],
    arguments: fn(&str) -> Vec<String>,
}

/// For a project with a deno.json that says nothing else.
const DENO: Tool = Tool {
    name: "deno",
    configs: &[],
    arguments: |f| {
        let ending = Path::new(f).extension().and_then(|x| x.to_str()).unwrap_or("ts");
        ["fmt", "--quiet", "--ext", ending, "-"].map(str::to_owned).into()
    },
};

const TOOLS: [Tool; 3] = [
    Tool {
        name: "biome",
        configs: &["biome.json", "biome.jsonc"],
        arguments: |f| vec!["format".into(), format!("--stdin-file-path={f}")],
    },
    Tool {
        name: "oxfmt",
        configs: &[".oxfmtrc.json", ".oxfmtrc.jsonc", "oxfmt.config.ts"],
        arguments: |f| vec![format!("--stdin-filepath={f}")],
    },
    Tool {
        name: "prettier",
        configs: &[
            ".prettierrc", ".prettierrc.json", ".prettierrc.json5", ".prettierrc.yaml", ".prettierrc.yml", ".prettierrc.toml",
            ".prettierrc.js", ".prettierrc.cjs", ".prettierrc.mjs", ".prettierrc.ts", "prettier.config.js",
            "prettier.config.cjs", "prettier.config.mjs", "prettier.config.ts",
        ],
        arguments: |f| vec![format!("--stdin-filepath={f}")],
    },
];

/// The nearest formatter configured at or above a file.
fn configured(file: &Path, root: &Path) -> Option<&'static Tool> {
    file.ancestors().skip(1).take_while(|d| d.starts_with(root)).find_map(|d| {
        TOOLS.iter().find(|t| t.configs.iter().any(|c| d.join(c).exists())).or_else(|| {
            // Prettier can be configured in package.json, or used with its defaults.
            let package: Value = serde_json::from_str(&std::fs::read_to_string(d.join("package.json")).ok()?).ok()?;
            let listed = |k: &str| package[k].get("prettier").is_some();
            (package.get("prettier").is_some() || listed("devDependencies") || listed("dependencies")).then_some(&TOOLS[2])
        }).or_else(|| (crate::deno::config_in(d).is_some() && !crate::pnp::lacks_deno()).then_some(&DENO))
    })
}

pub fn with_project_tool(e: &Engine, uri: &str) -> Option<Result<Value, Value>> {
    let file = text::path_of(uri)?;
    let tool = configured(&file, e.root())?;
    let content = e.orig_text(uri)?;
    Some(run(tool, e.root(), &file, &content).map_err(failure).map(|new| {
        if new == content { json!([]) } else { json!([{"range": text::range(&content, 0, content.len()), "newText": new}]) }
    }))
}

fn run(tool: &Tool, root: &Path, file: &Path, content: &str) -> Result<String, String> {
    let name = tool.name;
    let dir = file.parent().unwrap_or(Path::new("/"));
    let own = || (name == "deno").then(|| std::process::Command::new(name));
    let mut program = own().or_else(|| crate::pnp::program(root, dir, name))
        .ok_or_else(|| format!("this project formats with {name}, which is not installed; install its packages first"))?;
    let mut child = program
        .args((tool.arguments)(&file.to_string_lossy()))
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{name}: {e}"))?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let out = std::thread::scope(|s| {
        // Written beside the read, or a large file would fill both pipes and stop. A tool that
        // fails early closes its end; its message says more than the write error.
        s.spawn(move || {
            let _ = stdin.write_all(content.as_bytes());
        });
        child.wait_with_output()
    })
    .map_err(|e| format!("{name}: {e}"))?;
    if !out.status.success() {
        return Err(format!("{name}: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("{name}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nearest_configuration_decides() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a/src")).unwrap();
        std::fs::write(root.join("package.json"), r#"{"devDependencies": {"prettier": "3"}}"#).unwrap();
        let name = |f: &str| configured(&root.join(f), root).map(|t| t.name);
        assert_eq!(name("a/src/x.ts"), Some("prettier"));
        std::fs::write(root.join("a/biome.json"), "{}").unwrap();
        assert_eq!((name("a/src/x.ts"), name("x.ts")), (Some("biome"), Some("prettier")));
        std::fs::write(root.join("package.json"), "{}").unwrap();
        assert_eq!(name("x.ts"), None);
    }
}

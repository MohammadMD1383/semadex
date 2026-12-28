//! What starts a build tool: the build's own wrapper, else the tool on
//! the `PATH` (`docs/spec/jdk.md`).

use std::path::{Path, PathBuf};
use std::process::Command;

/// A build tool the server runs to export a build's model.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BuildTool {
    Gradle,
    Maven,
}

impl BuildTool {
    /// Its wrapper script's file name in a build's root: on Windows the
    /// batch file next to the shell script.
    pub fn wrapper(self) -> &'static str {
        match (self, cfg!(windows)) {
            (BuildTool::Gradle, _) => crate::gradle::WRAPPER,
            (BuildTool::Maven, true) => "mvnw.cmd",
            (BuildTool::Maven, false) => "mvnw",
        }
    }

    /// Its program on the `PATH`.
    pub fn program(self) -> &'static str {
        match (self, cfg!(windows)) {
            (BuildTool::Gradle, true) => "gradle.bat",
            (BuildTool::Gradle, false) => "gradle",
            (BuildTool::Maven, true) => "mvn.cmd",
            (BuildTool::Maven, false) => "mvn",
        }
    }
}

/// What starts a build's tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Launcher {
    /// The build's wrapper, run itself.
    Wrapper(PathBuf),
    /// The wrapper without its executable bit (a ZIP download, a checkout
    /// that lost the mode): `sh` runs it.
    WrapperThroughShell(PathBuf),
    /// No wrapper: the tool's program on the `PATH`.
    OnPath(&'static str),
}

impl Launcher {
    /// The launcher of `tool` for the build at `root`.
    pub fn of(root: &Path, tool: BuildTool) -> Launcher {
        let wrapper = root.join(tool.wrapper());
        if !wrapper.is_file() {
            return Launcher::OnPath(tool.program());
        }
        if is_executable(&wrapper) {
            Launcher::Wrapper(wrapper)
        } else {
            Launcher::WrapperThroughShell(wrapper)
        }
    }

    /// What's named when it can't be run: the wrapper, or the program.
    pub fn program(&self) -> PathBuf {
        match self {
            Launcher::Wrapper(wrapper) | Launcher::WrapperThroughShell(wrapper) => wrapper.clone(),
            Launcher::OnPath(program) => PathBuf::from(program),
        }
    }

    pub(crate) fn command(&self) -> Command {
        match self {
            Launcher::Wrapper(wrapper) => Command::new(wrapper),
            Launcher::WrapperThroughShell(wrapper) => {
                let mut command = Command::new("sh");
                command.arg(wrapper);
                command
            }
            Launcher::OnPath(program) => Command::new(program),
        }
    }
}

#[cfg(unix)]
fn is_executable(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(file).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_file: &Path) -> bool {
    true
}

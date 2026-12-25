//! Where a JDK is (`docs/spec/jdk.md`): the one `JAVA_HOME` names, `java`
//! on `PATH`, or one downloaded to `~/.jdks`; for a program that runs on
//! some releases only, another installed one when that one can't run it.

use std::path::{Path, PathBuf};

/// The Java launcher's file name in a JDK's `bin` and on `PATH`.
pub const JAVA_EXECUTABLE: &str = if cfg!(windows) { "java.exe" } else { "java" };

/// What the environment says about Java, read once: tests make their own.
#[derive(Clone, Debug, Default)]
pub struct JavaEnvironment {
    /// `JAVA_HOME`.
    pub java_home: Option<PathBuf>,
    /// `PATH`'s directories.
    pub path: Vec<PathBuf>,
    /// The user's home directory, which holds `.jdks`.
    pub home: Option<PathBuf>,
    /// On macOS, its `java` stub.
    pub macos_stub: Option<MacOsStub>,
}

/// macOS's `/usr/bin/java`: a stub that runs a JDK installed where
/// `installed_jdks` say, and fails when there is none.
#[derive(Clone, Debug)]
pub struct MacOsStub {
    pub java: PathBuf,
    /// The directories macOS installs JDKs into, each JDK a bundle.
    pub installed_jdks: Vec<PathBuf>,
}

/// Where the `java` a program the server starts runs on comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JavaRuntime {
    /// `JAVA_HOME`, holding `bin/java`.
    JavaHome(PathBuf),
    /// `java` on `PATH`: its home isn't known.
    OnPath,
    /// A JDK in `~/.jdks`: programs get `JAVA_HOME` set to it.
    Downloaded(PathBuf),
    /// An installed JDK chosen over the one above because a program can't
    /// run on that one: programs get `JAVA_HOME` set to it.
    Chosen(PathBuf),
}

/// The feature releases a program runs on, `oldest..=newest`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Releases {
    pub oldest: u32,
    pub newest: u32,
}

impl Releases {
    pub fn contains(&self, release: u32) -> bool {
        (self.oldest..=self.newest).contains(&release)
    }
}

impl JavaRuntime {
    /// The JDK's home, when known.
    pub fn home(&self) -> Option<&Path> {
        match self {
            JavaRuntime::JavaHome(home)
            | JavaRuntime::Downloaded(home)
            | JavaRuntime::Chosen(home) => Some(home),
            JavaRuntime::OnPath => None,
        }
    }

    /// The `JAVA_HOME` a started program needs that the environment doesn't
    /// already give it.
    pub fn java_home_to_set(&self) -> Option<&Path> {
        match self {
            JavaRuntime::Downloaded(home) | JavaRuntime::Chosen(home) => Some(home),
            JavaRuntime::JavaHome(_) | JavaRuntime::OnPath => None,
        }
    }

    /// The `java` to run.
    pub fn java(&self) -> PathBuf {
        match self.home() {
            Some(home) => home.join("bin").join(JAVA_EXECUTABLE),
            None => PathBuf::from("java"),
        }
    }
}

/// A JDK found in a directory JDKs are installed into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledJdk {
    pub home: PathBuf,
    /// The feature release (`21`), from the `release` file.
    pub release: u32,
}

impl JavaEnvironment {
    /// The process's environment.
    pub fn current() -> JavaEnvironment {
        let path = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default();
        let home = crate::user_directories::home();
        let macos_stub = cfg!(target_os = "macos").then(|| MacOsStub {
            java: PathBuf::from("/usr/bin/java"),
            installed_jdks: [Some(PathBuf::from("/Library/Java/JavaVirtualMachines"))]
                .into_iter()
                .chain([home.as_ref().map(|home| {
                    home.join("Library")
                        .join("Java")
                        .join("JavaVirtualMachines")
                })])
                .flatten()
                .collect(),
        });
        JavaEnvironment {
            java_home: std::env::var_os("JAVA_HOME")
                .filter(|home| !home.is_empty())
                .map(PathBuf::from),
            path,
            home,
            macos_stub,
        }
    }

    /// The `java` programs run on: `JAVA_HOME`'s, `java` on `PATH`, else
    /// the newest downloaded JDK; `None` when there's no JDK.
    pub fn runtime(&self) -> Option<JavaRuntime> {
        let java_home = self
            .java_home
            .as_ref()
            .filter(|home| home.join("bin").join(JAVA_EXECUTABLE).is_file());
        if let Some(home) = java_home {
            return Some(JavaRuntime::JavaHome(home.clone()));
        }
        if self.has_java_on_path() {
            return Some(JavaRuntime::OnPath);
        }
        let newest = self.downloaded_jdks().into_iter().next()?;
        Some(JavaRuntime::Downloaded(newest.home))
    }

    /// The `java` a program that runs on `releases` only should run on:
    /// [`JavaEnvironment::runtime`]'s when it's one of them (or its release
    /// isn't known), else the newest installed JDK that is, else
    /// `runtime`'s anyway — the program then says what it needs.
    pub fn runtime_within(&self, releases: Releases) -> Option<JavaRuntime> {
        let default = self.runtime()?;
        let default_cannot_run = self
            .release_of(&default)
            .is_some_and(|release| !releases.contains(release));
        if !default_cannot_run {
            return Some(default);
        }
        let fitting = self
            .installed_jdks()
            .into_iter()
            .find(|jdk| releases.contains(jdk.release));
        Some(fitting.map_or(default, |jdk| JavaRuntime::Chosen(jdk.home)))
    }

    /// The feature release `runtime` runs, when it can be told: `java` on
    /// `PATH` is followed through its links to its JDK, and macOS's stub
    /// runs the newest JDK installed for it.
    fn release_of(&self, runtime: &JavaRuntime) -> Option<u32> {
        if let Some(home) = runtime.home() {
            return feature_release(home);
        }
        let java = self.java_on_path()?;
        if let Some(stub) = self.macos_stub.as_ref().filter(|stub| stub.java == java) {
            return stub.jdks().into_iter().next().map(|jdk| jdk.release);
        }
        let target = std::fs::canonicalize(java).ok()?;
        feature_release(target.parent()?.parent()?)
    }

    /// The JDKs in `~/.jdks` and, on macOS, its JDK directories, the
    /// newest release first.
    pub fn installed_jdks(&self) -> Vec<InstalledJdk> {
        let mut jdks = self.downloaded_jdks();
        if let Some(stub) = &self.macos_stub {
            jdks.extend(stub.jdks());
        }
        sort_newest_first(&mut jdks);
        jdks.dedup_by(|first, second| first.home == second.home);
        jdks
    }

    /// `~/.jdks`, where JDKs are downloaded to.
    pub fn jdks_directory(&self) -> Option<PathBuf> {
        Some(self.home.as_ref()?.join(".jdks"))
    }

    /// The JDKs in `~/.jdks`, the newest release first.
    pub fn downloaded_jdks(&self) -> Vec<InstalledJdk> {
        let mut jdks = self
            .jdks_directory()
            .map(|directory| jdks_in(&directory))
            .unwrap_or_default();
        sort_newest_first(&mut jdks);
        jdks
    }

    fn has_java_on_path(&self) -> bool {
        let Some(java) = self.java_on_path() else {
            return false;
        };
        match &self.macos_stub {
            Some(stub) if stub.java == java => stub.runs_a_jdk(),
            _ => true,
        }
    }

    /// The first `java` on `PATH`.
    fn java_on_path(&self) -> Option<PathBuf> {
        self.path
            .iter()
            .map(|directory| directory.join(JAVA_EXECUTABLE))
            .find(|java| java.is_file())
    }
}

impl MacOsStub {
    /// Whether a JDK is installed for the stub to run.
    fn runs_a_jdk(&self) -> bool {
        self.installed_jdks
            .iter()
            .filter_map(|directory| std::fs::read_dir(directory).ok())
            .flat_map(|entries| entries.flatten())
            .any(|entry| jdk_home_in(&entry.path()).is_some())
    }

    /// The JDKs installed for the stub, the newest release first.
    fn jdks(&self) -> Vec<InstalledJdk> {
        let mut jdks: Vec<InstalledJdk> = self
            .installed_jdks
            .iter()
            .flat_map(|directory| jdks_in(directory))
            .collect();
        sort_newest_first(&mut jdks);
        jdks
    }
}

/// The JDKs directly in `directory`, each a JDK home or a macOS bundle.
fn jdks_in(directory: &Path) -> Vec<InstalledJdk> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let home = jdk_home_in(&entry.path())?;
            let release = feature_release(&home)?;
            Some(InstalledJdk { home, release })
        })
        .collect()
}

fn sort_newest_first(jdks: &mut [InstalledJdk]) {
    jdks.sort_by(|first, second| {
        second
            .release
            .cmp(&first.release)
            .then_with(|| first.home.cmp(&second.home))
    });
}

/// The JDK home in `directory`: itself, or its macOS bundle's
/// `Contents/Home`, whichever holds `bin/java`.
pub fn jdk_home_in(directory: &Path) -> Option<PathBuf> {
    [
        directory.to_path_buf(),
        directory.join("Contents").join("Home"),
    ]
    .into_iter()
    .find(|home| home.join("bin").join(JAVA_EXECUTABLE).is_file())
}

/// A JDK's feature release, from its `release` file's `JAVA_VERSION`
/// (`"21.0.5"` is 21, `"1.8.0_442"` is 8).
pub fn feature_release(home: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(home.join("release")).ok()?;
    let version = text.lines().find_map(|line| {
        let value = line.strip_prefix("JAVA_VERSION=")?;
        Some(value.trim().trim_matches('"').to_owned())
    })?;
    let mut parts = version.split(['.', '_', '+', '-']);
    let first: u32 = parts.next()?.parse().ok()?;
    if first == 1 {
        return parts.next()?.parse().ok();
    }
    Some(first)
}

#[cfg(test)]
pub(crate) mod test_jdks {
    use super::JAVA_EXECUTABLE;
    use std::path::{Path, PathBuf};

    /// A fake JDK at `directory` (`bin/java`, a `release` file).
    pub(crate) fn fake_jdk(directory: &Path, version: &str) {
        std::fs::create_dir_all(directory.join("bin")).unwrap();
        std::fs::write(directory.join("bin").join(JAVA_EXECUTABLE), "").unwrap();
        std::fs::write(
            directory.join("release"),
            format!("IMPLEMENTOR=\"Someone\"\nJAVA_VERSION=\"{version}\"\n"),
        )
        .unwrap();
    }

    pub(crate) fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("kotlin-analyzer-jdk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }
}

#[cfg(test)]
mod tests {
    use super::test_jdks::{fake_jdk, scratch};
    use super::*;

    #[test]
    fn java_home_comes_first_then_path_then_the_newest_downloaded_jdk() {
        let root = scratch("order");
        let home = root.join("user");
        fake_jdk(&home.join(".jdks/temurin-17.0.9"), "17.0.9");
        fake_jdk(&home.join(".jdks/zulu-21.0.5/Contents/Home"), "21.0.5");
        fake_jdk(&home.join(".jdks/corretto-1.8.0"), "1.8.0_442");
        // Not a JDK: no `bin/java`.
        std::fs::create_dir_all(home.join(".jdks/.kotlin-analyzer-download")).unwrap();
        fake_jdk(&root.join("java-home"), "11.0.2");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(root.join("bin").join(JAVA_EXECUTABLE), "").unwrap();

        let downloaded_only = JavaEnvironment {
            java_home: Some(root.join("no-such-jdk")),
            path: vec![root.join("empty")],
            home: Some(home.clone()),
            macos_stub: None,
        };
        assert_eq!(
            downloaded_only.runtime(),
            Some(JavaRuntime::Downloaded(
                home.join(".jdks/zulu-21.0.5/Contents/Home")
            ))
        );
        let releases: Vec<u32> = downloaded_only
            .downloaded_jdks()
            .iter()
            .map(|jdk| jdk.release)
            .collect();
        assert_eq!(releases, [21, 17, 8]);

        let on_path = JavaEnvironment {
            path: vec![root.join("empty"), root.join("bin")],
            ..downloaded_only.clone()
        };
        assert_eq!(on_path.runtime(), Some(JavaRuntime::OnPath));

        let java_home = JavaEnvironment {
            java_home: Some(root.join("java-home")),
            ..on_path.clone()
        };
        assert_eq!(
            java_home.runtime(),
            Some(JavaRuntime::JavaHome(root.join("java-home")))
        );
        assert_eq!(
            java_home.runtime().unwrap().java_home_to_set(),
            None,
            "a program inherits JAVA_HOME"
        );
        assert_eq!(
            downloaded_only.runtime().unwrap().java_home_to_set(),
            Some(home.join(".jdks/zulu-21.0.5/Contents/Home").as_path())
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn macos_java_stub_counts_only_with_an_installed_jdk() {
        let root = scratch("stub");
        let stub = root.join("usr").join("bin").join(JAVA_EXECUTABLE);
        std::fs::create_dir_all(root.join("usr").join("bin")).unwrap();
        std::fs::write(&stub, "").unwrap();
        let stub_only = JavaEnvironment {
            java_home: None,
            path: vec![root.join("usr").join("bin")],
            home: Some(root.join("user")),
            macos_stub: Some(MacOsStub {
                java: stub.clone(),
                installed_jdks: vec![root.join("JavaVirtualMachines")],
            }),
        };
        assert_eq!(stub_only.runtime(), None);
        fake_jdk(
            &root.join("JavaVirtualMachines/temurin-21.jdk/Contents/Home"),
            "21.0.5",
        );
        assert_eq!(stub_only.runtime(), Some(JavaRuntime::OnPath));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_jdk_a_program_cannot_run_on_gives_way_to_an_installed_one_it_can() {
        let root = scratch("within");
        let home = root.join("user");
        fake_jdk(&root.join("java-home"), "25.0.1");
        fake_jdk(&home.join(".jdks/temurin-17.0.9"), "17.0.9");
        fake_jdk(&home.join(".jdks/temurin-21.0.5"), "21.0.5");
        fake_jdk(
            &root.join("JavaVirtualMachines/zulu-19.jdk/Contents/Home"),
            "19.0.2",
        );
        let environment = JavaEnvironment {
            java_home: Some(root.join("java-home")),
            path: Vec::new(),
            home: Some(home.clone()),
            macos_stub: Some(MacOsStub {
                java: root.join("no-stub"),
                installed_jdks: vec![root.join("JavaVirtualMachines")],
            }),
        };
        let up_to_19 = Releases {
            oldest: 8,
            newest: 19,
        };
        let chosen = environment.runtime_within(up_to_19).unwrap();
        assert_eq!(
            chosen,
            JavaRuntime::Chosen(root.join("JavaVirtualMachines/zulu-19.jdk/Contents/Home")),
            "the newest installed JDK the program runs on"
        );
        assert_eq!(chosen.java_home_to_set(), chosen.home());

        let up_to_25 = Releases {
            oldest: 17,
            newest: 25,
        };
        assert_eq!(
            environment.runtime_within(up_to_25),
            Some(JavaRuntime::JavaHome(root.join("java-home"))),
            "JAVA_HOME's JDK runs it"
        );

        let only_9 = Releases {
            oldest: 9,
            newest: 9,
        };
        assert_eq!(
            environment.runtime_within(only_9),
            Some(JavaRuntime::JavaHome(root.join("java-home"))),
            "nothing fits: the usual JDK, and the program says what it needs"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn java_on_the_path_is_followed_to_its_jdk_for_its_release() {
        let root = scratch("on-path");
        let home = root.join("user");
        fake_jdk(&root.join("jdk-25"), "25.0.1");
        fake_jdk(&home.join(".jdks/temurin-17.0.9"), "17.0.9");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::os::unix::fs::symlink(
            root.join("jdk-25/bin").join(JAVA_EXECUTABLE),
            root.join("bin").join(JAVA_EXECUTABLE),
        )
        .unwrap();
        let environment = JavaEnvironment {
            java_home: None,
            path: vec![root.join("bin")],
            home: Some(home.clone()),
            macos_stub: None,
        };
        let up_to_19 = Releases {
            oldest: 8,
            newest: 19,
        };
        assert_eq!(
            environment.runtime_within(up_to_19),
            Some(JavaRuntime::Chosen(home.join(".jdks/temurin-17.0.9")))
        );
        let up_to_25 = Releases {
            oldest: 17,
            newest: 25,
        };
        assert_eq!(
            environment.runtime_within(up_to_25),
            Some(JavaRuntime::OnPath)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_jdk_anywhere_is_none() {
        let root = scratch("none");
        let nothing = JavaEnvironment {
            java_home: None,
            path: vec![root.join("bin")],
            home: Some(root.join("user")),
            macos_stub: None,
        };
        assert_eq!(nothing.runtime(), None);
        assert_eq!(JavaEnvironment::default().runtime(), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}

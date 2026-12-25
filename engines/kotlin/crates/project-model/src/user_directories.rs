//! The user's directories as this system names them: their home (which
//! holds `.jdks`) and where per-user caches go.

use std::ffi::OsString;
use std::path::PathBuf;

/// Which conventions the environment's variables follow.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum System {
    /// macOS and Linux: `HOME`, `XDG_CACHE_HOME`.
    Unix,
    /// `USERPROFILE`, `LOCALAPPDATA`.
    Windows,
}

impl System {
    const HOST: System = if cfg!(windows) {
        System::Windows
    } else {
        System::Unix
    };
}

/// The user's home directory.
pub fn home() -> Option<PathBuf> {
    home_in(System::HOST, &variable)
}

/// The directory per-user caches go in: `XDG_CACHE_HOME`, else
/// `~/.cache`; on Windows `%LOCALAPPDATA%`, else `AppData\Local` under the
/// home directory.
pub fn cache() -> Option<PathBuf> {
    cache_in(System::HOST, &variable)
}

fn variable(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

fn home_in(system: System, variable: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    match system {
        System::Unix => variable("HOME"),
        System::Windows => variable("USERPROFILE").or_else(|| variable("HOME")),
    }
    .map(PathBuf::from)
}

fn cache_in(system: System, variable: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    match system {
        System::Unix => variable("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| home_in(system, variable).map(|home| home.join(".cache"))),
        System::Windows => variable("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| home_in(system, variable).map(|home| home.join("AppData").join("Local"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(known, _)| known == name)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[test]
    fn unix_caches_go_to_xdg_cache_home_else_under_home() {
        let both = environment(&[("HOME", "/home/me"), ("XDG_CACHE_HOME", "/var/cache/me")]);
        assert_eq!(
            cache_in(System::Unix, &both),
            Some(PathBuf::from("/var/cache/me"))
        );
        let home_only = environment(&[("HOME", "/home/me")]);
        assert_eq!(
            cache_in(System::Unix, &home_only),
            Some(PathBuf::from("/home/me/.cache"))
        );
        assert_eq!(
            home_in(System::Unix, &home_only),
            Some(PathBuf::from("/home/me"))
        );
        assert_eq!(cache_in(System::Unix, &environment(&[])), None);
    }

    #[test]
    fn windows_caches_go_to_local_app_data_and_home_is_the_profile() {
        let windows = environment(&[
            ("USERPROFILE", r"C:\Users\me"),
            ("LOCALAPPDATA", r"C:\Users\me\AppData\Local"),
            // Set by Git Bash; the profile wins.
            ("HOME", "/c/Users/me"),
        ]);
        assert_eq!(
            home_in(System::Windows, &windows),
            Some(PathBuf::from(r"C:\Users\me"))
        );
        assert_eq!(
            cache_in(System::Windows, &windows),
            Some(PathBuf::from(r"C:\Users\me\AppData\Local"))
        );
        let profile_only = environment(&[("USERPROFILE", r"C:\Users\me")]);
        assert_eq!(
            cache_in(System::Windows, &profile_only),
            Some(PathBuf::from(r"C:\Users\me").join("AppData").join("Local"))
        );
        // The Unix conventions don't apply there.
        let xdg_only = environment(&[("XDG_CACHE_HOME", "/var/cache/me")]);
        assert_eq!(cache_in(System::Windows, &xdg_only), None);
    }
}

//! The sockets agents and the language server talk over: Unix-domain
//! sockets — on Windows too (10 1803 and later have them), through
//! `uds_windows`, as `std` has them for Unix only.

#[cfg(unix)]
pub(crate) use std::os::unix::net::{UnixListener as Listener, UnixStream as Stream};
#[cfg(windows)]
pub(crate) use uds_windows::{UnixListener as Listener, UnixStream as Stream};

/// Lets only this user into the sockets' `directory`. On Windows, a
/// directory under the user's profile (the cache's) is theirs already.
pub(crate) fn restrict_directory(directory: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = directory;
}

/// Lets only this user connect to the socket at `path`.
pub(crate) fn restrict_socket(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

//! Locating the Roder binary.

use rumomail_core::config::AiConfig;
use std::path::{Path, PathBuf};

/// Resolve the `roder` executable: the configured path if set, otherwise
/// `~/.local/bin/roder` (where Roder's installer puts it), otherwise the
/// first `roder` on `$PATH`. Returns `None` if nothing executable is found.
///
/// GUI apps launched from Finder get a minimal `$PATH`, which is why the
/// installer location is checked explicitly.
pub fn find_roder(config: &AiConfig) -> Option<PathBuf> {
    find_roder_in(
        config.roder_path.as_deref(),
        std::env::home_dir().as_deref(),
        std::env::var_os("PATH")
            .as_deref()
            .map(std::env::split_paths)
            .into_iter()
            .flatten(),
    )
}

/// Testable core of [`find_roder`].
pub fn find_roder_in(
    configured: Option<&Path>,
    home: Option<&Path>,
    path_dirs: impl IntoIterator<Item = PathBuf>,
) -> Option<PathBuf> {
    if let Some(explicit) = configured {
        // An explicit setting is authoritative: do not silently fall back to
        // a different binary if it is wrong.
        return is_executable(explicit).then(|| explicit.to_path_buf());
    }
    let installer = home.map(|h| h.join(".local").join("bin").join("roder"));
    installer
        .into_iter()
        .chain(path_dirs.into_iter().map(|dir| dir.join("roder")))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_exe(path: &Path, executable: bool) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    #[test]
    fn prefers_configured_then_installer_then_path() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let installer = home.join(".local/bin/roder");
        let on_path_dir = dir.path().join("bin");
        let on_path = on_path_dir.join("roder");
        let custom = dir.path().join("custom/roder");
        make_exe(&on_path, true);

        // Only on PATH.
        let found = find_roder_in(
            None,
            Some(&home),
            vec![dir.path().join("empty"), on_path_dir.clone()],
        );
        assert_eq!(found.as_deref(), Some(on_path.as_path()));

        // Installer location wins over PATH.
        make_exe(&installer, true);
        let found = find_roder_in(None, Some(&home), vec![on_path_dir.clone()]);
        assert_eq!(found.as_deref(), Some(installer.as_path()));

        // Explicit configuration wins over both.
        make_exe(&custom, true);
        let found = find_roder_in(Some(&custom), Some(&home), vec![on_path_dir.clone()]);
        assert_eq!(found.as_deref(), Some(custom.as_path()));
    }

    #[test]
    fn a_wrong_configured_path_does_not_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let on_path_dir = dir.path().join("bin");
        make_exe(&on_path_dir.join("roder"), true);
        let missing = dir.path().join("nope/roder");
        assert_eq!(find_roder_in(Some(&missing), None, vec![on_path_dir]), None);
    }

    #[test]
    fn skips_non_executables_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        make_exe(&a.join("roder"), false);
        std::fs::create_dir_all(b.join("roder")).unwrap();
        assert_eq!(find_roder_in(None, None, vec![a.clone(), b.clone()]), None);
        let c = dir.path().join("c");
        make_exe(&c.join("roder"), true);
        assert_eq!(
            find_roder_in(None, None, vec![a, b, c.clone()]),
            Some(c.join("roder"))
        );
    }
}

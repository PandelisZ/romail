//! Locating the Roder binary.

use rumomail_core::config::AiConfig;
use std::path::{Path, PathBuf};

/// Resolve the `roder` executable: the configured path if set, otherwise the
/// one built into RumoMail.app ([`bundled_roder`]), otherwise
/// `~/.local/bin/roder` (where Roder's installer puts it), otherwise the
/// first `roder` on `$PATH`. Returns `None` if nothing executable is found.
///
/// GUI apps launched from Finder get a minimal `$PATH`, which is why the
/// installer location is checked explicitly.
pub fn find_roder(config: &AiConfig) -> Option<PathBuf> {
    find_roder_in(
        config.roder_path.as_deref(),
        bundled_roder(),
        std::env::home_dir().as_deref(),
        std::env::var_os("PATH")
            .as_deref()
            .map(std::env::split_paths)
            .into_iter()
            .flatten(),
    )
}

/// The Roder release built into the bundle this process runs from
/// (`Contents/Helpers/roder`, put there by `scripts/bundle.sh`).
pub fn bundled_roder() -> Option<PathBuf> {
    bundled_roder_of(&std::env::current_exe().ok()?)
}

fn bundled_roder_of(exe: &Path) -> Option<PathBuf> {
    let exe = exe.canonicalize().ok()?;
    let contents = exe.parent()?.parent()?;
    let roder = contents.join("Helpers").join("roder");
    (contents.file_name()? == "Contents" && is_executable(&roder)).then_some(roder)
}

/// What to type in a terminal to sign `binary` in to `provider`: a Roder
/// inside RumoMail.app is not on the user's `$PATH`.
pub fn login_command(binary: &Path, provider: &str) -> String {
    if bundled_roder().as_deref() == Some(binary) {
        format!("\"{}\" auth login {provider}", binary.display())
    } else {
        format!("roder auth login {provider}")
    }
}

/// Testable core of [`find_roder`].
pub fn find_roder_in(
    configured: Option<&Path>,
    bundled: Option<PathBuf>,
    home: Option<&Path>,
    path_dirs: impl IntoIterator<Item = PathBuf>,
) -> Option<PathBuf> {
    if let Some(explicit) = configured {
        // An explicit setting is authoritative: do not silently fall back to
        // a different binary if it is wrong.
        return is_executable(explicit).then(|| explicit.to_path_buf());
    }
    let installer = home.map(|h| h.join(".local").join("bin").join("roder"));
    bundled
        .into_iter()
        .chain(installer)
        .chain(path_dirs.into_iter().map(|dir| dir.join("roder")))
        .find(|candidate| is_executable(candidate))
}

/// A command line program of the user's: on the `PATH`, or where the usual
/// installers put it.
pub(crate) fn find_program(
    name: &str,
    path: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let on_path = path.map(std::env::split_paths).into_iter().flatten();
    let in_home = home.into_iter().flat_map(|home| {
        // The newest Node first, as far as names tell.
        let mut node: Vec<PathBuf> = std::fs::read_dir(home.join(".nvm/versions/node"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|version| version.path().join("bin"))
            .collect();
        node.sort();
        [
            ".local/bin",
            ".claude/local",
            ".npm-global/bin",
            ".bun/bin",
            ".volta/bin",
        ]
        .map(|dir| home.join(dir))
        .into_iter()
        .chain(node.into_iter().rev())
    });
    let shared = ["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from);
    on_path
        .chain(in_home)
        .chain(shared)
        // A relative entry would run whatever is in the current folder.
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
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
            None,
            Some(&home),
            vec![dir.path().join("empty"), on_path_dir.clone()],
        );
        assert_eq!(found.as_deref(), Some(on_path.as_path()));

        // Installer location wins over PATH.
        make_exe(&installer, true);
        let found = find_roder_in(None, None, Some(&home), vec![on_path_dir.clone()]);
        assert_eq!(found.as_deref(), Some(installer.as_path()));

        // Explicit configuration wins over both.
        make_exe(&custom, true);
        let found = find_roder_in(Some(&custom), None, Some(&home), vec![on_path_dir.clone()]);
        assert_eq!(found.as_deref(), Some(custom.as_path()));
    }

    #[test]
    fn the_roder_in_the_bundle_comes_before_an_installed_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let exe = root.join("RumoMail.app/Contents/MacOS/rumomail");
        let roder = root.join("RumoMail.app/Contents/Helpers/roder");
        make_exe(&exe, true);
        assert_eq!(bundled_roder_of(&exe), None);
        make_exe(&roder, true);
        assert_eq!(bundled_roder_of(&exe), Some(roder.clone()));
        // Only a bundle has one.
        let plain = root.join("target/release/rumomail");
        make_exe(&plain, true);
        make_exe(&root.join("target/Helpers/roder"), true);
        assert_eq!(bundled_roder_of(&plain), None);

        let home = root.join("home");
        make_exe(&home.join(".local/bin/roder"), true);
        let custom = root.join("custom/roder");
        make_exe(&custom, true);
        let find = |configured| find_roder_in(configured, Some(roder.clone()), Some(&home), []);
        assert_eq!(find(None), Some(roder.clone()));
        assert_eq!(find(Some(custom.as_path())), Some(custom.clone()));
    }

    #[test]
    fn a_wrong_configured_path_does_not_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let on_path_dir = dir.path().join("bin");
        make_exe(&on_path_dir.join("roder"), true);
        let missing = dir.path().join("nope/roder");
        assert_eq!(
            find_roder_in(Some(&missing), None, None, vec![on_path_dir]),
            None
        );
    }

    #[test]
    fn skips_non_executables_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        make_exe(&a.join("roder"), false);
        std::fs::create_dir_all(b.join("roder")).unwrap();
        assert_eq!(
            find_roder_in(None, None, None, vec![a.clone(), b.clone()]),
            None
        );
        let c = dir.path().join("c");
        make_exe(&c.join("roder"), true);
        assert_eq!(
            find_roder_in(None, None, None, vec![a, b, c.clone()]),
            Some(c.join("roder"))
        );
    }
}

//! Per-canvas workspace folders: where the agent's shell commands start and
//! where files it makes live.
//!
//! Guardrail 5 (verbatim in `rumomail_core::canvas::GUARDRAILS[4]`): shell
//! commands run with the working directory set to a per-canvas workspace
//! folder under RumoMail's data directory; the agent's file tools are scoped
//! to it.
//!
//! * Path: `Paths::canvas_workspaces_dir()/<doc-id>/` (0700). Doc ids are
//!   `brief-YYYY-MM-DD` / `page-<hex>` and are validated here, so a path can
//!   never escape the workspaces dir.
//! * Deleting a document moves its workspace to the Trash through the
//!   handler the app installs (`CanvasEngine::set_trash`, macOS
//!   `NSFileManager trashItemAtURL` via `rumomail-platform`); without one it
//!   moves to `canvas/deleted/`. It is never unlinked.
//! * Hardening (verified, `agent::roder::sandbox_profile`): Roder runs under
//!   `sandbox-exec` with a profile that denies reading and writing RumoMail's
//!   data directories except the workspaces and the private runtime folder,
//!   so a shell command cannot read the mail cache. The Keychain is not
//!   denied (Roder's own provider sign-in may live there); RumoMail's Keychain
//!   items trust RumoMail's signature, so the profile also refuses to run or
//!   read RumoMail's own code, to launch anything through LaunchServices or
//!   `launchctl`, and to reach the pasteboard (auto-copied one-time codes).
//!   Keychain items are scoped to the data directory
//!   (`rumomail_core::config::Paths::keychain_service`) and real Google
//!   sign-ins are only sent to Google's endpoints (`rumomail-gmail`).

use crate::doc::DocId;
use rumomail_core::{Error, Result};
use std::path::{Path, PathBuf};

/// The workspace folder of `doc` (not created).
pub fn workspace_dir(root: &Path, doc: &DocId) -> Result<PathBuf> {
    let id = doc.as_str();
    let ok = (1..=64).contains(&id.len())
        && (id.starts_with("brief-") || id.starts_with("page-"))
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !ok {
        return Err(Error::invalid(format!("not a canvas document id: {id:?}")));
    }
    Ok(root.join(id))
}

/// Create the folder (0700) if missing and return it.
pub fn ensure_workspace(root: &Path, doc: &DocId) -> Result<PathBuf> {
    let dir = workspace_dir(root, doc)?;
    std::fs::create_dir_all(&dir).map_err(|e| Error::Storage(format!("canvas workspace: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [root, dir.as_path()] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| Error::Storage(format!("canvas workspace: {e}")))?;
        }
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_paths_cannot_escape_the_root() {
        let root = tempfile::tempdir().unwrap();
        let ok = ensure_workspace(root.path(), &DocId("brief-2026-12-19".into())).unwrap();
        assert!(ok.starts_with(root.path()) && ok.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&ok).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        for bad in [
            "../etc",
            "brief-../../x",
            "page-a/b",
            "",
            "notes",
            "brief-\u{0}",
        ] {
            assert!(
                workspace_dir(root.path(), &DocId(bad.into())).is_err(),
                "{bad:?}"
            );
        }
    }
}

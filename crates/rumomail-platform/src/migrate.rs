//! The one-time steps of the update from Romail 0.2.x to RumoMail: what
//! macOS keeps per bundle name, bundle path or bundle identifier, which the
//! rename changed. (Data in the data folder and the Keychain needs no step
//! here: the folder kept its name, `rumomail_core::config::LEGACY_DATA_FOLDER`,
//! and old Keychain items are read once and copied, `rumomail_core::keychain`.)
//!
//! 1. **The bundle's name.** Sparkle installs an update in place of the
//!    running bundle, so a Romail 0.2.x install becomes RumoMail at
//!    `/Applications/Romail.app`. On its first launch from there, RumoMail
//!    renames itself to `RumoMail.app` in the same folder (only when that
//!    name is free and the folder is writable; otherwise it stays) and
//!    relaunches from the new path: [`rename_running_bundle`].
//! 2. **Preferences.** NSUserDefaults is per bundle identifier. Everything
//!    in Romail's domain (`sh.roder.romail`: Sparkle's schedule and skipped
//!    version, AppKit's panel folders) is copied once into RumoMail's
//!    (`com.rumomail.app`), never overwriting a key RumoMail already has:
//!    [`migrate_preferences`].
//! 3. **MCP clients.** Agents connected through the stdio bridge start
//!    `/Applications/Romail.app/Contents/MacOS/romail-mcp`, which no longer
//!    exists. The configuration files of the clients Settings > Agents
//!    (MCP) has snippets for are checked once per bridge location, and
//!    exactly that path (as a quoted string) is replaced by the current
//!    bridge's path; nothing else in the file changes, and a file that would
//!    no longer parse is left alone: [`rewrite_agent_configs`]. The bridge
//!    still reads `ROMAIL_MCP_URL` / `ROMAIL_MCP_TOKEN`, and the token is
//!    unchanged, so those clients need nothing else. HTTP clients
//!    (`http://127.0.0.1:47800/mcp` + the token) need nothing at all.
//!
//! See `docs/RENAME.md` for what a user sees.

use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// 1. The bundle's name
// ---------------------------------------------------------------------------

/// File name of the bundle Romail 0.2.x was installed as.
pub const LEGACY_BUNDLE_FILE_NAME: &str = "Romail.app";
/// File name of the bundle now.
pub const BUNDLE_FILE_NAME: &str = "RumoMail.app";

/// What [`rename_bundle`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BundleRename {
    /// Not a `Romail.app` (or running translocated / from a disk image).
    NotNeeded,
    /// Renamed; relaunch from `to`.
    Renamed { from: PathBuf, to: PathBuf },
    /// A `Romail.app` that stays where it is, and why.
    Kept { reason: String },
}

/// The path `bundle` should be renamed to: `<same folder>/RumoMail.app`
/// when `bundle` is a `Romail.app` that may be moved. `None` for any other
/// name (a bundle the user renamed keeps its name) and for a translocated
/// copy (Gatekeeper runs quarantined apps from a random read-only path).
pub fn rename_target(bundle: &Path) -> Option<PathBuf> {
    let name = bundle.file_name()?.to_str()?;
    if !name.eq_ignore_ascii_case(LEGACY_BUNDLE_FILE_NAME) {
        return None;
    }
    let text = bundle.to_string_lossy();
    if text.contains("/AppTranslocation/") || text.starts_with("/Volumes/") {
        return None;
    }
    Some(bundle.with_file_name(BUNDLE_FILE_NAME))
}

/// Rename `bundle` (a `Romail.app`) to `RumoMail.app` next to it, if that
/// name is free. Never replaces anything.
pub fn rename_bundle(bundle: &Path) -> BundleRename {
    let Some(target) = rename_target(bundle) else {
        return BundleRename::NotNeeded;
    };
    if std::fs::symlink_metadata(&target).is_ok() {
        return BundleRename::Kept {
            reason: format!("{} already exists", target.display()),
        };
    }
    match std::fs::rename(bundle, &target) {
        Ok(()) => BundleRename::Renamed {
            from: bundle.to_path_buf(),
            to: target,
        },
        Err(error) => BundleRename::Kept {
            reason: format!("cannot rename it ({error})"),
        },
    }
}

/// Open `bundle` once this process has exited (a detached `/bin/sh` waits
/// for this pid, then runs `open`).
pub fn relaunch_after_exit(bundle: &Path) -> std::io::Result<()> {
    std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("while kill -0 \"$1\" 2>/dev/null; do sleep 0.1; done; exec /usr/bin/open \"$2\"")
        .arg("rumomail-relaunch")
        .arg(std::process::id().to_string())
        .arg(bundle)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// The path of the `.app` this process runs from, if any.
pub fn running_bundle() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let path = objc2_foundation::NSBundle::mainBundle()
            .bundlePath()
            .to_string();
        let path = PathBuf::from(path);
        path.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
            .then_some(path)
    }
    #[cfg(not(target_os = "macos"))]
    None
}

/// Step 1 for the running app: when it runs as `Romail.app`, rename it and
/// arrange the relaunch. Returns `true` when the caller must exit now
/// (before it opens any window or file); the relaunched process starts from
/// `RumoMail.app`. Call first thing in `main`, before anything reads the
/// bundle.
pub fn rename_running_bundle() -> bool {
    let Some(bundle) = running_bundle() else {
        return false;
    };
    match rename_bundle(&bundle) {
        BundleRename::NotNeeded => false,
        BundleRename::Kept { reason } => {
            eprintln!(
                "rumomail: staying at {} ({reason}); rename it to {BUNDLE_FILE_NAME} yourself if you like",
                bundle.display()
            );
            false
        }
        BundleRename::Renamed { from, to } => match relaunch_after_exit(&to) {
            Ok(()) => {
                eprintln!(
                    "rumomail: renamed {} to {}; relaunching",
                    from.display(),
                    to.display()
                );
                true
            }
            Err(error) => {
                // Without a relaunch, carry on from the renamed bundle's
                // old path: put the name back so nothing is missing.
                let _ = std::fs::rename(&to, &from);
                eprintln!(
                    "rumomail: could not relaunch after renaming ({error}); kept the old name"
                );
                false
            }
        },
    }
}

/// Whether this process is the RumoMail app bundle itself
/// ([`rumomail_core::platform::BUNDLE_ID`]), not a test, the updater
/// harness or another bundle.
pub fn is_rumomail_bundle() -> bool {
    #[cfg(target_os = "macos")]
    {
        running_bundle().is_some()
            && objc2_foundation::NSBundle::mainBundle()
                .bundleIdentifier()
                .is_some_and(|id| id.to_string() == rumomail_core::platform::BUNDLE_ID)
    }
    #[cfg(not(target_os = "macos"))]
    false
}

/// Steps 2 (preferences) and the default mail app, for the app at launch:
/// before Sparkle starts, so it sees the schedule Romail had. Cheap after
/// the first time (one preferences read). No-op outside the RumoMail
/// bundle.
pub fn migrate_app_at_launch() {
    if !is_rumomail_bundle() {
        return;
    }
    let result = migrate_preferences(
        rumomail_core::platform::LEGACY_BUNDLE_ID,
        rumomail_core::platform::BUNDLE_ID,
    );
    if let PreferencesMigration::Copied { keys } = result {
        tracing::info!(keys, "migrate: copied Romail's preferences");
    }
}

/// The update left `mailto:` with Romail's old bundle identifier, which no
/// installed app has any more: give it back to RumoMail, since that is what
/// the user chose. Returns whether RumoMail asked to become the handler.
/// Blocking Launch Services calls: call off the UI thread.
pub fn restore_default_mail_app() -> bool {
    if !is_rumomail_bundle() {
        return false;
    }
    let legacy = rumomail_core::platform::LEGACY_BUNDLE_ID;
    let was_romail = crate::mail_handler::default_handler_bundle_id()
        .is_some_and(|id| id.eq_ignore_ascii_case(legacy));
    if !was_romail || crate::mail_handler::bundle_installed(legacy) {
        return false;
    }
    match crate::mail_handler::make_default() {
        Ok(()) => {
            tracing::info!("migrate: RumoMail is the default mail app again (Romail was)");
            true
        }
        Err(error) => {
            tracing::warn!(%error, "migrate: could not make RumoMail the default mail app");
            false
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Preferences
// ---------------------------------------------------------------------------

/// Set in RumoMail's preferences once Romail's have been copied.
pub const PREFERENCES_MIGRATED_KEY: &str = "RumoMailMigratedFromRomail";

/// What [`migrate_preferences`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreferencesMigration {
    /// Done on an earlier launch.
    AlreadyDone,
    /// Copied this many keys (0 when Romail never wrote any).
    Copied { keys: usize },
    /// Off macOS.
    Unavailable,
}

/// The keys of `legacy` to copy into a domain that has `current`: every key
/// the new domain does not have yet.
pub fn keys_to_copy<'a>(legacy: &'a [String], current: &[String]) -> Vec<&'a str> {
    legacy
        .iter()
        .filter(|key| !current.contains(key))
        .map(String::as_str)
        .collect()
}

/// Copy the preferences domain `legacy` into `current` once (see the
/// module documentation). The legacy domain is left as it is.
pub fn migrate_preferences(legacy: &str, current: &str) -> PreferencesMigration {
    #[cfg(target_os = "macos")]
    {
        prefs::migrate(legacy, current)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (legacy, current);
        PreferencesMigration::Unavailable
    }
}

/// A string in the preferences domain `domain` (`None` off macOS).
pub fn preference_string(domain: &str, key: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        prefs::string(domain, key)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (domain, key);
        None
    }
}

/// Set a string in the preferences domain `domain` (keeps its other keys).
pub fn set_preference_string(domain: &str, key: &str, value: &str) {
    #[cfg(target_os = "macos")]
    prefs::set_string(domain, key, value);
    #[cfg(not(target_os = "macos"))]
    let _ = (domain, key, value);
}

#[cfg(target_os = "macos")]
mod prefs {
    use super::{PREFERENCES_MIGRATED_KEY, PreferencesMigration, keys_to_copy};
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSDictionary, NSNumber, NSString, NSUserDefaults};

    type Domain = (Vec<Retained<NSString>>, Vec<Retained<AnyObject>>);

    fn read(defaults: &NSUserDefaults, name: &str) -> Domain {
        match defaults.persistentDomainForName(&NSString::from_str(name)) {
            Some(dictionary) => dictionary.to_vecs(),
            None => (Vec::new(), Vec::new()),
        }
    }

    fn write(
        defaults: &NSUserDefaults,
        name: &str,
        keys: &[Retained<NSString>],
        values: &[Retained<AnyObject>],
    ) {
        let keys: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
        let values: Vec<&AnyObject> = values.iter().map(|v| &**v).collect();
        let dictionary = NSDictionary::<NSString, AnyObject>::from_slices(&keys, &values);
        // SAFETY: the dictionary's keys are NSStrings and its values are
        // property-list objects read from another domain (or an NSNumber /
        // NSString made here), which is what a preferences domain holds.
        unsafe { defaults.setPersistentDomain_forName(&dictionary, &NSString::from_str(name)) };
    }

    pub fn migrate(legacy: &str, current: &str) -> PreferencesMigration {
        let defaults = NSUserDefaults::standardUserDefaults();
        let (mut keys, mut values) = read(&defaults, current);
        let names =
            |keys: &[Retained<NSString>]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        let current_names = names(&keys);
        if current_names.iter().any(|k| k == PREFERENCES_MIGRATED_KEY) {
            return PreferencesMigration::AlreadyDone;
        }
        let (old_keys, old_values) = read(&defaults, legacy);
        let old_names = names(&old_keys);
        let copy = keys_to_copy(&old_names, &current_names);
        for (index, name) in old_names.iter().enumerate() {
            if copy.contains(&name.as_str()) {
                keys.push(old_keys[index].clone());
                values.push(old_values[index].clone());
            }
        }
        keys.push(NSString::from_str(PREFERENCES_MIGRATED_KEY));
        values.push(Retained::into_super(Retained::into_super(
            Retained::into_super(NSNumber::new_bool(true)),
        )));
        write(&defaults, current, &keys, &values);
        PreferencesMigration::Copied { keys: copy.len() }
    }

    pub fn string(domain: &str, key: &str) -> Option<String> {
        let defaults = NSUserDefaults::standardUserDefaults();
        let dictionary = defaults.persistentDomainForName(&NSString::from_str(domain))?;
        let value = dictionary.objectForKey(&NSString::from_str(key))?;
        value.downcast_ref::<NSString>().map(|s| s.to_string())
    }

    pub fn set_string(domain: &str, key: &str, value: &str) {
        let defaults = NSUserDefaults::standardUserDefaults();
        let (mut keys, mut values) = read(&defaults, domain);
        let name = NSString::from_str(key);
        let value: Retained<AnyObject> =
            Retained::into_super(Retained::into_super(NSString::from_str(value)));
        match keys.iter().position(|k| **k == *name) {
            Some(index) => values[index] = value,
            None => {
                keys.push(name);
                values.push(value);
            }
        }
        write(&defaults, domain, &keys, &values);
    }
}

// ---------------------------------------------------------------------------
// 3. MCP clients
// ---------------------------------------------------------------------------

/// Where the bridge was inside a Romail 0.2.x bundle.
pub const LEGACY_BRIDGE_IN_BUNDLE: &str = "Contents/MacOS/romail-mcp";
/// Where the bridge is inside the bundle now.
pub const BRIDGE_IN_BUNDLE: &str = "Contents/MacOS/rumomail-mcp";
/// RumoMail's preferences key: the bridge path the agent configurations
/// were last checked for.
pub const AGENT_CONFIGS_CHECKED_KEY: &str = "RumoMailAgentConfigsCheckedFor";

/// The MCP client configuration files RumoMail offers snippets for, under
/// `home`: Claude Code (`~/.claude.json`), Claude Desktop, Codex, Roder,
/// Cursor.
pub fn agent_config_files(home: &Path) -> Vec<PathBuf> {
    vec![
        home.join(".claude.json"),
        home.join("Library/Application Support/Claude/claude_desktop_config.json"),
        home.join(".codex/config.toml"),
        home.join(".roder/config.toml"),
        home.join(".cursor/mcp.json"),
    ]
}

/// Bridge paths a Romail 0.2.x install may have handed out: the bridge in
/// a `Romail.app` in `/Applications`, `~/Applications`, or the folder the
/// running bundle is in.
pub fn legacy_bridge_paths(home: &Path, bundle: &Path) -> Vec<PathBuf> {
    let mut folders = vec![PathBuf::from("/Applications"), home.join("Applications")];
    if let Some(parent) = bundle.parent() {
        folders.push(parent.to_path_buf());
    }
    let mut paths: Vec<PathBuf> = folders
        .into_iter()
        .map(|folder| {
            folder
                .join(LEGACY_BUNDLE_FILE_NAME)
                .join(LEGACY_BRIDGE_IN_BUNDLE)
        })
        .collect();
    paths.dedup();
    paths
}

/// `text` with every quoted occurrence of an `old` path (`"…"` or `'…'`, as
/// JSON and TOML write them) replaced by `new`, and how many there were.
/// `None` when there is none. A longer path that merely starts with `old`
/// is not touched.
pub fn rewrite_paths(text: &str, old: &[String], new: &str) -> Option<(String, usize)> {
    let mut out = text.to_owned();
    let mut count = 0;
    for old in old {
        for quote in ['"', '\''] {
            let from = format!("{quote}{old}{quote}");
            let n = out.matches(&from).count();
            if n > 0 {
                out = out.replace(&from, &format!("{quote}{new}{quote}"));
                count += n;
            }
        }
    }
    (count > 0).then_some((out, count))
}

/// Whether `text` still parses as what `path`'s extension says.
fn parses(path: &Path, text: &str) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some("json") => serde_json::from_str::<serde_json::Value>(text).is_ok(),
        Some("toml") => toml::from_str::<toml::Table>(text).is_ok(),
        _ => false,
    }
}

/// Replace the old bridge paths in `files` by `bridge` (see the module
/// documentation). Old paths that still exist (a Romail 0.2.x copy still
/// installed there) are left alone. Returns the files changed and how many
/// paths each had. Writes atomically and keeps each file's permissions.
pub fn rewrite_agent_configs(
    files: &[PathBuf],
    legacy: &[PathBuf],
    bridge: &Path,
) -> Vec<(PathBuf, usize)> {
    let old: Vec<String> = legacy
        .iter()
        .filter(|path| !path.exists() && path.as_path() != bridge)
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    if old.is_empty() || !bridge.exists() {
        return Vec::new();
    }
    let new = bridge.to_string_lossy();
    let mut changed = Vec::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        let Some((rewritten, count)) = rewrite_paths(&text, &old, &new) else {
            continue;
        };
        if !parses(file, &text) || !parses(file, &rewritten) {
            tracing::warn!(file = %file.display(), "migrate: not rewriting an MCP client configuration that does not parse");
            continue;
        }
        match write_atomically(file, &rewritten) {
            Ok(()) => changed.push((file.clone(), count)),
            Err(error) => {
                tracing::warn!(file = %file.display(), %error, "migrate: could not update an MCP client configuration")
            }
        }
    }
    changed
}

fn write_atomically(file: &Path, text: &str) -> std::io::Result<()> {
    let permissions = std::fs::metadata(file)?.permissions();
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = file.with_file_name(format!(".{name}.rumomail-{}", std::process::id()));
    std::fs::write(&temp, text)?;
    std::fs::set_permissions(&temp, permissions)?;
    std::fs::rename(&temp, file).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

/// Step 3 for the running app, once per bridge location (remembered in
/// RumoMail's preferences). Blocking file work: call off the UI thread.
pub fn update_agent_configs_once(domain: &str) -> Vec<(PathBuf, usize)> {
    if !is_rumomail_bundle() {
        return Vec::new();
    }
    let (Some(bundle), Some(home)) = (running_bundle(), std::env::home_dir()) else {
        return Vec::new();
    };
    let bridge = bundle.join(BRIDGE_IN_BUNDLE);
    let marker = bridge.to_string_lossy().into_owned();
    if preference_string(domain, AGENT_CONFIGS_CHECKED_KEY).as_deref() == Some(marker.as_str()) {
        return Vec::new();
    }
    let changed = rewrite_agent_configs(
        &agent_config_files(&home),
        &legacy_bridge_paths(&home, &bundle),
        &bridge,
    );
    for (file, count) in &changed {
        tracing::info!(file = %file.display(), paths = count, "migrate: pointed an MCP client at RumoMail's bridge");
    }
    set_preference_string(domain, AGENT_CONFIGS_CHECKED_KEY, &marker);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_movable_romail_app_is_renamed() {
        assert_eq!(
            rename_target(Path::new("/Applications/Romail.app")),
            Some(PathBuf::from("/Applications/RumoMail.app"))
        );
        assert_eq!(
            rename_target(Path::new("/Users/a/Applications/romail.app")),
            Some(PathBuf::from("/Users/a/Applications/RumoMail.app"))
        );
        for keep in [
            "/Applications/RumoMail.app",
            "/Applications/Romail 2.app",
            "/private/var/folders/x/AppTranslocation/ABC/d/Romail.app",
            "/Volumes/RumoMail/Romail.app",
        ] {
            assert_eq!(rename_target(Path::new(keep)), None, "{keep}");
        }
    }

    #[test]
    fn renaming_never_replaces_a_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("Romail.app");
        std::fs::create_dir_all(old.join("Contents/MacOS")).unwrap();
        // The new name is taken: nothing moves.
        std::fs::create_dir(dir.path().join("RumoMail.app")).unwrap();
        assert!(matches!(rename_bundle(&old), BundleRename::Kept { .. }));
        assert!(old.join("Contents/MacOS").is_dir());
        // Free: renamed, contents intact.
        std::fs::remove_dir(dir.path().join("RumoMail.app")).unwrap();
        assert_eq!(
            rename_bundle(&old),
            BundleRename::Renamed {
                from: old.clone(),
                to: dir.path().join("RumoMail.app")
            }
        );
        assert!(!old.exists());
        assert!(dir.path().join("RumoMail.app/Contents/MacOS").is_dir());
    }

    #[test]
    fn preferences_copy_only_missing_keys() {
        let legacy = ["SULastCheckTime".to_owned(), "SUSkippedVersion".to_owned()];
        let current = ["SUSkippedVersion".to_owned()];
        assert_eq!(keys_to_copy(&legacy, &current), ["SULastCheckTime"]);
    }

    /// Against real (throw-away) preference domains, removed afterwards.
    #[cfg(target_os = "macos")]
    #[test]
    fn preferences_are_copied_once() {
        let id = format!("{}.{}", std::process::id(), uuid_like());
        let old = format!("com.rumomail.app.tests.{id}.old");
        let new = format!("com.rumomail.app.tests.{id}.new");
        set_preference_string(&old, "SUSkippedVersion", "0.2.5");
        set_preference_string(&old, "NSNavLastRootDirectory", "~/Downloads");
        set_preference_string(&new, "NSNavLastRootDirectory", "~/Desktop");
        let first = migrate_preferences(&old, &new);
        let second = migrate_preferences(&old, &new);
        let skipped = preference_string(&new, "SUSkippedVersion");
        let kept = preference_string(&new, "NSNavLastRootDirectory");
        let still_old = preference_string(&old, "SUSkippedVersion");
        // Through cfprefsd (as `defaults` does), then the files, so no
        // cached copy is written back later.
        let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
        for domain in [&old, &new] {
            defaults.removePersistentDomainForName(&objc2_foundation::NSString::from_str(domain));
            let _ = std::process::Command::new("/usr/bin/defaults")
                .args(["delete", domain])
                .stderr(std::process::Stdio::null())
                .status();
            if let Some(home) = std::env::home_dir() {
                let _ =
                    std::fs::remove_file(home.join(format!("Library/Preferences/{domain}.plist")));
            }
        }
        assert_eq!(first, PreferencesMigration::Copied { keys: 1 });
        assert_eq!(second, PreferencesMigration::AlreadyDone);
        assert_eq!(skipped.as_deref(), Some("0.2.5"));
        assert_eq!(kept.as_deref(), Some("~/Desktop"), "never overwritten");
        assert_eq!(still_old.as_deref(), Some("0.2.5"), "the old domain stays");
    }

    #[cfg(target_os = "macos")]
    fn uuid_like() -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        format!("{nanos:x}")
    }

    #[test]
    fn quoted_bridge_paths_are_rewritten_and_nothing_else() {
        let old = "/Applications/Romail.app/Contents/MacOS/romail-mcp".to_owned();
        let new = "/Applications/RumoMail.app/Contents/MacOS/rumomail-mcp";
        let json = r#"{"mcpServers":{"romail":{"command":"/Applications/Romail.app/Contents/MacOS/romail-mcp","args":[],"env":{"ROMAIL_MCP_TOKEN":"romail_mcp_x"}},"other":{"command":"/Applications/Romail.app/Contents/MacOS/romail-mcp-fork"}}}"#;
        let (out, n) = rewrite_paths(json, std::slice::from_ref(&old), new).unwrap();
        assert_eq!(n, 1);
        assert!(out.contains(&format!("\"command\":\"{new}\"")));
        // The server name, the token, the env names and a different
        // program stay exactly as they were.
        assert!(out.contains("\"romail\":") && out.contains("romail_mcp_x"));
        assert!(out.contains("ROMAIL_MCP_TOKEN") && out.contains("romail-mcp-fork"));
        let toml = "[mcp_servers.romail]\ncommand = '/Applications/Romail.app/Contents/MacOS/romail-mcp'\n";
        let (out, _) = rewrite_paths(toml, std::slice::from_ref(&old), new).unwrap();
        assert_eq!(out, format!("[mcp_servers.romail]\ncommand = '{new}'\n"));
        assert_eq!(rewrite_paths("{}", &[old], new), None);
    }

    #[test]
    fn agent_configs_are_updated_in_place() {
        let home = tempfile::tempdir().unwrap();
        let apps = home.path().join("Applications");
        let bundle = apps.join("RumoMail.app");
        let bridge = bundle.join(BRIDGE_IN_BUNDLE);
        std::fs::create_dir_all(bridge.parent().unwrap()).unwrap();
        std::fs::write(&bridge, "").unwrap();
        let old = apps.join("Romail.app").join(LEGACY_BRIDGE_IN_BUNDLE);
        let old_text = old.to_string_lossy();
        let claude = home.path().join(".claude.json");
        std::fs::write(
            &claude,
            format!(r#"{{"projects":{{}},"mcpServers":{{"romail":{{"type":"stdio","command":"{old_text}"}}}}}}"#),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o600)).unwrap();
        let codex = home.path().join(".codex/config.toml");
        std::fs::create_dir_all(codex.parent().unwrap()).unwrap();
        std::fs::write(
            &codex,
            format!("[mcp_servers.romail]\ncommand = \"{old_text}\"\n"),
        )
        .unwrap();
        // Not JSON: left alone even though it has the path.
        let cursor = home.path().join(".cursor/mcp.json");
        std::fs::create_dir_all(cursor.parent().unwrap()).unwrap();
        std::fs::write(
            &cursor,
            format!("// comment\n{{\"command\": \"{old_text}\"}}"),
        )
        .unwrap();

        let files = agent_config_files(home.path());
        let legacy = legacy_bridge_paths(home.path(), &bundle);
        let changed = rewrite_agent_configs(&files, &legacy, &bridge);
        assert_eq!(changed, vec![(claude.clone(), 1), (codex.clone(), 1)]);
        let text = std::fs::read_to_string(&claude).unwrap();
        assert!(text.contains(&*bridge.to_string_lossy()) && !text.contains(&*old_text));
        assert_eq!(
            std::fs::metadata(&claude).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            std::fs::read_to_string(&cursor)
                .unwrap()
                .contains(&*old_text)
        );
        // Nothing left over, and a second run changes nothing.
        assert!(rewrite_agent_configs(&files, &legacy, &bridge).is_empty());
        let leftovers: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".rumomail-"))
            .collect();
        assert!(leftovers.is_empty());

        // A Romail 0.2.x still installed at the old path: its bridge works,
        // so configurations pointing at it are left alone.
        std::fs::write(&claude, format!(r#"{{"command":"{old_text}"}}"#)).unwrap();
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, "").unwrap();
        assert!(rewrite_agent_configs(&files, &legacy, &bridge).is_empty());
    }
}

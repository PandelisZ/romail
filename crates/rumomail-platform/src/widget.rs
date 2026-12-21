//! The widget snapshot (requirement I): what the WidgetKit extension in
//! `apple/RumoMailWidget` shows.
//!
//! * [`build_snapshot`] (pure) turns accounts and their newest Inbox threads
//!   into a [`WidgetSnapshot`], stripping anything that looks like a one-time
//!   code.
//! * [`SnapshotWriter`] writes it atomically where the extension can read it
//!   and asks WidgetKit to reload the widget's timelines.
//!
//! ## Where the file goes
//!
//! The extension is sandboxed. It can read exactly two places (see
//! `PLATFORM.md` for how this was established):
//!
//! 1. the **App Group container** when the bundle was signed with a team
//!    (`scripts/bundle.sh --team-id`), which records the group id in the
//!    app's `Info.plist` under [`APP_GROUP_INFO_KEY`];
//! 2. otherwise the one file
//!    `~/Library/Application Support/Romail/widget-snapshot.json`, which the
//!    ad-hoc build's entitlements open read-only to the extension
//!    ([`fallback_snapshot_path`]; equal to
//!    `Paths::widget_snapshot_fallback()` of the default data directory).
//!
//! ## Reloading
//!
//! WidgetKit has no C or Objective-C API. The bundle carries a tiny Swift
//! library (`Contents/Frameworks/libRumoMailWidgetBridge.dylib`, built from
//! `apple/RumoMailWidgetBridge`) that exports one C function; it is loaded on
//! demand. Outside the bundle the reload is skipped and the extension picks
//! the new file up at its next timeline refresh.

use crate::otp::{Extractor, redact};
use rumomail_core::deeplink::DeepLink;
use rumomail_core::error::{Error, Result};
use rumomail_core::ids::ThreadId;
use rumomail_core::model::{Account, ThreadSummary};
use rumomail_core::otp::{OneTimeCodeScanner, OtpInput};
use rumomail_core::platform::{
    WIDGET_KIND, WIDGET_SNAPSHOT_FILE, WIDGET_SNAPSHOT_VERSION, WidgetAccount, WidgetSnapshot,
    WidgetThread, WidgetWriter,
};
use rumomail_core::time::Timestamp;
use std::path::{Path, PathBuf};

/// `Info.plist` key under which `scripts/bundle.sh` records the App Group
/// identifier (`<TEAMID>.com.rumomail.app`) of a team-signed build.
pub const APP_GROUP_INFO_KEY: &str = "RumoMailAppGroup";

/// Field caps, in characters. The widget truncates visually anyway; the caps
/// keep the file small and bound what untrusted mail can put into it.
pub const MAX_SENDER_CHARS: usize = 60;
pub const MAX_SUBJECT_CHARS: usize = 120;
pub const MAX_SNIPPET_CHARS: usize = 160;

/// One account's contribution to the snapshot.
#[derive(Clone, Copy, Debug)]
pub struct AccountFeed<'a> {
    pub account: &'a Account,
    /// Unread threads in the Inbox.
    pub unread: u32,
    /// Newest Inbox threads, newest first. More than
    /// [`WidgetSnapshot::MAX_THREADS_PER_ACCOUNT`] are cut off.
    pub threads: &'a [ThreadSummary],
    /// Threads in which the pipeline detected a one-time code. Their snippet
    /// is blanked even if the scan of subject + snippet below finds nothing
    /// (the code may sit deeper in the body than the snippet shows, but the
    /// snippet can still contain part of it).
    pub code_threads: &'a [ThreadId],
}

/// Build the snapshot. One-time codes never get in: every row is scanned
/// (subject + snippet) with the extractor; on a hit the snippet is dropped
/// and the code is cut out of the subject.
pub fn build_snapshot(feeds: &[AccountFeed<'_>], now: Timestamp) -> WidgetSnapshot {
    let extractor = Extractor::new();
    let accounts: Vec<WidgetAccount> = feeds
        .iter()
        .map(|feed| WidgetAccount {
            id: feed.account.id,
            email: feed.account.email.clone(),
            label: plain(feed.account.label(), MAX_SENDER_CHARS),
            color: feed.account.tag_color(),
            unread: feed.unread,
            threads: feed
                .threads
                .iter()
                .take(WidgetSnapshot::MAX_THREADS_PER_ACCOUNT)
                .map(|thread| widget_thread(&extractor, feed, thread))
                .collect(),
        })
        .collect();
    WidgetSnapshot {
        version: WIDGET_SNAPSHOT_VERSION,
        generated_at: now,
        total_unread: accounts.iter().map(|a| a.unread).sum(),
        accounts,
        compose_url: DeepLink::compose().to_string(),
    }
}

fn widget_thread(
    extractor: &Extractor,
    feed: &AccountFeed<'_>,
    thread: &ThreadSummary,
) -> WidgetThread {
    // The newest sender is the one the row is "from".
    let sender = thread.participants.last();
    let detected = extractor.detect(&OtpInput {
        from_name: sender.and_then(|a| a.name.as_deref()),
        from_email: sender.map_or("", |a| a.email.as_str()),
        subject: &thread.subject,
        plain: None,
        html_text: None,
        snippet: &thread.snippet,
    });
    let flagged = feed.code_threads.contains(&thread.key.thread_id);
    let (subject, snippet) = match &detected {
        Some(code) => (redact(&thread.subject, code), String::new()),
        None if flagged => (thread.subject.clone(), String::new()),
        None => (thread.subject.clone(), thread.snippet.clone()),
    };
    WidgetThread {
        thread_id: thread.key.thread_id.clone(),
        sender: plain(sender.map_or("", |a| a.display()), MAX_SENDER_CHARS),
        subject: plain(&subject, MAX_SUBJECT_CHARS),
        snippet: plain(&snippet, MAX_SNIPPET_CHARS),
        date: thread.last_date,
        unread: thread.unread,
        url: DeepLink::thread(&feed.account.email, thread.key.thread_id.as_str()).to_string(),
    }
}

/// Untrusted text for the widget: one line, no control characters, bounded.
fn plain(text: &str, max_chars: usize) -> String {
    crate::notifications::clean(text, max_chars)
}

// ---------------------------------------------------------------------------
// Location
// ---------------------------------------------------------------------------

/// The fallback location readable by the ad-hoc signed extension:
/// `<home>/Library/Application Support/Romail/widget-snapshot.json`.
///
/// This is deliberately **not** derived from the configured data directory:
/// the extension's sandbox exception names this one path.
pub fn fallback_snapshot_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(
        PathBuf::from(home)
            .join("Library/Application Support/Romail")
            .join(WIDGET_SNAPSHOT_FILE),
    )
}

/// Where the snapshot of a team-signed build goes:
/// `<home>/Library/Group Containers/<group>/widget-snapshot.json`.
pub fn group_snapshot_path(group: &str) -> Option<PathBuf> {
    // The id comes from our own Info.plist, but it becomes a path component.
    let valid = !group.is_empty()
        && group.len() <= 128
        && group
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && !group.starts_with('.');
    if !valid {
        return None;
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(
        PathBuf::from(home)
            .join("Library/Group Containers")
            .join(group)
            .join(WIDGET_SNAPSHOT_FILE),
    )
}

/// The App Group this build was signed for, from the app's `Info.plist`.
/// `None` for ad-hoc builds and outside a bundle.
pub fn bundle_app_group() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSBundle, NSString};
        if !crate::running_from_app_bundle() {
            return None;
        }
        let value = NSBundle::mainBundle()
            .objectForInfoDictionaryKey(&NSString::from_str(APP_GROUP_INFO_KEY))?;
        let group = value.downcast_ref::<NSString>()?.to_string();
        (!group.trim().is_empty()).then(|| group.trim().to_owned())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// The path the running build should write to: the App Group container if
/// the bundle has one, else the fallback.
pub fn default_snapshot_path() -> Option<PathBuf> {
    bundle_app_group()
        .and_then(|group| {
            // Validate the id first (it becomes a path component), then let
            // the system hand out the container.
            let by_hand = group_snapshot_path(&group)?;
            Some(
                group_container(&group)
                    .map(|dir| dir.join(WIDGET_SNAPSHOT_FILE))
                    .unwrap_or(by_hand),
            )
        })
        .or_else(fallback_snapshot_path)
}

/// The App Group's container directory as the system hands it out
/// (`-[NSFileManager containerURLForSecurityApplicationGroupIdentifier:]`).
///
/// Asking the system matters: the call makes `containermanagerd` create and
/// register the container for this app. Creating
/// `~/Library/Group Containers/<group>` by hand instead fails with
/// "Operation not permitted" on current macOS, even for an app that is
/// signed with the group's entitlement (verified, see `PLATFORM.md`).
/// `None` when the process has no right to the group.
pub fn group_container(group: &str) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSFileManager, NSString};
        let url = NSFileManager::defaultManager()
            .containerURLForSecurityApplicationGroupIdentifier(&NSString::from_str(group))?;
        let path = url.path()?.to_string();
        (!path.is_empty()).then(|| PathBuf::from(path))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = group;
        None
    }
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// Asks WidgetKit to reload timelines. Separate from the writer so tests can
/// count reloads.
pub trait TimelineReloader: Send + Sync {
    /// Returns whether a reload was actually requested.
    fn reload(&self, kind: &str) -> bool;
}

/// Reloads through the Swift bridge library in the app bundle; a no-op
/// (returning `false`) when the library is not there.
#[derive(Clone, Copy, Debug, Default)]
pub struct BridgeReloader;

impl TimelineReloader for BridgeReloader {
    fn reload(&self, kind: &str) -> bool {
        bridge::reload(kind)
    }
}

/// [`WidgetWriter`] that writes the snapshot file and requests a reload.
pub struct SnapshotWriter {
    path: PathBuf,
    reloader: Box<dyn TimelineReloader>,
    /// The last snapshot written, to skip identical rewrites.
    last: parking_lot::Mutex<Option<WidgetSnapshot>>,
    /// Writes sample data (`--demo`); see [`SnapshotWriter::for_demo`].
    demo: bool,
}

/// The marker a demo writer leaves next to its snapshot
/// (`widget-snapshot.json.demo`): "this file holds sample data, a later demo
/// run may replace it". A real writer removes it.
fn demo_marker(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".demo");
    path.with_file_name(name)
}

impl SnapshotWriter {
    /// Write to `path`, reload through the bundled bridge.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::with_reloader(path, Box::new(BridgeReloader))
    }

    /// The writer for the running build ([`default_snapshot_path`]).
    pub fn for_current_bundle() -> Result<Self> {
        default_snapshot_path()
            .map(Self::new)
            .ok_or_else(|| Error::Config("cannot determine the home directory".into()))
    }

    pub fn with_reloader(path: impl Into<PathBuf>, reloader: Box<dyn TimelineReloader>) -> Self {
        Self {
            path: path.into(),
            reloader,
            last: parking_lot::Mutex::new(None),
            demo: false,
        }
    }

    /// A writer for `--demo` runs, so the widget can be seen with sample
    /// data: [`default_snapshot_path`] again (the widget reads nowhere
    /// else), but **only if that cannot replace a real account's data**.
    /// `Ok(None)` when a snapshot written by a real (non-demo) run is
    /// there: the demo must then leave the widget alone.
    pub fn for_demo() -> Result<Option<Self>> {
        let path = default_snapshot_path()
            .ok_or_else(|| Error::Config("cannot determine the home directory".into()))?;
        Ok(Self::demo_at(path, Box::new(BridgeReloader)))
    }

    /// [`SnapshotWriter::for_demo`] for an explicit path. `None` if `path`
    /// holds a snapshot without the demo marker next to it.
    pub fn demo_at(path: impl Into<PathBuf>, reloader: Box<dyn TimelineReloader>) -> Option<Self> {
        let path = path.into();
        if path.exists() && !demo_marker(&path).exists() {
            return None;
        }
        Some(Self {
            demo: true,
            ..Self::with_reloader(path, reloader)
        })
    }

    /// Whether this writer writes sample data.
    pub fn is_demo(&self) -> bool {
        self.demo
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Remove the snapshot file (signing out of every account, or the user
    /// turning the widget off), then reload so the widget shows its empty
    /// state.
    pub fn clear(&self) -> Result<()> {
        *self.last.lock() = None;
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let _ = std::fs::remove_file(demo_marker(&self.path));
        self.reloader.reload(WIDGET_KIND);
        Ok(())
    }
}

impl WidgetWriter for SnapshotWriter {
    fn write(&self, snapshot: &WidgetSnapshot) -> Result<()> {
        let mut last = self.last.lock();
        if last.as_ref().is_some_and(|l| l.same_content(snapshot)) && self.path.exists() {
            return Ok(());
        }
        let json = serde_json::to_vec(snapshot).map_err(Error::internal)?;
        let marker = demo_marker(&self.path);
        if self.demo {
            // Marker first: a snapshot without one counts as real data, and
            // a crash between the two writes must not turn sample data into
            // that.
            if self.path.exists() && !marker.exists() {
                return Err(Error::Invalid(
                    "the widget shows a real account; demo data would replace it".into(),
                ));
            }
            write_atomically(&marker, b"sample data written by rumomail --demo\n")?;
        }
        write_atomically(&self.path, &json)?;
        if !self.demo {
            // Real data from here on: a later demo run must not replace it.
            let _ = std::fs::remove_file(&marker);
        }
        *last = Some(snapshot.clone());
        drop(last);
        self.reloader.reload(WIDGET_KIND);
        Ok(())
    }
}

/// Write `bytes` to `path` via a temporary file in the same directory and a
/// rename, so the extension never reads a half-written file. The file is
/// private to the user (0600); the extension runs as the same user.
fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let dir = path
        .parent()
        .ok_or_else(|| Error::Io("snapshot path has no parent directory".into()))?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("snapshot"),
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| -> std::io::Result<()> {
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(Into::into)
}

/// The Swift bridge (`libRumoMailWidgetBridge.dylib`).
mod bridge {
    #[cfg(target_os = "macos")]
    pub fn reload(kind: &str) -> bool {
        use std::ffi::{CString, c_char, c_int, c_void};
        use std::sync::OnceLock;

        unsafe extern "C" {
            fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
            fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        }
        const RTLD_NOW: c_int = 2;
        type ReloadFn = unsafe extern "C" fn(*const c_char);

        /// The bridge function, resolved once. `None` if the library is not
        /// in the bundle (cargo run, tests) or lacks the symbol.
        static RELOAD: OnceLock<Option<ReloadFn>> = OnceLock::new();
        let function = RELOAD.get_or_init(|| {
            let exe = std::env::current_exe().ok()?;
            if !crate::is_app_bundle_executable(&exe) {
                return None;
            }
            // <App>.app/Contents/MacOS/<exe> -> <App>.app/Contents/Frameworks/
            let library = exe
                .parent()?
                .parent()?
                .join("Frameworks/libRumoMailWidgetBridge.dylib");
            let path = CString::new(library.to_str()?).ok()?;
            // SAFETY: plain dlopen/dlsym of a library that ships inside our
            // own signed bundle; the symbol has the declared C signature
            // (`apple/RumoMailWidgetBridge/Bridge.swift`).
            unsafe {
                let handle = dlopen(path.as_ptr(), RTLD_NOW);
                if handle.is_null() {
                    return None;
                }
                let symbol = dlsym(handle, c"rumomail_widget_reload_timelines".as_ptr());
                (!symbol.is_null()).then(|| std::mem::transmute::<*mut c_void, ReloadFn>(symbol))
            }
        });
        let (Some(function), Ok(kind)) = (function, CString::new(kind)) else {
            return false;
        };
        // SAFETY: valid NUL-terminated string; the function only reads it.
        unsafe { function(kind.as_ptr()) };
        true
    }

    #[cfg(not(target_os = "macos"))]
    pub fn reload(_kind: &str) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::ids::{AccountId, ThreadKey};
    use rumomail_core::model::Address;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn account(id: i64, email: &str, alias: Option<&str>) -> Account {
        Account {
            connection: Default::default(),
            id: AccountId(id),
            email: email.into(),
            display_name: "Ada".into(),
            position: 0,
            color_index: (id as u8) % 4,
            alias: alias.map(str::to_owned),
            color: (id == 1).then(|| "#ff8800".to_owned()),
            notify: Default::default(),
            signature: String::new(),
            authenticated: true,
            created_at: Timestamp(0),
        }
    }

    fn thread(
        account: i64,
        id: &str,
        from: (&str, &str),
        subject: &str,
        snippet: &str,
    ) -> ThreadSummary {
        ThreadSummary {
            local: Default::default(),
            key: ThreadKey::new(AccountId(account), id),
            subject: subject.into(),
            snippet: snippet.into(),
            participants: vec![Address::new(from.0, from.1)],
            last_date: Timestamp(1_700_000_000_000),
            message_count: 1,
            unread: true,
            starred: false,
            important: false,
            has_attachments: false,
            has_draft: false,
            label_ids: Vec::new(),
        }
    }

    #[test]
    fn snapshot_has_accounts_threads_and_links() {
        let work = account(1, "ada@example.com", Some("Work"));
        let home = account(2, "ada@home.example", None);
        let work_threads = [thread(
            1,
            "18c2",
            ("Grace Hopper", "grace@example.com"),
            "Lunch?",
            "Are you free at noon",
        )];
        let snapshot = build_snapshot(
            &[
                AccountFeed {
                    account: &work,
                    unread: 3,
                    threads: &work_threads,
                    code_threads: &[],
                },
                AccountFeed {
                    account: &home,
                    unread: 4,
                    threads: &[],
                    code_threads: &[],
                },
            ],
            Timestamp(1_700_000_001_000),
        );
        assert_eq!(snapshot.version, WIDGET_SNAPSHOT_VERSION);
        assert_eq!(snapshot.total_unread, 7);
        assert_eq!(snapshot.compose_url, "rumomail://compose");
        assert_eq!(snapshot.accounts.len(), 2);
        let a = &snapshot.accounts[0];
        assert_eq!(
            (a.label.as_str(), a.color.as_str(), a.unread),
            ("Work", "#ff8800", 3)
        );
        assert_eq!(snapshot.accounts[1].label, "ada@home.example");
        let t = &a.threads[0];
        assert_eq!(t.sender, "Grace Hopper");
        assert_eq!(t.subject, "Lunch?");
        assert_eq!(t.snippet, "Are you free at noon");
        assert_eq!(t.url, "rumomail://thread/ada%40example.com/18c2");
        // The link round-trips through the strict parser.
        assert_eq!(
            DeepLink::parse(&t.url),
            Some(DeepLink::thread("ada@example.com", "18c2"))
        );
    }

    #[test]
    fn one_time_codes_never_reach_the_snapshot() {
        let work = account(1, "ada@example.com", Some("Work"));
        let threads = [
            // Code in the snippet.
            thread(
                1,
                "t1",
                ("GitHub", "noreply@github.com"),
                "[GitHub] Please verify your device",
                "Verification code: 482913 If you did not attempt to sign in",
            ),
            // Code in the subject as well.
            thread(
                1,
                "t2",
                ("Google", "no-reply@accounts.google.com"),
                "G-739201 is your Google verification code",
                "G-739201 is your Google verification code. Don't share this",
            ),
            // The extractor sees nothing in subject + snippet, but the
            // pipeline found a code in the full body.
            thread(
                1,
                "t3",
                ("Contoso", "noreply@contoso.com"),
                "Finish signing in",
                "Hi Ada, use the number below to finish: 558204",
            ),
            // Ordinary mail is untouched.
            thread(
                1,
                "t4",
                ("Shop", "orders@shop.example"),
                "Your order #48213 has shipped",
                "Tracking number 1Z999AA10123456784",
            ),
        ];
        let flagged = [ThreadId::new("t3")];
        let snapshot = build_snapshot(
            &[AccountFeed {
                account: &work,
                unread: 4,
                threads: &threads,
                code_threads: &flagged,
            }],
            Timestamp(1),
        );
        let json = serde_json::to_string(&snapshot).unwrap();
        for code in ["482913", "739201", "558204"] {
            assert!(!json.contains(code), "{code} leaked into {json}");
        }
        let rows = &snapshot.accounts[0].threads;
        assert_eq!(rows[0].snippet, "");
        assert_eq!(rows[0].subject, "[GitHub] Please verify your device");
        assert_eq!(rows[1].snippet, "");
        assert!(rows[1].subject.contains("is your Google verification code"));
        assert_eq!(rows[2].snippet, "");
        assert_eq!(rows[3].subject, "Your order #48213 has shipped");
        assert_eq!(rows[3].snippet, "Tracking number 1Z999AA10123456784");
    }

    #[test]
    fn rows_are_capped_and_text_is_bounded() {
        let work = account(1, "ada@example.com", None);
        let long = "word ".repeat(200);
        let threads: Vec<ThreadSummary> = (0..20)
            .map(|i| {
                thread(
                    1,
                    &format!("t{i}"),
                    ("Evil\u{202e}\nName", "x@example.com"),
                    &long,
                    &long,
                )
            })
            .collect();
        let snapshot = build_snapshot(
            &[AccountFeed {
                account: &work,
                unread: 20,
                threads: &threads,
                code_threads: &[],
            }],
            Timestamp(1),
        );
        let rows = &snapshot.accounts[0].threads;
        assert_eq!(rows.len(), WidgetSnapshot::MAX_THREADS_PER_ACCOUNT);
        assert!(rows[0].subject.chars().count() <= MAX_SUBJECT_CHARS);
        assert!(rows[0].snippet.chars().count() <= MAX_SNIPPET_CHARS);
        assert_eq!(rows[0].sender, "Evil Name");
        // A thread with no participants still produces a row.
        let mut orphan = thread(1, "o", ("", ""), "s", "b");
        orphan.participants.clear();
        let snapshot = build_snapshot(
            &[AccountFeed {
                account: &work,
                unread: 1,
                threads: std::slice::from_ref(&orphan),
                code_threads: &[],
            }],
            Timestamp(1),
        );
        assert_eq!(snapshot.accounts[0].threads[0].sender, "");
    }

    struct CountingReloader(Arc<AtomicUsize>);
    impl TimelineReloader for CountingReloader {
        fn reload(&self, kind: &str) -> bool {
            assert_eq!(kind, WIDGET_KIND);
            self.0.fetch_add(1, Ordering::SeqCst);
            true
        }
    }

    fn snapshot(unread: u32, generated_at: i64) -> WidgetSnapshot {
        WidgetSnapshot {
            version: WIDGET_SNAPSHOT_VERSION,
            generated_at: Timestamp(generated_at),
            total_unread: unread,
            accounts: Vec::new(),
            compose_url: "rumomail://compose".into(),
        }
    }

    #[test]
    fn writer_is_atomic_private_and_skips_identical_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/dir").join(WIDGET_SNAPSHOT_FILE);
        let reloads = Arc::new(AtomicUsize::new(0));
        let writer =
            SnapshotWriter::with_reloader(&path, Box::new(CountingReloader(reloads.clone())));
        assert_eq!(writer.path(), path);

        writer.write(&snapshot(3, 1)).unwrap();
        assert_eq!(reloads.load(Ordering::SeqCst), 1);
        let on_disk: WidgetSnapshot =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk, snapshot(3, 1));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // No temporary files left behind.
        let entries: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1, "{entries:?}");

        // Same content, newer timestamp: nothing written, nothing reloaded.
        writer.write(&snapshot(3, 2)).unwrap();
        assert_eq!(reloads.load(Ordering::SeqCst), 1);
        let on_disk: WidgetSnapshot =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk.generated_at, Timestamp(1));

        // Changed content: rewritten and reloaded.
        writer.write(&snapshot(4, 3)).unwrap();
        assert_eq!(reloads.load(Ordering::SeqCst), 2);

        // The file vanished (user cleared the folder): written again.
        std::fs::remove_file(&path).unwrap();
        writer.write(&snapshot(4, 4)).unwrap();
        assert!(path.exists());
        assert_eq!(reloads.load(Ordering::SeqCst), 3);

        writer.clear().unwrap();
        assert!(!path.exists());
        assert_eq!(reloads.load(Ordering::SeqCst), 4);
        writer.clear().unwrap();
    }

    #[test]
    fn demo_writer_never_replaces_real_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(WIDGET_SNAPSHOT_FILE);
        let marker = dir.path().join("widget-snapshot.json.demo");
        let reloads = Arc::new(AtomicUsize::new(0));
        let reloader = || Box::new(CountingReloader(reloads.clone())) as Box<dyn TimelineReloader>;

        // Nothing there yet: the demo may write, and marks what it wrote.
        let demo = SnapshotWriter::demo_at(&path, reloader()).expect("free to write");
        assert!(demo.is_demo());
        demo.write(&snapshot(7, 1)).unwrap();
        assert!(path.exists() && marker.exists());
        assert_eq!(reloads.load(Ordering::SeqCst), 1);
        // A later demo run may replace its own sample data.
        let again = SnapshotWriter::demo_at(&path, reloader()).expect("demo data is replaceable");
        again.write(&snapshot(8, 2)).unwrap();
        assert!(marker.exists());

        // The real app writes: the marker goes, the data is now real.
        let real = SnapshotWriter::with_reloader(&path, reloader());
        assert!(!real.is_demo());
        real.write(&snapshot(3, 3)).unwrap();
        assert!(!marker.exists());
        // From now on a demo gets no writer...
        assert!(SnapshotWriter::demo_at(&path, reloader()).is_none());
        // ...and a demo writer created earlier refuses rather than overwrite.
        assert!(again.write(&snapshot(9, 4)).is_err());
        let on_disk: WidgetSnapshot =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk.total_unread, 3);
        assert!(!marker.exists());

        // Clearing (last account signed out) frees the place again.
        real.clear().unwrap();
        let demo = SnapshotWriter::demo_at(&path, reloader()).expect("free again");
        demo.write(&snapshot(1, 5)).unwrap();
        demo.clear().unwrap();
        assert!(!path.exists() && !marker.exists());
    }

    #[test]
    fn locations() {
        let fallback = fallback_snapshot_path().unwrap();
        assert!(fallback.ends_with("Library/Application Support/Romail/widget-snapshot.json"));
        let group = group_snapshot_path("ABCDE12345.com.rumomail.app").unwrap();
        assert!(group.ends_with(
            "Library/Group Containers/ABCDE12345.com.rumomail.app/widget-snapshot.json"
        ));
        for bad in ["", "../etc", "a/b", ".hidden", "a b"] {
            assert_eq!(group_snapshot_path(bad), None, "{bad:?}");
        }
        // Tests do not run from a bundle.
        assert_eq!(bundle_app_group(), None);
        assert_eq!(default_snapshot_path(), Some(fallback));
        // And the bridge is absent: no reload, no crash.
        assert!(!BridgeReloader.reload(WIDGET_KIND));
    }

    /// The fallback path is the one core hands the app for the default data
    /// directory, so both sides agree without sharing code.
    #[test]
    fn fallback_matches_core_paths() {
        let home = std::env::var_os("HOME").unwrap();
        let default = rumomail_core::config::Paths::at(
            PathBuf::from(home).join("Library/Application Support/Romail"),
        );
        assert_eq!(
            fallback_snapshot_path().unwrap(),
            default.widget_snapshot_fallback()
        );
    }
}

//! One honest status area (audit A9).
//!
//! A single line says the most important thing about the accounts in view,
//! in this order:
//!
//! 1. a send or change that failed ("1 message not sent", `g o` opens the
//!    Outbox) — the only state drawn in red;
//! 2. sign-in required;
//! 3. offline ("3 changes will sync when you're back");
//! 4. syncing or downloading older mail;
//! 5. "Up to date · checked 1 min ago".
//!
//! Clicking it opens a popover with one block per account: how it gets new
//! mail in plain language ("new mail arrives instantly", "checked every
//! 15 s"), when it last synced and a Sync now button.
//!
//! [`status_line`] and [`account_detail`] are pure (tested); the sidebar
//! draws them.

use rumomail_core::account::ConnectionKind;
use rumomail_core::syncpolicy::BackfillPhase;
use rumomail_core::{SyncPhase, SyncStatus, Timestamp};

/// How a status line is coloured. Only [`Tone::Failure`] is red.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// A change was refused or a message could not be sent.
    Failure,
    /// Needs the user (sign-in) or cannot reach the server (offline).
    Attention,
    /// Working: syncing, downloading.
    Busy,
    /// All good.
    Calm,
    /// Nothing to report (no accounts, still loading).
    Quiet,
}

/// Which rule produced the line (tests and the popover).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKind {
    Loading,
    NoAccounts,
    Failed,
    SignIn,
    Offline,
    Syncing,
    UpToDate,
}

/// The one status line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusLine {
    pub kind: StatusKind,
    pub text: String,
    pub tone: Tone,
    /// A key that leads to the fix (`g o` for the Outbox).
    pub key: Option<&'static str>,
}

/// What the status line looks at for one account.
#[derive(Clone, Debug)]
pub struct AccountState<'a> {
    pub name: &'a str,
    pub authenticated: bool,
    pub connection: ConnectionKind,
    pub status: Option<&'a SyncStatus>,
    /// When this account was last seen up to date.
    pub last_synced: Option<Timestamp>,
}

fn plural(count: u64, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

/// "just now", "1 min ago", "5 min ago", "2 h ago", "3 days ago".
pub fn ago(then: Timestamp, now: Timestamp) -> String {
    let secs = (now.as_millis() - then.as_millis()).max(0) / 1000;
    match secs {
        0..=44 => "just now".to_owned(),
        45..=3599 => format!("{} min ago", (secs + 30) / 60),
        3600..=86_399 => format!("{} h ago", secs / 3600),
        _ => plural((secs / 86_400) as u64, "day ago", "days ago"),
    }
}

/// What failed in the Outbox.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Failures {
    /// Messages that could not be sent.
    pub sends: u32,
    /// Other changes (archive, label …) the server refused.
    pub changes: u32,
}

impl Failures {
    pub fn total(self) -> u32 {
        self.sends + self.changes
    }
}

/// The line for the accounts in view.
pub fn status_line(
    accounts: &[AccountState<'_>],
    failed: Failures,
    loading: bool,
    now: Timestamp,
) -> StatusLine {
    let line = |kind, text: String, tone, key| StatusLine {
        kind,
        text,
        tone,
        key,
    };
    if loading {
        return line(StatusKind::Loading, "Loading…".into(), Tone::Quiet, None);
    }
    if accounts.is_empty() {
        return line(
            StatusKind::NoAccounts,
            "No accounts".into(),
            Tone::Quiet,
            None,
        );
    }
    if failed.total() > 0 {
        let text = if failed.changes == 0 {
            format!(
                "{} not sent",
                plural(u64::from(failed.sends), "message", "messages")
            )
        } else if failed.sends == 0 {
            format!(
                "{} failed",
                plural(u64::from(failed.changes), "change", "changes")
            )
        } else {
            format!(
                "{} not sent, {} failed",
                plural(u64::from(failed.sends), "message", "messages"),
                plural(u64::from(failed.changes), "change", "changes")
            )
        };
        return line(StatusKind::Failed, text, Tone::Failure, Some("g o"));
    }
    let phase = |a: &AccountState<'_>| a.status.map(|s| s.phase);
    let sign_in: Vec<&AccountState<'_>> = accounts
        .iter()
        .filter(|a| !a.authenticated || phase(a) == Some(SyncPhase::AuthRequired))
        .collect();
    match sign_in.as_slice() {
        [] => {}
        [one] => {
            return line(
                StatusKind::SignIn,
                format!("Sign in again to {}", one.name),
                Tone::Attention,
                None,
            );
        }
        many => {
            return line(
                StatusKind::SignIn,
                format!("{} accounts need you to sign in", many.len()),
                Tone::Attention,
                None,
            );
        }
    }
    let offline: Vec<&AccountState<'_>> = accounts
        .iter()
        .filter(|a| phase(a) == Some(SyncPhase::Offline))
        .collect();
    if !offline.is_empty() {
        let pending: u64 = offline
            .iter()
            .filter_map(|a| a.status)
            .map(|s| u64::from(s.pending_mutations))
            .sum();
        let text = if pending == 0 {
            "Offline".to_owned()
        } else {
            format!(
                "Offline · {} will sync when you're back",
                plural(pending, "change", "changes")
            )
        };
        return line(StatusKind::Offline, text, Tone::Attention, None);
    }
    let statuses: Vec<&SyncStatus> = accounts.iter().filter_map(|a| a.status).collect();
    let any = |p: SyncPhase| statuses.iter().any(|s| s.phase == p);
    if any(SyncPhase::Initial) {
        let done: u64 = statuses.iter().map(|s| s.threads_done).sum();
        let total: u64 = statuses.iter().map(|s| s.threads_total).sum();
        let text = if total > 0 {
            format!("Downloading mail · {} of {total}", done.min(total))
        } else {
            format!("Downloading mail · {done}")
        };
        return line(StatusKind::Syncing, text, Tone::Busy, None);
    }
    if any(SyncPhase::Outbox) {
        let pending: u64 = statuses
            .iter()
            .map(|s| u64::from(s.pending_mutations))
            .sum();
        return line(
            StatusKind::Syncing,
            format!("Sending {}", plural(pending.max(1), "change", "changes")),
            Tone::Busy,
            None,
        );
    }
    if any(SyncPhase::Incremental) || any(SyncPhase::Backoff) {
        return line(
            StatusKind::Syncing,
            "Checking for new mail…".into(),
            Tone::Busy,
            None,
        );
    }
    if statuses
        .iter()
        .any(|s| s.backfill.phase == BackfillPhase::Running)
    {
        let done: u64 = statuses.iter().map(|s| s.backfill.threads_synced).sum();
        return line(
            StatusKind::Syncing,
            format!(
                "Up to date · downloading older mail ({})",
                plural(done, "conversation", "conversations")
            ),
            Tone::Busy,
            None,
        );
    }
    // Up to date: the oldest "last checked" is the honest one.
    let checked = accounts
        .iter()
        .map(|a| a.last_synced)
        .collect::<Option<Vec<_>>>()
        .and_then(|times| times.into_iter().min());
    let text = match checked {
        Some(at) => format!("Up to date · checked {}", ago(at, now)),
        None => "Up to date".to_owned(),
    };
    line(StatusKind::UpToDate, text, Tone::Calm, None)
}

/// One account in the popover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountDetail {
    pub name: String,
    /// How new mail arrives, in plain language.
    pub delivery: String,
    /// "Last synced 2 min ago" / "Not synced yet".
    pub last_sync: String,
    /// What it is doing or what is wrong, when that is not "up to date".
    pub state: Option<String>,
}

/// The popover block for one account. `poll_secs` is how often a polled
/// account looks for new mail while the app is in use.
pub fn account_detail(account: &AccountState<'_>, poll_secs: u64, now: Timestamp) -> AccountDetail {
    let status = account.status;
    let push = status.is_some_and(|s| s.push_connected);
    let delivery = if push {
        "New mail arrives instantly".to_owned()
    } else {
        let every = match poll_secs {
            0..=59 => format!("{} s", poll_secs.max(1)),
            60..=3599 => format!("{} min", poll_secs / 60),
            secs => format!("{} h", secs / 3600),
        };
        match account.connection {
            ConnectionKind::GmailApi => format!("Gmail is checked every {every}"),
            ConnectionKind::ImapSmtp => format!("New mail is checked every {every}"),
        }
    };
    let last_sync = match account.last_synced {
        Some(at) => format!("Last synced {}", ago(at, now)),
        None => "Not synced yet".to_owned(),
    };
    let state = if !account.authenticated {
        Some("Sign-in required".to_owned())
    } else {
        status.and_then(|s| match s.phase {
            SyncPhase::Idle if s.failed_mutations > 0 => Some(plural(
                u64::from(s.failed_mutations),
                "change failed",
                "changes failed",
            )),
            SyncPhase::Idle => None,
            SyncPhase::AuthRequired => Some("Sign-in required".to_owned()),
            SyncPhase::Offline => Some(match s.pending_mutations {
                0 => "Offline".to_owned(),
                n => format!(
                    "Offline · {} waiting",
                    plural(u64::from(n), "change", "changes")
                ),
            }),
            SyncPhase::Initial => Some("Downloading mail".to_owned()),
            SyncPhase::Incremental => Some("Checking for new mail".to_owned()),
            SyncPhase::Backfill => Some("Downloading older mail".to_owned()),
            SyncPhase::Outbox => Some("Sending".to_owned()),
            SyncPhase::Backoff => Some(match &s.error {
                Some(error) => format!("Trying again: {error}"),
                None => "Trying again".to_owned(),
            }),
            SyncPhase::Stopped => Some("Stopped".to_owned()),
        })
    };
    AccountDetail {
        name: account.name.to_owned(),
        delivery,
        last_sync,
        state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(phase: SyncPhase) -> SyncStatus {
        SyncStatus {
            phase,
            ..SyncStatus::default()
        }
    }

    fn account<'a>(name: &'a str, status: &'a SyncStatus) -> AccountState<'a> {
        AccountState {
            name,
            authenticated: true,
            connection: ConnectionKind::ImapSmtp,
            status: Some(status),
            last_synced: Some(Timestamp::from_secs(1_000)),
        }
    }

    const NOW: Timestamp = Timestamp(1_060_000);

    #[test]
    fn the_status_follows_the_priority_order() {
        let idle = status(SyncPhase::Idle);
        let mut offline = status(SyncPhase::Offline);
        offline.pending_mutations = 3;
        let syncing = status(SyncPhase::Incremental);
        let auth = status(SyncPhase::AuthRequired);

        // Everything at once: the failure wins, in red, with its key.
        let all = [
            account("a", &idle),
            account("b", &offline),
            account("c", &syncing),
            account("d", &auth),
        ];
        let one_send = Failures {
            sends: 1,
            changes: 0,
        };
        let line = status_line(&all, one_send, false, NOW);
        assert_eq!(line.kind, StatusKind::Failed);
        assert_eq!(line.text, "1 message not sent");
        assert_eq!(line.tone, Tone::Failure);
        assert_eq!(line.key, Some("g o"));
        let changes = Failures {
            sends: 0,
            changes: 4,
        };
        assert_eq!(
            status_line(&all, changes, false, NOW).text,
            "4 changes failed"
        );
        let both = Failures {
            sends: 2,
            changes: 1,
        };
        assert_eq!(
            status_line(&all, both, false, NOW).text,
            "2 messages not sent, 1 change failed"
        );
        let none = Failures::default();

        // Without the failure: sign-in.
        let line = status_line(&all, none, false, NOW);
        assert_eq!(line.kind, StatusKind::SignIn);
        assert_eq!(line.text, "Sign in again to d");
        assert_eq!(line.tone, Tone::Attention);

        // Then offline, with the queue count.
        let rest = [
            account("a", &idle),
            account("b", &offline),
            account("c", &syncing),
        ];
        let line = status_line(&rest, none, false, NOW);
        assert_eq!(line.kind, StatusKind::Offline);
        assert_eq!(line.text, "Offline · 3 changes will sync when you're back");

        // Then syncing.
        let line = status_line(
            &[account("a", &idle), account("c", &syncing)],
            none,
            false,
            NOW,
        );
        assert_eq!(line.kind, StatusKind::Syncing);
        assert_eq!(line.tone, Tone::Busy);

        // Then up to date, with the oldest check.
        let line = status_line(&[account("a", &idle)], none, false, NOW);
        assert_eq!(line.kind, StatusKind::UpToDate);
        assert_eq!(line.text, "Up to date · checked 1 min ago");
        assert_eq!(line.tone, Tone::Calm);
    }

    #[test]
    fn red_is_only_for_real_failures() {
        let phases = [
            SyncPhase::Idle,
            SyncPhase::Initial,
            SyncPhase::Incremental,
            SyncPhase::Backfill,
            SyncPhase::Outbox,
            SyncPhase::Backoff,
            SyncPhase::Offline,
            SyncPhase::AuthRequired,
            SyncPhase::Stopped,
        ];
        for phase in phases {
            let s = status(phase);
            let line = status_line(&[account("a", &s)], Failures::default(), false, NOW);
            assert_ne!(line.tone, Tone::Failure, "{phase:?}");
        }
        assert_eq!(
            status_line(&[], Failures::default(), false, NOW).kind,
            StatusKind::NoAccounts
        );
        assert_eq!(
            status_line(&[], Failures::default(), true, NOW).kind,
            StatusKind::Loading
        );
        // The old wording is gone.
        let s = status(SyncPhase::Idle);
        assert!(
            !status_line(&[account("a", &s)], Failures::default(), false, NOW)
                .text
                .contains("Live for")
        );
    }

    #[test]
    fn the_popover_says_how_mail_arrives_in_plain_language() {
        let mut push = status(SyncPhase::Idle);
        push.push_connected = true;
        let polled = status(SyncPhase::Idle);
        let a = account("ada@example.com", &push);
        let detail = account_detail(&a, 15, NOW);
        assert_eq!(detail.delivery, "New mail arrives instantly");
        assert_eq!(detail.last_sync, "Last synced 1 min ago");
        assert_eq!(detail.state, None);
        let b = account("bob@example.com", &polled);
        assert_eq!(
            account_detail(&b, 15, NOW).delivery,
            "New mail is checked every 15 s"
        );
        let gmail = AccountState {
            connection: ConnectionKind::GmailApi,
            ..account("g", &polled)
        };
        assert_eq!(
            account_detail(&gmail, 120, NOW).delivery,
            "Gmail is checked every 2 min"
        );
        let signed_out = AccountState {
            authenticated: false,
            last_synced: None,
            ..account("s", &polled)
        };
        let detail = account_detail(&signed_out, 15, NOW);
        assert_eq!(detail.state.as_deref(), Some("Sign-in required"));
        assert_eq!(detail.last_sync, "Not synced yet");
    }

    #[test]
    fn ages_read_naturally() {
        let t = Timestamp::from_secs(10_000);
        assert_eq!(ago(t, Timestamp::from_secs(10_010)), "just now");
        assert_eq!(ago(t, Timestamp::from_secs(10_060)), "1 min ago");
        assert_eq!(ago(t, Timestamp::from_secs(10_000 + 7200)), "2 h ago");
        assert_eq!(ago(t, Timestamp::from_secs(10_000 + 86_400)), "1 day ago");
    }
}

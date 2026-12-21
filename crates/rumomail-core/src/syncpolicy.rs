//! Sync policy that is pure arithmetic: how much mail to keep (progressive
//! backfill) and how often to look for new mail (adaptive polling).
//!
//! ## Backfill
//!
//! The initial sync no longer stops at a fixed number of conversations. It
//! makes the newest mail usable quickly (Inbox first, then
//! `SyncConfig::initial_sync_threads` of the newest conversations) and marks
//! the account synced. From then on the worker **backfills** older mail in
//! the background: newest first, a few pages per cycle, between incremental
//! syncs, until the account's [`BackfillPolicy`] is satisfied.
//!
//! * Resumable: [`BackfillState`] is persisted in `SyncState::backfill` after
//!   every page, in the same transaction as the page's data.
//! * Throttled: `SyncConfig::backfill_pages_per_cycle` pages, then
//!   `backfill_pause_ms`; it yields to the outbox, to incremental sync and to
//!   on-demand fetches, and stops while offline or on `RateLimited`.
//! * Pausable: `MailService::set_backfill_paused`.
//! * Visible: `SyncStatus::backfill` ([`BackfillProgress`]).
//! * Backfilled mail never raises `NewMail`.
//!
//! The policy is per account (`MailService::set_backfill_policy`, stored
//! under [`backfill_policy_key`] in the store's settings); accounts without
//! one use `SyncConfig::backfill`. Narrowing a policy prunes the cache
//! (`MailStore::prune_mailbox`); mail on the server is never touched.
//!
//! ## Polling
//!
//! Gmail's push needs Cloud Pub/Sub, which a desktop client cannot assume.
//! API accounts are therefore polled with `history.list` (one cheap request)
//! at an interval from [`PollingPolicy::interval`]: fast while the app is
//! focused and in use, slower when it was used recently, backing off while
//! idle; `MailService::note_activity` with [`ActivityEvent::Woke`] /
//! [`ActivityEvent::NetworkChanged`] syncs at once. Trade-off: new mail
//! appears within `active_secs` at best, not instantly, and an idle app in
//! the background may take up to `max_idle_secs`.
//!
//! IMAP accounts have real push (`Capabilities::push`): the worker blocks in
//! `MailBackend::wait_for_push` (IDLE on the Inbox) and syncs when it
//! returns. For them [`PollingPolicy::interval`] is not used; only a slow
//! reconciliation poll remains ([`PollingPolicy::push_reconcile_secs`]) for
//! changes IDLE does not announce (mail filed outside the Inbox, label
//! changes made elsewhere).

use crate::ids::AccountId;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Backfill
// ---------------------------------------------------------------------------

/// How much mail an account keeps on this Mac.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "keep", content = "n", rename_all = "snake_case")]
pub enum BackfillPolicy {
    /// Conversations with a message in the last `n` months (1..=240).
    Months(u32),
    /// The newest `n` conversations (at least 100).
    Conversations(u32),
    /// The whole mailbox.
    Everything,
}

impl Default for BackfillPolicy {
    /// One year of mail.
    fn default() -> Self {
        BackfillPolicy::Months(12)
    }
}

impl BackfillPolicy {
    /// The choices the settings screen offers.
    pub const PRESETS: [BackfillPolicy; 7] = [
        BackfillPolicy::Months(1),
        BackfillPolicy::Months(3),
        BackfillPolicy::Months(12),
        BackfillPolicy::Months(36),
        BackfillPolicy::Conversations(5_000),
        BackfillPolicy::Conversations(50_000),
        BackfillPolicy::Everything,
    ];

    /// The same policy with its number forced into the accepted range.
    pub fn normalized(self) -> Self {
        match self {
            BackfillPolicy::Months(n) => BackfillPolicy::Months(n.clamp(1, 240)),
            BackfillPolicy::Conversations(n) => BackfillPolicy::Conversations(n.max(100)),
            BackfillPolicy::Everything => BackfillPolicy::Everything,
        }
    }

    pub fn describe(self) -> String {
        match self.normalized() {
            BackfillPolicy::Months(1) => "Last month".into(),
            BackfillPolicy::Months(n) if n % 12 == 0 && n >= 12 => {
                let years = n / 12;
                if years == 1 {
                    "Last year".into()
                } else {
                    format!("Last {years} years")
                }
            }
            BackfillPolicy::Months(n) => format!("Last {n} months"),
            BackfillPolicy::Conversations(n) => format!("Newest {n} conversations"),
            BackfillPolicy::Everything => "Everything".into(),
        }
    }

    /// Mail older than this is outside the policy (`None` = no date limit).
    /// A month is counted as 30.44 days; exact calendar months do not matter
    /// here.
    pub fn cutoff(self, now: Timestamp) -> Option<Timestamp> {
        match self.normalized() {
            BackfillPolicy::Months(n) => Some(now.minus(Duration::from_secs(
                u64::from(n) * 2_629_800, // 30.4375 days
            ))),
            _ => None,
        }
    }

    /// Conversation cap (`None` = no cap).
    pub fn max_conversations(self) -> Option<u64> {
        match self.normalized() {
            BackfillPolicy::Conversations(n) => Some(u64::from(n)),
            _ => None,
        }
    }

    /// Whether the backfill has downloaded everything this policy asks for.
    /// `oldest_synced` is the date of the oldest conversation the newest-first
    /// walk has reached so far.
    pub fn satisfied_by(self, state: &BackfillState, now: Timestamp) -> bool {
        if state.complete {
            return true;
        }
        match self.normalized() {
            BackfillPolicy::Everything => false,
            BackfillPolicy::Conversations(n) => state.threads_synced >= u64::from(n),
            policy @ BackfillPolicy::Months(_) => match (policy.cutoff(now), state.oldest_synced) {
                (Some(cutoff), Some(oldest)) => oldest < cutoff,
                _ => false,
            },
        }
    }
}

/// Settings key under which an account's own policy is stored
/// (`serde_json` of [`BackfillPolicy`]).
pub fn backfill_policy_key(account: AccountId) -> String {
    format!("sync.backfill.{}", account.0)
}

/// Where an account's backfill stands. Part of `SyncState`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackfillState {
    /// Opaque backend token of the next (older) page; `None` before the
    /// first page and after the last.
    pub page_token: Option<String>,
    /// Conversations downloaded by the initial sync and the backfill
    /// together.
    pub threads_synced: u64,
    /// Date of the oldest conversation reached.
    pub oldest_synced: Option<Timestamp>,
    /// The server has nothing older.
    pub complete: bool,
    /// Paused by the user (survives restarts).
    pub paused: bool,
    /// The server's estimate of all conversations (0 = unknown).
    pub estimated_total: u64,
}

/// What the backfill is doing, for the UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackfillPhase {
    /// Not started (initial sync still running).
    #[default]
    Waiting,
    /// Downloading older mail.
    Running,
    /// Paused by the user.
    Paused,
    /// The policy is satisfied; older mail stays on the server (reachable
    /// through server-side search).
    Done,
    /// The whole mailbox is here.
    Complete,
}

/// Backfill progress as shown in the status bar and in Settings > Accounts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackfillProgress {
    pub phase: BackfillPhase,
    pub threads_synced: u64,
    /// 0 = unknown.
    pub estimated_total: u64,
    pub oldest_synced: Option<Timestamp>,
}

impl BackfillProgress {
    /// Progress derived from persisted state and the policy in force.
    pub fn from_state(state: &BackfillState, policy: BackfillPolicy, now: Timestamp) -> Self {
        let phase = if state.complete {
            BackfillPhase::Complete
        } else if policy.satisfied_by(state, now) {
            BackfillPhase::Done
        } else if state.paused {
            BackfillPhase::Paused
        } else {
            BackfillPhase::Running
        };
        Self {
            phase,
            threads_synced: state.threads_synced,
            estimated_total: state.estimated_total,
            oldest_synced: state.oldest_synced,
        }
    }

    /// Fraction done in 0..=1 when it can be known: against the
    /// conversation cap, else against the server's estimate.
    pub fn fraction(&self, policy: BackfillPolicy) -> Option<f32> {
        if matches!(self.phase, BackfillPhase::Done | BackfillPhase::Complete) {
            return Some(1.0);
        }
        let target = match policy.max_conversations() {
            Some(cap) if self.estimated_total > 0 => cap.min(self.estimated_total),
            Some(cap) => cap,
            None if matches!(policy, BackfillPolicy::Everything) => self.estimated_total,
            None => 0,
        };
        (target > 0).then(|| (self.threads_synced as f32 / target as f32).clamp(0.0, 1.0))
    }
}

// ---------------------------------------------------------------------------
// Adaptive polling
// ---------------------------------------------------------------------------

/// `[sync.polling]` in `config.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PollingPolicy {
    /// Interval while the window is focused and the user did something
    /// within `active_window_secs`.
    pub active_secs: u64,
    /// "In use" window after the last key press / click.
    pub active_window_secs: u64,
    /// Interval while the app was used within `recent_window_secs` (or is
    /// focused but untouched).
    pub recent_secs: u64,
    pub recent_window_secs: u64,
    /// First idle interval; doubles with every idle poll that finds nothing.
    pub idle_secs: u64,
    /// Idle intervals never grow beyond this.
    pub max_idle_secs: u64,
    /// Accounts with push: interval of the reconciliation poll.
    pub push_reconcile_secs: u64,
}

impl Default for PollingPolicy {
    fn default() -> Self {
        Self {
            active_secs: 15,
            active_window_secs: 120,
            recent_secs: 45,
            recent_window_secs: 900,
            idle_secs: 120,
            max_idle_secs: 900,
            push_reconcile_secs: 600,
        }
    }
}

/// What the app tells the service about itself (`MailService::note_activity`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityEvent {
    /// A window became key.
    Focused,
    /// The app lost focus.
    Unfocused,
    /// Key press, click or scroll in a RumoMail window (rate-limited by the
    /// caller to about one per 10 s).
    UserInput,
    /// The Mac woke from sleep: sync every account now, reconnect IDLE.
    Woke,
    /// The network path changed (Wi-Fi joined, VPN up): same as `Woke`.
    NetworkChanged,
}

impl ActivityEvent {
    /// Whether the worker syncs immediately rather than at its next interval.
    pub fn syncs_now(self) -> bool {
        matches!(
            self,
            ActivityEvent::Woke | ActivityEvent::NetworkChanged | ActivityEvent::Focused
        )
    }
}

/// The inputs of [`PollingPolicy::interval`], maintained by the service from
/// [`ActivityEvent`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActivityState {
    pub focused: bool,
    /// Time since the last `UserInput`/`Focused`; `None` = never.
    pub since_input: Option<Duration>,
    /// Consecutive idle polls that found no change (drives the backoff;
    /// reset by any change or activity).
    pub quiet_polls: u32,
}

impl PollingPolicy {
    /// How long to wait before the next poll of an account without push.
    pub fn interval(&self, activity: ActivityState) -> Duration {
        let within = |window: u64| {
            activity
                .since_input
                .is_some_and(|d| d <= Duration::from_secs(window))
        };
        let floor = self.active_secs.max(1);
        let secs = if activity.focused && within(self.active_window_secs) {
            floor
        } else if activity.focused || within(self.recent_window_secs) {
            self.recent_secs.max(floor)
        } else {
            let base = self.idle_secs.max(floor);
            let cap = self.max_idle_secs.max(base);
            base.saturating_mul(1u64 << activity.quiet_polls.min(16))
                .min(cap)
        };
        Duration::from_secs(secs)
    }

    /// How long a worker with push waits before its reconciliation poll.
    pub fn push_reconcile(&self) -> Duration {
        Duration::from_secs(self.push_reconcile_secs.max(60))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;

    #[test]
    fn policy_ranges_and_names() {
        assert_eq!(BackfillPolicy::default(), BackfillPolicy::Months(12));
        assert_eq!(
            BackfillPolicy::Months(0).normalized(),
            BackfillPolicy::Months(1)
        );
        assert_eq!(
            BackfillPolicy::Conversations(3).normalized(),
            BackfillPolicy::Conversations(100)
        );
        assert_eq!(BackfillPolicy::Months(1).describe(), "Last month");
        assert_eq!(BackfillPolicy::Months(3).describe(), "Last 3 months");
        assert_eq!(BackfillPolicy::Months(12).describe(), "Last year");
        assert_eq!(BackfillPolicy::Months(36).describe(), "Last 3 years");
        assert_eq!(
            BackfillPolicy::Conversations(5000).describe(),
            "Newest 5000 conversations"
        );
        assert_eq!(BackfillPolicy::Everything.describe(), "Everything");
        assert!(BackfillPolicy::PRESETS.contains(&BackfillPolicy::default()));
        assert_eq!(
            serde_json::to_string(&BackfillPolicy::Months(3)).unwrap(),
            r#"{"keep":"months","n":3}"#
        );
        assert_eq!(
            serde_json::from_str::<BackfillPolicy>(r#"{"keep":"everything"}"#).unwrap(),
            BackfillPolicy::Everything
        );
        assert_eq!(backfill_policy_key(AccountId(7)), "sync.backfill.7");
    }

    #[test]
    fn satisfaction() {
        let now = Timestamp::from_secs(2_000_000_000);
        let mut state = BackfillState::default();
        let months = BackfillPolicy::Months(1);
        assert!(!months.satisfied_by(&state, now), "nothing synced yet");
        state.oldest_synced = Some(now.minus(Duration::from_secs(10 * DAY)));
        assert!(!months.satisfied_by(&state, now));
        state.oldest_synced = Some(now.minus(Duration::from_secs(40 * DAY)));
        assert!(months.satisfied_by(&state, now));
        assert!(!BackfillPolicy::Everything.satisfied_by(&state, now));

        let cap = BackfillPolicy::Conversations(200);
        state.threads_synced = 199;
        assert!(!cap.satisfied_by(&state, now));
        state.threads_synced = 200;
        assert!(cap.satisfied_by(&state, now));

        // The end of the mailbox satisfies every policy.
        let end = BackfillState {
            complete: true,
            ..BackfillState::default()
        };
        for policy in BackfillPolicy::PRESETS {
            assert!(policy.satisfied_by(&end, now));
        }
        assert_eq!(BackfillPolicy::Everything.cutoff(now), None);
        assert_eq!(cap.max_conversations(), Some(200));
    }

    #[test]
    fn progress_phases_and_fraction() {
        let now = Timestamp::from_secs(2_000_000_000);
        let mut state = BackfillState {
            threads_synced: 500,
            estimated_total: 2_000,
            ..BackfillState::default()
        };
        let everything = BackfillPolicy::Everything;
        let p = BackfillProgress::from_state(&state, everything, now);
        assert_eq!(p.phase, BackfillPhase::Running);
        assert_eq!(p.fraction(everything), Some(0.25));
        // Against a cap larger than the mailbox the estimate is the target.
        assert_eq!(
            p.fraction(BackfillPolicy::Conversations(50_000)),
            Some(0.25)
        );
        assert_eq!(p.fraction(BackfillPolicy::Conversations(1_000)), Some(0.5));
        assert_eq!(
            p.fraction(BackfillPolicy::Months(3)),
            None,
            "no known target"
        );

        state.paused = true;
        assert_eq!(
            BackfillProgress::from_state(&state, everything, now).phase,
            BackfillPhase::Paused
        );
        // A satisfied policy wins over "paused".
        let done = BackfillProgress::from_state(&state, BackfillPolicy::Conversations(500), now);
        assert_eq!(done.phase, BackfillPhase::Done);
        assert_eq!(done.fraction(BackfillPolicy::Conversations(500)), Some(1.0));
        state.complete = true;
        assert_eq!(
            BackfillProgress::from_state(&state, everything, now).phase,
            BackfillPhase::Complete
        );
        // Old sync-state rows without the field load as "not started".
        assert_eq!(
            serde_json::from_str::<BackfillState>("{}").unwrap(),
            BackfillState::default()
        );
    }

    #[test]
    fn polling_is_fast_in_use_and_backs_off_when_idle() {
        let p = PollingPolicy::default();
        let secs = |focused, since: Option<u64>, quiet| {
            p.interval(ActivityState {
                focused,
                since_input: since.map(Duration::from_secs),
                quiet_polls: quiet,
            })
            .as_secs()
        };
        assert_eq!(secs(true, Some(5), 0), 15, "focused and typing");
        assert_eq!(
            secs(true, Some(5), 9),
            15,
            "quiet polls do not slow active use"
        );
        assert_eq!(secs(true, Some(600), 0), 45, "focused but untouched");
        assert_eq!(
            secs(false, Some(300), 0),
            45,
            "recently used, in background"
        );
        assert_eq!(secs(false, Some(3600), 0), 120, "idle");
        assert_eq!(secs(false, Some(3600), 1), 240);
        assert_eq!(secs(false, Some(3600), 2), 480);
        assert_eq!(secs(false, Some(3600), 3), 900, "capped");
        assert_eq!(secs(false, None, 60), 900, "huge counts do not overflow");
        // Intervals are monotone in idleness.
        let mut last = 0;
        for quiet in 0..20 {
            let s = secs(false, None, quiet);
            assert!(s >= last);
            last = s;
        }
        // Nonsense configuration cannot produce a busy loop.
        let zero = PollingPolicy {
            active_secs: 0,
            recent_secs: 0,
            idle_secs: 0,
            max_idle_secs: 0,
            push_reconcile_secs: 0,
            ..PollingPolicy::default()
        };
        for (focused, since) in [(true, Some(1)), (false, Some(1)), (false, None)] {
            let d = zero.interval(ActivityState {
                focused,
                since_input: since.map(Duration::from_secs),
                quiet_polls: 0,
            });
            assert!(d >= Duration::from_secs(1));
        }
        assert_eq!(zero.push_reconcile(), Duration::from_secs(60));
        assert!(ActivityEvent::Woke.syncs_now());
        assert!(ActivityEvent::NetworkChanged.syncs_now());
        assert!(!ActivityEvent::UserInput.syncs_now());
    }
}

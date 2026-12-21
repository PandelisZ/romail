//! User intents ([`MailAction`]) and the durable server-side work they turn
//! into ([`Mutation`], stored in the outbox).
//!
//! Flow of one user action (e.g. pressing `e` to archive):
//!
//! 1. The app calls `MailService::apply(MailAction::Archive { .. })` on a
//!    background task.
//! 2. The service, in one store transaction, applies the label change to the
//!    local cache **and** appends a [`Mutation`] to the outbox
//!    (`MailStore::apply_local_mutation`). It emits `ServiceEvent::ThreadsChanged`
//!    and returns an [`ActionReceipt`] carrying the inverse actions for undo.
//!    The UI is already up to date at this point; no network was involved.
//! 3. The account's sync worker drains the outbox in id order, calling Gmail.
//!    Success deletes the entry. Transient errors are retried with backoff.
//!    Permanent errors mark the entry failed, revert nothing automatically,
//!    and emit `ServiceEvent::MutationFailed`; the next sync pass makes the
//!    cache match the server again.
//! 4. While entries are pending, incoming sync data for the same threads is
//!    re-overlaid with the pending label deltas so the UI does not flicker
//!    back (see `MailStore::apply_remote_batch`).

use crate::backend::LabelSpec;
use crate::filters::{FilterSpec, VacationSettings};
use crate::ids::{
    AccountId, DraftId, FilterId, LabelId, MessageId, MutationId, SharedLabelId, ThreadId,
    ThreadKey,
};
use crate::model::system_labels;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

/// A set of labels to add and remove. The canonical description of what a
/// label mutation does to a message's label set.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelDelta {
    pub add: Vec<LabelId>,
    pub remove: Vec<LabelId>,
}

impl LabelDelta {
    pub fn new(add: &[&str], remove: &[&str]) -> Self {
        Self {
            add: add.iter().map(|s| LabelId::new(*s)).collect(),
            remove: remove.iter().map(|s| LabelId::new(*s)).collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.add.is_empty() && self.remove.is_empty()
    }

    /// The delta that undoes this one.
    pub fn inverse(&self) -> LabelDelta {
        LabelDelta {
            add: self.remove.clone(),
            remove: self.add.clone(),
        }
    }

    /// Apply to a label set in place: removals first, then additions, with no
    /// duplicates and existing order preserved. Returns whether it changed.
    pub fn apply_to(&self, labels: &mut Vec<LabelId>) -> bool {
        let before = labels.len();
        let mut changed = false;
        labels.retain(|l| !self.remove.contains(l));
        if labels.len() != before {
            changed = true;
        }
        for l in &self.add {
            if !labels.contains(l) {
                labels.push(l.clone());
                changed = true;
            }
        }
        changed
    }
}

/// A durable unit of server-side work, persisted in the outbox as JSON.
///
/// The variants map 1:1 onto backend calls (named here after the Gmail API
/// call; an IMAP backend performs the equivalent). All ids are within the
/// account the outbox entry belongs to.
///
/// **Every replay must be idempotent**: the worker may repeat an entry whose
/// answer was lost. Label changes are idempotent by nature; creates look the
/// object up when the server says it exists; sends are guarded by the
/// `Message-ID` check described in ARCHITECTURE.md.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Mutation {
    /// `threads.modify` for each thread (affects every message in the thread).
    ModifyThreads {
        thread_ids: Vec<ThreadId>,
        delta: LabelDelta,
    },
    /// `messages.batchModify`.
    ModifyMessages {
        message_ids: Vec<MessageId>,
        delta: LabelDelta,
    },
    /// `threads.trash` for each thread.
    TrashThreads { thread_ids: Vec<ThreadId> },
    /// `threads.untrash` for each thread.
    UntrashThreads { thread_ids: Vec<ThreadId> },
    /// `drafts.create` (local id) or `drafts.update` (Gmail id) with the
    /// draft's *current* content read from the store at replay time, so many
    /// queued saves of one draft collapse into one upload.
    SaveDraft { draft_id: DraftId },
    /// `drafts.delete`. A no-op on the server if the draft was never pushed.
    DeleteDraft { draft_id: DraftId },
    /// Build the MIME message from the stored draft and `messages.send` it
    /// (or `drafts.send` if it has a Gmail id), then delete the local draft.
    /// Not replayed before `not_before` (the undo-send window).
    SendDraft {
        draft_id: DraftId,
        not_before: Timestamp,
    },
    /// `labels.create`. `label_id` is the `local:` id the label has in the
    /// cache until Gmail assigns one; on success the worker calls
    /// `MailStore::rebind_label(local, remote)`, which also rewrites the id
    /// inside later outbox entries (so "create label, then apply it to five
    /// threads" works offline and replays in order).
    /// Local effect: the label row is inserted (user label, zero counts).
    CreateLabel { label_id: LabelId, spec: LabelSpec },
    /// `labels.patch` with the whole spec: rename, recolour (Gmail colour),
    /// show/hide. Nesting is a rename (`a` -> `parent/a`); renaming a
    /// subtree is one entry per label (see `labels::rename_plan`).
    /// Local effect: the label row is updated.
    UpdateLabel { label_id: LabelId, spec: LabelSpec },
    /// `labels.delete`. Local effect: the label row is deleted, the label is
    /// stripped from every cached message, and shared-label links to it are
    /// removed. If the label still has a `local:` id when this is replayed
    /// (its creation never reached Gmail), the server call is skipped.
    DeleteLabel { label_id: LabelId },
    /// Snooze: `threads.modify` with `+label_id −INBOX`, where `label_id` is
    /// the account's `Romail/Snoozed` label (`ReservedLabel::Snoozed`; still
    /// `local:` if its `CreateLabel` is queued ahead of this entry).
    /// Local effect, same transaction: the delta, plus the wake time is
    /// recorded for each thread (`ThreadLocal::snoozed_until`,
    /// `MailStore::due_snoozes`). See [`crate::snooze`].
    SnoozeThreads {
        thread_ids: Vec<ThreadId>,
        label_id: LabelId,
        wake_at: Timestamp,
    },
    /// End a snooze: `threads.modify` with `−label_id +INBOX`. Queued by the
    /// worker when a wake time passes (`resurfaced_at = Some(now)`: the
    /// thread also sorts at the top of its lists) and by the user's
    /// "Unsnooze" (`None`: back to its normal position).
    /// Local effect: the delta, the wake time is forgotten, and
    /// `ThreadLocal::resurfaced_at` is set.
    UnsnoozeThreads {
        thread_ids: Vec<ThreadId>,
        label_id: LabelId,
        resurfaced_at: Option<Timestamp>,
    },
    /// Scheduled send ("send later"): exactly [`Mutation::SendDraft`], but
    /// held until `send_at` instead of the undo window, shown under
    /// "Scheduled" and in the Outbox, and cancellable/reschedulable until it
    /// leaves (`MailService::cancel_scheduled_send`, `reschedule_send`).
    /// The entry lives in the local outbox, so it survives restarts and
    /// leaves when RumoMail is running at or after `send_at` (stated in the
    /// UI: the Mac must be on; an overdue message is sent at the next
    /// start). No local effect; the draft stays a draft until sent.
    SendScheduled {
        draft_id: DraftId,
        send_at: Timestamp,
    },
    /// `settings.filters.create`. `filter_id` is the `local:` id the filter
    /// has in the cache until Gmail assigns one
    /// (`MailStore::rebind_filter`). Local effect: the filter row is
    /// inserted. Gmail API accounts only.
    CreateFilter {
        filter_id: FilterId,
        spec: FilterSpec,
    },
    /// `settings.filters.delete`. Local effect: the filter row is deleted.
    /// Skipped on the server while the id is still `local:`.
    DeleteFilter { filter_id: FilterId },
    /// `settings.updateVacation`. Local effect: the cached settings are
    /// replaced. Several queued updates collapse: only the newest pending
    /// one is sent.
    UpdateVacation { settings: VacationSettings },
}

/// Coarse classification of a [`Mutation`] for the Outbox view (icon,
/// grouping, wording).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutationKind {
    /// Archive, read state, stars, labels, move, spam, mute.
    Labels,
    Trash,
    Snooze,
    DraftSave,
    DraftDelete,
    Send,
    ScheduledSend,
    LabelDefinition,
    Filter,
    Vacation,
}

impl Mutation {
    pub fn kind(&self) -> MutationKind {
        match self {
            Mutation::ModifyThreads { .. } | Mutation::ModifyMessages { .. } => {
                MutationKind::Labels
            }
            Mutation::TrashThreads { .. } | Mutation::UntrashThreads { .. } => MutationKind::Trash,
            Mutation::SnoozeThreads { .. } | Mutation::UnsnoozeThreads { .. } => {
                MutationKind::Snooze
            }
            Mutation::SaveDraft { .. } => MutationKind::DraftSave,
            Mutation::DeleteDraft { .. } => MutationKind::DraftDelete,
            Mutation::SendDraft { .. } => MutationKind::Send,
            Mutation::SendScheduled { .. } => MutationKind::ScheduledSend,
            Mutation::CreateLabel { .. }
            | Mutation::UpdateLabel { .. }
            | Mutation::DeleteLabel { .. } => MutationKind::LabelDefinition,
            Mutation::CreateFilter { .. } | Mutation::DeleteFilter { .. } => MutationKind::Filter,
            Mutation::UpdateVacation { .. } => MutationKind::Vacation,
        }
    }

    /// What the Outbox row says the entry will do, without mail content
    /// (the view adds the subject of the thread/draft it looks up).
    pub fn title(&self) -> String {
        fn threads(verb: &str, n: usize) -> String {
            match n {
                1 => format!("{verb} 1 conversation"),
                n => format!("{verb} {n} conversations"),
            }
        }
        match self {
            Mutation::ModifyThreads { thread_ids, .. } => threads("Update", thread_ids.len()),
            Mutation::ModifyMessages { message_ids, .. } => match message_ids.len() {
                1 => "Update 1 message".into(),
                n => format!("Update {n} messages"),
            },
            Mutation::TrashThreads { thread_ids } => threads("Move to Trash:", thread_ids.len()),
            Mutation::UntrashThreads { thread_ids } => {
                threads("Restore from Trash:", thread_ids.len())
            }
            Mutation::SnoozeThreads { thread_ids, .. } => threads("Snooze", thread_ids.len()),
            Mutation::UnsnoozeThreads { thread_ids, .. } => {
                threads("Return to Inbox:", thread_ids.len())
            }
            Mutation::SaveDraft { .. } => "Save draft".into(),
            Mutation::DeleteDraft { .. } => "Discard draft".into(),
            Mutation::SendDraft { .. } => "Send message".into(),
            Mutation::SendScheduled { .. } => "Send scheduled message".into(),
            Mutation::CreateLabel { spec, .. } => format!("Create label \"{}\"", spec.name),
            Mutation::UpdateLabel { spec, .. } => format!("Update label \"{}\"", spec.name),
            Mutation::DeleteLabel { .. } => "Delete label".into(),
            Mutation::CreateFilter { spec, .. } => match spec.blocked_sender() {
                Some(sender) => format!("Block {sender}"),
                None => "Create filter".into(),
            },
            Mutation::DeleteFilter { .. } => "Delete filter".into(),
            Mutation::UpdateVacation { settings } if settings.enabled => {
                "Turn on vacation responder".into()
            }
            Mutation::UpdateVacation { .. } => "Turn off vacation responder".into(),
        }
    }

    /// When a send-type entry is due (end of the undo window, or the
    /// scheduled time); `None` for everything else.
    pub fn sends_at(&self) -> Option<Timestamp> {
        match self {
            Mutation::SendDraft { not_before, .. } => Some(*not_before),
            Mutation::SendScheduled { send_at, .. } => Some(*send_at),
            _ => None,
        }
    }

    /// Whether this entry sends mail (`SendDraft` or `SendScheduled`). The
    /// engine applies the same exactly-once rules to both.
    pub fn is_send(&self) -> bool {
        self.sends_at().is_some()
    }

    /// The filter this mutation creates or deletes.
    pub fn filter_id(&self) -> Option<&FilterId> {
        match self {
            Mutation::CreateFilter { filter_id, .. } | Mutation::DeleteFilter { filter_id } => {
                Some(filter_id)
            }
            _ => None,
        }
    }

    /// Replace filter id `from` by `to` (after `filters.create` assigned a
    /// real id). Returns whether anything changed. Used by
    /// `MailStore::rebind_filter` on pending outbox entries.
    pub fn rebind_filter(&mut self, from: &FilterId, to: &FilterId) -> bool {
        match self {
            Mutation::CreateFilter { filter_id, .. } | Mutation::DeleteFilter { filter_id }
                if filter_id == from =>
            {
                *filter_id = to.clone();
                true
            }
            _ => false,
        }
    }

    /// The effect on message labels in the local cache, if this mutation is a
    /// label change. Trash and untrash are modelled as label deltas locally:
    /// trash = +TRASH −INBOX, untrash = −TRASH +INBOX. The mock server
    /// implements the same rule so tests are deterministic; against real
    /// Gmail the next sync reconciles any difference.
    pub fn label_delta(&self) -> Option<LabelDelta> {
        match self {
            Mutation::ModifyThreads { delta, .. } | Mutation::ModifyMessages { delta, .. } => {
                Some(delta.clone())
            }
            Mutation::TrashThreads { .. } => Some(LabelDelta::new(
                &[system_labels::TRASH],
                &[system_labels::INBOX],
            )),
            Mutation::UntrashThreads { .. } => Some(LabelDelta::new(
                &[system_labels::INBOX],
                &[system_labels::TRASH],
            )),
            Mutation::SnoozeThreads { label_id, .. } => Some(LabelDelta {
                add: vec![label_id.clone()],
                remove: vec![LabelId::new(system_labels::INBOX)],
            }),
            Mutation::UnsnoozeThreads { label_id, .. } => Some(LabelDelta {
                add: vec![LabelId::new(system_labels::INBOX)],
                remove: vec![label_id.clone()],
            }),
            Mutation::SaveDraft { .. }
            | Mutation::DeleteDraft { .. }
            | Mutation::SendDraft { .. }
            | Mutation::SendScheduled { .. }
            | Mutation::CreateLabel { .. }
            | Mutation::UpdateLabel { .. }
            | Mutation::DeleteLabel { .. }
            | Mutation::CreateFilter { .. }
            | Mutation::DeleteFilter { .. }
            | Mutation::UpdateVacation { .. } => None,
        }
    }

    /// The label this mutation creates, edits or deletes, if it is a label
    /// definition mutation (not the labels a `Modify*` adds/removes).
    pub fn label_id(&self) -> Option<&LabelId> {
        match self {
            Mutation::CreateLabel { label_id, .. }
            | Mutation::UpdateLabel { label_id, .. }
            | Mutation::DeleteLabel { label_id } => Some(label_id),
            _ => None,
        }
    }

    /// Whether this is a label definition mutation (create/update/delete).
    pub fn is_label_edit(&self) -> bool {
        self.label_id().is_some()
    }

    /// Replace label id `from` by `to` wherever this mutation mentions it
    /// (the edited label, or inside a label delta). Returns whether anything
    /// changed. Used by `MailStore::rebind_label` on pending outbox entries.
    pub fn rebind_label(&mut self, from: &LabelId, to: &LabelId) -> bool {
        fn swap(id: &mut LabelId, from: &LabelId, to: &LabelId) -> bool {
            if id == from {
                *id = to.clone();
                true
            } else {
                false
            }
        }
        match self {
            Mutation::ModifyThreads { delta, .. } | Mutation::ModifyMessages { delta, .. } => {
                let mut changed = false;
                for id in delta.add.iter_mut().chain(delta.remove.iter_mut()) {
                    changed |= swap(id, from, to);
                }
                changed
            }
            Mutation::CreateLabel { label_id, .. }
            | Mutation::UpdateLabel { label_id, .. }
            | Mutation::DeleteLabel { label_id }
            | Mutation::SnoozeThreads { label_id, .. }
            | Mutation::UnsnoozeThreads { label_id, .. } => swap(label_id, from, to),
            Mutation::CreateFilter { spec, .. } => spec.rebind_label(from, to),
            Mutation::TrashThreads { .. }
            | Mutation::UntrashThreads { .. }
            | Mutation::SaveDraft { .. }
            | Mutation::DeleteDraft { .. }
            | Mutation::SendDraft { .. }
            | Mutation::SendScheduled { .. }
            | Mutation::DeleteFilter { .. }
            | Mutation::UpdateVacation { .. } => false,
        }
    }

    /// Threads whose every message is affected by [`Self::label_delta`].
    pub fn thread_ids(&self) -> &[ThreadId] {
        match self {
            Mutation::ModifyThreads { thread_ids, .. }
            | Mutation::TrashThreads { thread_ids }
            | Mutation::UntrashThreads { thread_ids }
            | Mutation::SnoozeThreads { thread_ids, .. }
            | Mutation::UnsnoozeThreads { thread_ids, .. } => thread_ids,
            _ => &[],
        }
    }

    /// Individual messages affected by [`Self::label_delta`].
    pub fn message_ids(&self) -> &[MessageId] {
        match self {
            Mutation::ModifyMessages { message_ids, .. } => message_ids,
            _ => &[],
        }
    }

    /// The draft this mutation concerns, if any.
    pub fn draft_id(&self) -> Option<&DraftId> {
        match self {
            Mutation::SaveDraft { draft_id }
            | Mutation::DeleteDraft { draft_id }
            | Mutation::SendDraft { draft_id, .. }
            | Mutation::SendScheduled { draft_id, .. } => Some(draft_id),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutationState {
    /// Waiting to be sent (possibly after a failed attempt).
    Pending,
    /// Gave up after a permanent error; kept for display until dismissed.
    Failed,
}

/// An outbox row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMutation {
    pub id: MutationId,
    pub account_id: AccountId,
    pub mutation: Mutation,
    pub state: MutationState,
    pub created_at: Timestamp,
    /// Number of attempts made so far.
    pub attempts: u32,
    /// Earliest time of the next attempt (backoff / undo-send window).
    pub next_attempt_at: Timestamp,
    pub last_error: Option<String>,
    /// **(Round 4: A10 and the SMTP / UIDVALIDITY leftovers)** Why a
    /// `Failed` entry failed, so the Outbox can offer the right default
    /// ("Try again" for transient, "Edit message" for permanent, a clear
    /// choice for "may have been sent"). `None` for pending entries and for
    /// rows written before round 4 (treated as `Permanent`). Stored in the
    /// v7 `outbox.failure` column (engine-items).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<FailureKind>,
}

/// **(Round 4)** Classification of a failed outbox entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// Retries ran out on network / 4xx-rate-limit / 5xx-transient errors:
    /// trying again may work ("Try again" is the primary button).
    Transient,
    /// The server refused it (SMTP 5xx, Gmail 4xx other than 429): the
    /// message must change ("Edit message" is the primary button).
    Permanent,
    /// Plain SMTP: the connection dropped after `DATA` but before the final
    /// reply. The message **may have been sent**; it is never retried
    /// automatically and the user chooses (check Sent, send again, discard).
    MaybeSent,
    /// IMAP: the target's UIDs went stale after a UIDVALIDITY change and the
    /// entry could not be remapped by Message-ID. `last_error` says which
    /// mailbox; nothing is dropped silently.
    StaleTarget,
}

/// **(A14, round 4)** What the caller of [`MailAction::toast_text`] knows
/// about the targets, taken from what is on screen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToastContext {
    /// Subject of the single target conversation (ignored for bulk).
    pub subject: Option<String>,
    /// Display names of the labels the action adds / moves to, in order.
    pub label_names: Vec<String>,
    /// The snooze time as the user reads it ("Mon 08:00"), local time.
    pub until: Option<String>,
}

impl FailureKind {
    /// Whether "Try again" is the primary action.
    pub fn retry_is_default(self) -> bool {
        matches!(self, FailureKind::Transient)
    }
}

impl PendingMutation {
    /// The failure class of a failed entry (`Permanent` when unknown).
    pub fn failure_kind(&self) -> Option<FailureKind> {
        self.is_failed()
            .then(|| self.failure.unwrap_or(FailureKind::Permanent))
    }

    pub fn is_failed(&self) -> bool {
        self.state == MutationState::Failed
    }

    /// Whether the Outbox view lists this entry. Failures always; pending
    /// sends and scheduled sends always; other pending work only once it
    /// has been tried and is waiting to be retried (a healthy queue drains
    /// in well under a second and would only flicker).
    pub fn shows_in_outbox(&self) -> bool {
        self.is_failed() || self.mutation.is_send() || self.attempts > 0
    }

    /// The threads this entry changes, as keys (for per-thread indicators).
    pub fn thread_keys(&self) -> impl Iterator<Item = ThreadKey> + '_ {
        self.mutation
            .thread_ids()
            .iter()
            .map(|id| ThreadKey::new(self.account_id, id.clone()))
    }
}

/// The threads with a **failed** change, each with the id of its oldest
/// failed entry: what the thread list and reader mark with a failure badge
/// (click: open the Outbox at that entry). Computed from
/// `MailStore::list_mutations`.
pub fn failed_threads(outbox: &[PendingMutation]) -> Vec<(ThreadKey, MutationId)> {
    let mut out: Vec<(ThreadKey, MutationId)> = Vec::new();
    for entry in outbox.iter().filter(|e| e.is_failed()) {
        for key in entry.thread_keys() {
            if !out.iter().any(|(k, _)| *k == key) {
                out.push((key, entry.id));
            }
        }
    }
    out
}

/// A user intent on one or more threads. Threads may belong to different
/// accounts (unified inbox); the service groups them per account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum MailAction {
    /// Remove from Inbox (`e`).
    Archive { threads: Vec<ThreadKey> },
    /// Put back in the Inbox (undo of archive; "move to inbox").
    Unarchive { threads: Vec<ThreadKey> },
    /// Move to Trash (`#`).
    Trash { threads: Vec<ThreadKey> },
    /// Restore from Trash.
    Untrash { threads: Vec<ThreadKey> },
    /// Mark as spam (`!`): +SPAM −INBOX.
    MarkSpam { threads: Vec<ThreadKey> },
    /// Not spam: −SPAM +INBOX.
    UnmarkSpam { threads: Vec<ThreadKey> },
    /// Mark every message read (`read = true`) or the thread unread (`shift-u`).
    SetRead { threads: Vec<ThreadKey>, read: bool },
    /// Star / unstar (`s`). Starring stars the newest message; unstarring
    /// removes the star from every message.
    SetStarred {
        threads: Vec<ThreadKey>,
        starred: bool,
    },
    /// Mark important / not important.
    SetImportant {
        threads: Vec<ThreadKey>,
        important: bool,
    },
    /// Add and/or remove arbitrary labels (`l`).
    ModifyLabels {
        threads: Vec<ThreadKey>,
        delta: LabelDelta,
    },
    /// Move (`v`): add `to`, remove `from` (usually the current view's label).
    Move {
        threads: Vec<ThreadKey>,
        from: Option<LabelId>,
        to: LabelId,
    },
    /// Add and/or remove **shared labels** (see [`crate::shared`]). For each
    /// thread the service translates them to the Gmail labels linked in that
    /// thread's account (`shared::resolve_shared_delta`), linking the account
    /// first (find-or-create the label by name) when a shared label to add
    /// has no link there yet. The undo actions in the receipt are ordinary
    /// per-account `ModifyLabels`.
    ModifySharedLabels {
        threads: Vec<ThreadKey>,
        add: Vec<SharedLabelId>,
        remove: Vec<SharedLabelId>,
    },
    /// Hide until `wake_at` (`h`): the service validates the time
    /// (`snooze::validate_wake_time`), makes sure each account has its
    /// `Romail/Snoozed` label (queueing `CreateLabel` on first use) and
    /// queues `Mutation::SnoozeThreads`. Re-snoozing a snoozed thread just
    /// changes its wake time. Undo: [`MailAction::Unsnooze`] (or `Snooze`
    /// with the previous time).
    Snooze {
        threads: Vec<ThreadKey>,
        wake_at: Timestamp,
    },
    /// Bring snoozed threads back to the Inbox now, at their normal
    /// position. Threads that are not snoozed are skipped.
    Unsnooze { threads: Vec<ThreadKey> },
    /// Mute (`m`): `+Romail/Muted −INBOX`, queued as an ordinary
    /// `Mutation::ModifyThreads` (mute is nothing but a label; the sync
    /// worker archives new mail arriving in a thread that carries it and
    /// does not announce it). Unmute removes the label and leaves the thread
    /// where it is.
    SetMuted {
        threads: Vec<ThreadKey>,
        muted: bool,
    },
}

impl MailAction {
    pub fn threads(&self) -> &[ThreadKey] {
        match self {
            MailAction::Archive { threads }
            | MailAction::Unarchive { threads }
            | MailAction::Trash { threads }
            | MailAction::Untrash { threads }
            | MailAction::MarkSpam { threads }
            | MailAction::UnmarkSpam { threads }
            | MailAction::SetRead { threads, .. }
            | MailAction::SetStarred { threads, .. }
            | MailAction::SetImportant { threads, .. }
            | MailAction::ModifyLabels { threads, .. }
            | MailAction::Move { threads, .. }
            | MailAction::ModifySharedLabels { threads, .. }
            | MailAction::Snooze { threads, .. }
            | MailAction::Unsnooze { threads }
            | MailAction::SetMuted { threads, .. } => threads,
        }
    }

    /// Short past-tense description for the undo toast ("Archived", ...).
    pub fn describe(&self) -> &'static str {
        match self {
            MailAction::Archive { .. } => "Archived",
            MailAction::Unarchive { .. } => "Moved to Inbox",
            MailAction::Trash { .. } => "Moved to Trash",
            MailAction::Untrash { .. } => "Restored from Trash",
            MailAction::MarkSpam { .. } => "Marked as spam",
            MailAction::UnmarkSpam { .. } => "Marked as not spam",
            MailAction::SetRead { read: true, .. } => "Marked as read",
            MailAction::SetRead { read: false, .. } => "Marked as unread",
            MailAction::SetStarred { starred: true, .. } => "Starred",
            MailAction::SetStarred { starred: false, .. } => "Unstarred",
            MailAction::SetImportant {
                important: true, ..
            } => "Marked as important",
            MailAction::SetImportant {
                important: false, ..
            } => "Marked as not important",
            MailAction::ModifyLabels { .. } | MailAction::ModifySharedLabels { .. } => {
                "Labels changed"
            }
            MailAction::Move { .. } => "Moved",
            MailAction::Snooze { .. } => "Snoozed",
            MailAction::Unsnooze { .. } => "Moved back to Inbox",
            MailAction::SetMuted { muted: true, .. } => "Muted",
            MailAction::SetMuted { muted: false, .. } => "Unmuted",
        }
    }

    /// **(A14, round 4)** The specific toast text: `Archived "Hiring
    /// loop…"`, "Archived 3 conversations", `Moved "Q3 plan" to
    /// Projects/Atlas`, "Added Travel to 2 conversations", `Snoozed "Hi"
    /// until Mon 08:00`, "Marked 12 as read". The caller fills
    /// [`ToastContext`] from what it already shows (no store reads).
    ///
    /// One conversation is named by its subject (one line, at most 40
    /// characters, quoted); without a subject the text is the short form
    /// ("Archived", "Moved to Trash"). Several are counted. Destinations
    /// come from `context.label_names` (falling back to the friendly name
    /// of a system label, then to no destination), the snooze time from
    /// `context.until`.
    pub fn toast_text(&self, context: &ToastContext) -> String {
        let count = self.threads().len();
        // What the sentence is about: `"Subject"`, `N conversations`, or
        // nothing (one conversation whose subject the caller did not give).
        let target: Option<String> = if count == 1 {
            context.subject.as_deref().map(toast_subject)
        } else {
            Some(format!("{count} conversations"))
        };
        // "Marked 12 as read": the mark family counts without the noun.
        let marked: Option<String> = if count == 1 {
            target.clone()
        } else {
            Some(count.to_string())
        };
        let names = |fallback: &[LabelId]| -> Option<String> {
            let mut names: Vec<&str> = context
                .label_names
                .iter()
                .map(String::as_str)
                .filter(|n| !n.trim().is_empty())
                .collect();
            if names.is_empty() {
                names = fallback
                    .iter()
                    .filter_map(|id| crate::model::system_label_display_name(id.as_str()))
                    .collect();
            }
            match names.as_slice() {
                [] => None,
                [one] => Some((*one).to_owned()),
                [rest @ .., last] => Some(format!("{} and {last}", rest.join(", "))),
            }
        };
        // `verb [target] [tail]`, single spaces.
        let say = |verb: &str, target: Option<&str>, tail: &str| -> String {
            let mut out = verb.to_owned();
            if let Some(target) = target {
                out.push(' ');
                out.push_str(target);
            }
            if !tail.is_empty() {
                out.push(' ');
                out.push_str(tail);
            }
            out
        };
        let t = target.as_deref();
        let m = marked.as_deref();
        match self {
            MailAction::Archive { .. } => say("Archived", t, ""),
            MailAction::Unarchive { .. } => say("Moved", t, "to Inbox"),
            MailAction::Trash { .. } => say("Moved", t, "to Trash"),
            MailAction::Untrash { .. } => say("Restored", t, "from Trash"),
            MailAction::MarkSpam { .. } => say("Marked", m, "as spam"),
            MailAction::UnmarkSpam { .. } => say("Marked", m, "as not spam"),
            MailAction::SetRead { read: true, .. } => say("Marked", m, "as read"),
            MailAction::SetRead { read: false, .. } => say("Marked", m, "as unread"),
            MailAction::SetStarred { starred: true, .. } => say("Starred", t, ""),
            MailAction::SetStarred { starred: false, .. } => say("Unstarred", t, ""),
            MailAction::SetImportant {
                important: true, ..
            } => say("Marked", m, "as important"),
            MailAction::SetImportant {
                important: false, ..
            } => say("Marked", m, "as not important"),
            MailAction::ModifyLabels { delta, .. } => label_toast(
                &say,
                t,
                delta.add.len(),
                delta.remove.len(),
                names(&delta.add),
            ),
            MailAction::ModifySharedLabels { add, remove, .. } => {
                label_toast(&say, t, add.len(), remove.len(), names(&[]))
            }
            MailAction::Move { to, .. } => match names(std::slice::from_ref(to)) {
                Some(to) => say("Moved", t, &format!("to {to}")),
                None => say("Moved", t, ""),
            },
            MailAction::Snooze { .. } => match context.until.as_deref().map(str::trim) {
                Some(until) if !until.is_empty() => say("Snoozed", t, &format!("until {until}")),
                _ => say("Snoozed", t, ""),
            },
            MailAction::Unsnooze { .. } => say("Moved", t, "back to Inbox"),
            MailAction::SetMuted { muted: true, .. } => say("Muted", t, ""),
            MailAction::SetMuted { muted: false, .. } => say("Unmuted", t, ""),
        }
    }

    /// The thread-level label delta this action applies, for the actions that
    /// are a plain "apply this delta to every message of each thread".
    ///
    /// `None` for [`MailAction::Trash`]/[`MailAction::Untrash`] (they map to
    /// `Mutation::TrashThreads`/`UntrashThreads`), for
    /// `SetStarred { starred: true }` (message-level: only the newest message
    /// is starred, via `Mutation::ModifyMessages`), for
    /// [`MailAction::ModifySharedLabels`] and for snooze/mute (the label id
    /// differs per account).
    pub fn thread_delta(&self) -> Option<LabelDelta> {
        use system_labels::*;
        Some(match self {
            MailAction::Archive { .. } => LabelDelta::new(&[], &[INBOX]),
            MailAction::Unarchive { .. } => LabelDelta::new(&[INBOX], &[]),
            MailAction::MarkSpam { .. } => LabelDelta::new(&[SPAM], &[INBOX]),
            MailAction::UnmarkSpam { .. } => LabelDelta::new(&[INBOX], &[SPAM]),
            MailAction::SetRead { read: true, .. } => LabelDelta::new(&[], &[UNREAD]),
            MailAction::SetRead { read: false, .. } => LabelDelta::new(&[UNREAD], &[]),
            MailAction::SetStarred { starred: false, .. } => LabelDelta::new(&[], &[STARRED]),
            MailAction::SetImportant {
                important: true, ..
            } => LabelDelta::new(&[IMPORTANT], &[]),
            MailAction::SetImportant {
                important: false, ..
            } => LabelDelta::new(&[], &[IMPORTANT]),
            MailAction::ModifyLabels { delta, .. } => delta.clone(),
            MailAction::Move { from, to, .. } => LabelDelta {
                add: vec![to.clone()],
                remove: from.iter().cloned().collect(),
            },
            MailAction::Trash { .. }
            | MailAction::Untrash { .. }
            | MailAction::SetStarred { starred: true, .. }
            | MailAction::ModifySharedLabels { .. }
            | MailAction::Snooze { .. }
            | MailAction::Unsnooze { .. }
            | MailAction::SetMuted { .. } => return None,
        })
    }
}

/// A subject as the toast quotes it: one line, control characters dropped,
/// at most 40 characters (an ellipsis marks the cut), `(no subject)` when
/// blank.
fn toast_subject(subject: &str) -> String {
    const MAX: usize = 40;
    let line: String = subject
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if line.is_empty() {
        return "(no subject)".to_owned();
    }
    if line.chars().count() <= MAX {
        return format!("\"{line}\"");
    }
    let cut: String = line.chars().take(MAX - 1).collect();
    format!("\"{}…\"", cut.trim_end())
}

/// The label-change toast: "Added Travel to …", "Removed a label from …",
/// "Changed labels on …".
fn label_toast(
    say: &dyn Fn(&str, Option<&str>, &str) -> String,
    target: Option<&str>,
    added: usize,
    removed: usize,
    added_names: Option<String>,
) -> String {
    let on = |preposition: &str| target.map(|t| format!("{preposition} {t}"));
    match (added, removed, added_names) {
        (1.., 0, Some(names)) => say("Added", Some(&names), &on("to").unwrap_or_default()),
        (0, 1, _) => say("Removed a label", on("from").as_deref(), ""),
        (0, 2.., _) => say(
            &format!("Removed {removed} labels"),
            on("from").as_deref(),
            "",
        ),
        _ => say("Changed labels", on("on").as_deref(), ""),
    }
}

/// Returned by `MailService::apply`. Holding on to it allows undo.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionReceipt {
    /// What was done, for the toast.
    pub description: String,
    /// Number of threads actually changed.
    pub affected: usize,
    /// Actions that restore the previous state when applied in order. They
    /// are computed from the state *before* the action (e.g. marking five
    /// threads read only un-reads the ones that were unread).
    pub undo: Vec<MailAction>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<LabelId> {
        v.iter().map(|s| LabelId::new(*s)).collect()
    }

    #[test]
    fn delta_apply_and_inverse() {
        let mut labels = ids(&["INBOX", "UNREAD", "Label_1"]);
        let d = LabelDelta::new(&["STARRED", "Label_1"], &["UNREAD", "MISSING"]);
        assert!(d.apply_to(&mut labels));
        assert_eq!(labels, ids(&["INBOX", "Label_1", "STARRED"]));
        // Idempotent.
        assert!(!d.apply_to(&mut labels));
        assert_eq!(
            d.inverse(),
            LabelDelta::new(&["UNREAD", "MISSING"], &["STARRED", "Label_1"])
        );
        assert!(LabelDelta::default().is_empty());
        assert!(!LabelDelta::default().apply_to(&mut labels));
    }

    #[test]
    fn mutation_json_is_stable() {
        let m = Mutation::ModifyThreads {
            thread_ids: vec![ThreadId::new("t1")],
            delta: LabelDelta::new(&[], &["INBOX"]),
        };
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(
            json,
            r#"{"op":"modify_threads","thread_ids":["t1"],"delta":{"add":[],"remove":["INBOX"]}}"#
        );
        assert_eq!(serde_json::from_str::<Mutation>(&json).unwrap(), m);

        let s = Mutation::SendDraft {
            draft_id: DraftId::new("local:9"),
            not_before: Timestamp(5),
        };
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(
            json,
            r#"{"op":"send_draft","draft_id":"local:9","not_before":5}"#
        );
        assert_eq!(serde_json::from_str::<Mutation>(&json).unwrap(), s);
    }

    #[test]
    fn label_mutations_json_and_rebinding() {
        let spec = LabelSpec {
            name: "Work/Clients".into(),
            color: Some(crate::model::LabelColor {
                background: "#16a766".into(),
                text: "#ffffff".into(),
            }),
            show_in_sidebar: true,
        };
        let mut create = Mutation::CreateLabel {
            label_id: LabelId::new("local:7"),
            spec: spec.clone(),
        };
        let json = serde_json::to_string(&create).unwrap();
        assert_eq!(
            json,
            concat!(
                r#"{"op":"create_label","label_id":"local:7","spec":{"name":"Work/Clients","#,
                r##""color":{"background":"#16a766","text":"#ffffff"},"show_in_sidebar":true}}"##
            )
        );
        assert_eq!(serde_json::from_str::<Mutation>(&json).unwrap(), create);
        assert_eq!(
            serde_json::to_string(&Mutation::DeleteLabel {
                label_id: LabelId::new("Label_3")
            })
            .unwrap(),
            r#"{"op":"delete_label","label_id":"Label_3"}"#
        );
        assert_eq!(create.label_delta(), None);
        assert!(create.is_label_edit());
        assert!(create.thread_ids().is_empty() && create.draft_id().is_none());

        // Gmail assigned Label_40 to local:7: later entries follow.
        let (local, remote) = (LabelId::new("local:7"), LabelId::new("Label_40"));
        assert!(create.rebind_label(&local, &remote));
        assert_eq!(create.label_id(), Some(&remote));
        let mut apply = Mutation::ModifyThreads {
            thread_ids: vec![ThreadId::new("t1")],
            delta: LabelDelta::new(&["local:7", "STARRED"], &["local:7"]),
        };
        assert!(!apply.is_label_edit());
        assert!(apply.rebind_label(&local, &remote));
        assert_eq!(
            apply.label_delta(),
            Some(LabelDelta::new(&["Label_40", "STARRED"], &["Label_40"]))
        );
        assert!(
            !apply.rebind_label(&local, &remote),
            "nothing left to rewrite"
        );
        let mut update = Mutation::UpdateLabel {
            label_id: LabelId::new("Label_1"),
            spec,
        };
        assert!(!update.rebind_label(&local, &remote));
        let mut trash = Mutation::TrashThreads { thread_ids: vec![] };
        assert!(!trash.rebind_label(&local, &remote));
    }

    #[test]
    fn snooze_and_schedule_mutations() {
        let snoozed = LabelId::new("local:s");
        let mut snooze = Mutation::SnoozeThreads {
            thread_ids: vec![ThreadId::new("t1")],
            label_id: snoozed.clone(),
            wake_at: Timestamp(9_000),
        };
        assert_eq!(
            serde_json::to_string(&snooze).unwrap(),
            r#"{"op":"snooze_threads","thread_ids":["t1"],"label_id":"local:s","wake_at":9000}"#
        );
        assert_eq!(
            snooze.label_delta(),
            Some(LabelDelta::new(&["local:s"], &["INBOX"]))
        );
        assert_eq!(snooze.thread_ids(), &[ThreadId::new("t1")]);
        assert_eq!(snooze.kind(), MutationKind::Snooze);
        // The reserved label gets its Gmail id while the snooze is queued.
        assert!(snooze.rebind_label(&snoozed, &LabelId::new("Label_5")));
        let wake = Mutation::UnsnoozeThreads {
            thread_ids: vec![ThreadId::new("t1")],
            label_id: LabelId::new("Label_5"),
            resurfaced_at: Some(Timestamp(9_000)),
        };
        assert_eq!(
            wake.label_delta(),
            snooze.label_delta().map(|d| d.inverse())
        );
        assert_eq!(wake.title(), "Return to Inbox: 1 conversation");

        let later = Mutation::SendScheduled {
            draft_id: DraftId::new("local:9"),
            send_at: Timestamp(77),
        };
        assert_eq!(
            serde_json::to_string(&later).unwrap(),
            r#"{"op":"send_scheduled","draft_id":"local:9","send_at":77}"#
        );
        assert!(later.is_send());
        assert_eq!(later.sends_at(), Some(Timestamp(77)));
        assert_eq!(later.draft_id(), Some(&DraftId::new("local:9")));
        assert_eq!(later.label_delta(), None);
        let now = Mutation::SendDraft {
            draft_id: DraftId::new("local:9"),
            not_before: Timestamp(5),
        };
        assert!(now.is_send() && now.kind() == MutationKind::Send);
        assert!(!snooze.is_send());

        let threads = vec![ThreadKey::new(AccountId(1), "t1")];
        let action = MailAction::Snooze {
            threads: threads.clone(),
            wake_at: Timestamp(9_000),
        };
        assert_eq!(action.thread_delta(), None);
        assert_eq!(action.describe(), "Snoozed");
        assert_eq!(action.threads(), threads.as_slice());
        assert_eq!(
            MailAction::SetMuted {
                threads,
                muted: true
            }
            .describe(),
            "Muted"
        );
    }

    #[test]
    fn filter_and_vacation_mutations() {
        let spec = FilterSpec::block_sender("loud@example.com").unwrap();
        let mut create = Mutation::CreateFilter {
            filter_id: FilterId::new("local:f1"),
            spec,
        };
        assert_eq!(create.title(), "Block loud@example.com");
        assert_eq!(create.kind(), MutationKind::Filter);
        let json = serde_json::to_string(&create).unwrap();
        assert!(json.starts_with(r#"{"op":"create_filter","filter_id":"local:f1","spec":{"#));
        assert_eq!(serde_json::from_str::<Mutation>(&json).unwrap(), create);
        let (local, remote) = (FilterId::new("local:f1"), FilterId::new("ANe1Bmg"));
        let mut delete = Mutation::DeleteFilter {
            filter_id: local.clone(),
        };
        assert!(create.rebind_filter(&local, &remote));
        assert!(delete.rebind_filter(&local, &remote));
        assert_eq!(delete.filter_id(), Some(&remote));
        assert!(!delete.rebind_filter(&local, &remote));

        // A filter that applies a label follows the label's rebind.
        let mut labelled = Mutation::CreateFilter {
            filter_id: FilterId::new("local:f2"),
            spec: FilterSpec {
                criteria: crate::filters::FilterCriteria {
                    from: Some("a@b.c".into()),
                    ..Default::default()
                },
                action: crate::filters::FilterAction {
                    add_label_ids: vec![LabelId::new("local:7")],
                    ..Default::default()
                },
            },
        };
        assert!(labelled.rebind_label(&LabelId::new("local:7"), &LabelId::new("Label_40")));
        assert_eq!(labelled.title(), "Create filter");

        let vacation = Mutation::UpdateVacation {
            settings: VacationSettings {
                enabled: true,
                subject: "Away".into(),
                ..Default::default()
            },
        };
        assert_eq!(vacation.title(), "Turn on vacation responder");
        assert_eq!(vacation.kind(), MutationKind::Vacation);
        let json = serde_json::to_string(&vacation).unwrap();
        assert_eq!(serde_json::from_str::<Mutation>(&json).unwrap(), vacation);
    }

    #[test]
    fn outbox_view_rules() {
        let entry =
            |id: i64, mutation: Mutation, state: MutationState, attempts: u32| PendingMutation {
                id: MutationId(id),
                account_id: AccountId(2),
                mutation,
                state,
                created_at: Timestamp(0),
                attempts,
                next_attempt_at: Timestamp(0),
                last_error: None,
                failure: None,
            };
        let archive = |threads: &[&str]| Mutation::ModifyThreads {
            thread_ids: threads.iter().map(|t| ThreadId::new(*t)).collect(),
            delta: LabelDelta::new(&[], &["INBOX"]),
        };
        let outbox = vec![
            entry(1, archive(&["t1"]), MutationState::Pending, 0),
            entry(2, archive(&["t2", "t3"]), MutationState::Failed, 4),
            entry(3, archive(&["t3"]), MutationState::Failed, 1),
            entry(4, archive(&["t4"]), MutationState::Pending, 2),
            entry(
                5,
                Mutation::SendDraft {
                    draft_id: DraftId::new("local:1"),
                    not_before: Timestamp(0),
                },
                MutationState::Pending,
                0,
            ),
        ];
        let shown: Vec<i64> = outbox
            .iter()
            .filter(|e| e.shows_in_outbox())
            .map(|e| e.id.0)
            .collect();
        assert_eq!(shown, [2, 3, 4, 5], "a fresh label change is not listed");
        assert_eq!(
            failed_threads(&outbox),
            vec![
                (ThreadKey::new(AccountId(2), "t2"), MutationId(2)),
                (ThreadKey::new(AccountId(2), "t3"), MutationId(2)),
            ]
        );
        assert_eq!(outbox[1].mutation.title(), "Update 2 conversations");
        assert_eq!(outbox[4].mutation.title(), "Send message");
    }

    #[test]
    fn shared_label_action_has_no_single_delta() {
        let threads = vec![
            ThreadKey::new(AccountId(1), "t1"),
            ThreadKey::new(AccountId(2), "t2"),
        ];
        let a = MailAction::ModifySharedLabels {
            threads: threads.clone(),
            add: vec![SharedLabelId(3)],
            remove: vec![],
        };
        assert_eq!(a.thread_delta(), None);
        assert_eq!(a.threads(), threads.as_slice());
        assert_eq!(a.describe(), "Labels changed");
        let json = serde_json::to_string(&a).unwrap();
        assert!(
            json.starts_with(r#"{"action":"modify_shared_labels","#),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<MailAction>(&json).unwrap(), a);
    }

    #[test]
    fn trash_is_modelled_as_label_delta() {
        let t = Mutation::TrashThreads {
            thread_ids: vec![ThreadId::new("t1")],
        };
        assert_eq!(
            t.label_delta(),
            Some(LabelDelta::new(&["TRASH"], &["INBOX"]))
        );
        assert_eq!(t.thread_ids(), &[ThreadId::new("t1")]);
        assert!(t.message_ids().is_empty());
        let u = Mutation::UntrashThreads { thread_ids: vec![] };
        assert_eq!(u.label_delta(), t.label_delta().map(|d| d.inverse()));
        let d = Mutation::SaveDraft {
            draft_id: DraftId::new("local:1"),
        };
        assert_eq!(d.label_delta(), None);
        assert_eq!(d.draft_id(), Some(&DraftId::new("local:1")));
    }

    #[test]
    fn action_deltas() {
        let threads = vec![ThreadKey::new(AccountId(1), "t1")];
        let a = MailAction::Archive {
            threads: threads.clone(),
        };
        assert_eq!(a.thread_delta(), Some(LabelDelta::new(&[], &["INBOX"])));
        assert_eq!(a.describe(), "Archived");
        assert_eq!(a.threads(), threads.as_slice());

        let mv = MailAction::Move {
            threads: threads.clone(),
            from: Some(LabelId::new("INBOX")),
            to: LabelId::new("Label_2"),
        };
        assert_eq!(
            mv.thread_delta(),
            Some(LabelDelta::new(&["Label_2"], &["INBOX"]))
        );

        assert_eq!(
            MailAction::Trash {
                threads: threads.clone()
            }
            .thread_delta(),
            None
        );
        assert_eq!(
            MailAction::SetStarred {
                threads,
                starred: true
            }
            .thread_delta(),
            None
        );
    }

    // ----- A14 toast text ---------------------------------------------------

    fn keys(n: usize) -> Vec<ThreadKey> {
        (0..n)
            .map(|i| ThreadKey::new(AccountId(1), format!("t{i}").as_str()))
            .collect()
    }

    /// Every action, built for `n` threads.
    fn every_action(n: usize) -> Vec<(MailAction, ToastContext)> {
        let threads = keys(n);
        let named = |names: &[&str]| ToastContext {
            subject: Some("Hiring loop".into()),
            label_names: names.iter().map(|s| (*s).to_owned()).collect(),
            until: None,
        };
        let plain = named(&[]);
        vec![
            (
                MailAction::Archive {
                    threads: threads.clone(),
                },
                plain.clone(),
            ),
            (
                MailAction::Unarchive {
                    threads: threads.clone(),
                },
                plain.clone(),
            ),
            (
                MailAction::Trash {
                    threads: threads.clone(),
                },
                plain.clone(),
            ),
            (
                MailAction::Untrash {
                    threads: threads.clone(),
                },
                plain.clone(),
            ),
            (
                MailAction::MarkSpam {
                    threads: threads.clone(),
                },
                plain.clone(),
            ),
            (
                MailAction::UnmarkSpam {
                    threads: threads.clone(),
                },
                plain.clone(),
            ),
            (
                MailAction::SetRead {
                    threads: threads.clone(),
                    read: true,
                },
                plain.clone(),
            ),
            (
                MailAction::SetRead {
                    threads: threads.clone(),
                    read: false,
                },
                plain.clone(),
            ),
            (
                MailAction::SetStarred {
                    threads: threads.clone(),
                    starred: true,
                },
                plain.clone(),
            ),
            (
                MailAction::SetStarred {
                    threads: threads.clone(),
                    starred: false,
                },
                plain.clone(),
            ),
            (
                MailAction::SetImportant {
                    threads: threads.clone(),
                    important: true,
                },
                plain.clone(),
            ),
            (
                MailAction::SetImportant {
                    threads: threads.clone(),
                    important: false,
                },
                plain.clone(),
            ),
            (
                MailAction::ModifyLabels {
                    threads: threads.clone(),
                    delta: LabelDelta::new(&["Label_7"], &[]),
                },
                named(&["Travel"]),
            ),
            (
                MailAction::ModifySharedLabels {
                    threads: threads.clone(),
                    add: vec![SharedLabelId(1), SharedLabelId(2)],
                    remove: vec![],
                },
                named(&["Travel", "Work"]),
            ),
            (
                MailAction::Move {
                    threads: threads.clone(),
                    from: Some(LabelId::new("INBOX")),
                    to: LabelId::new("Label_9"),
                },
                named(&["Projects/Atlas"]),
            ),
            (
                MailAction::Snooze {
                    threads: threads.clone(),
                    wake_at: Timestamp(0),
                },
                ToastContext {
                    until: Some("Mon 08:00".into()),
                    ..plain.clone()
                },
            ),
            (
                MailAction::Unsnooze {
                    threads: threads.clone(),
                },
                plain.clone(),
            ),
            (
                MailAction::SetMuted {
                    threads: threads.clone(),
                    muted: true,
                },
                plain.clone(),
            ),
            (
                MailAction::SetMuted {
                    threads,
                    muted: false,
                },
                plain,
            ),
        ]
    }

    #[test]
    fn toast_text_names_a_single_conversation() {
        let texts: Vec<String> = every_action(1)
            .iter()
            .map(|(a, c)| a.toast_text(c))
            .collect();
        assert_eq!(
            texts,
            [
                "Archived \"Hiring loop\"",
                "Moved \"Hiring loop\" to Inbox",
                "Moved \"Hiring loop\" to Trash",
                "Restored \"Hiring loop\" from Trash",
                "Marked \"Hiring loop\" as spam",
                "Marked \"Hiring loop\" as not spam",
                "Marked \"Hiring loop\" as read",
                "Marked \"Hiring loop\" as unread",
                "Starred \"Hiring loop\"",
                "Unstarred \"Hiring loop\"",
                "Marked \"Hiring loop\" as important",
                "Marked \"Hiring loop\" as not important",
                "Added Travel to \"Hiring loop\"",
                "Added Travel and Work to \"Hiring loop\"",
                "Moved \"Hiring loop\" to Projects/Atlas",
                "Snoozed \"Hiring loop\" until Mon 08:00",
                "Moved \"Hiring loop\" back to Inbox",
                "Muted \"Hiring loop\"",
                "Unmuted \"Hiring loop\"",
            ]
        );
    }

    #[test]
    fn toast_text_counts_several_conversations() {
        let texts: Vec<String> = every_action(12)
            .iter()
            .map(|(a, c)| a.toast_text(c))
            .collect();
        assert_eq!(
            texts,
            [
                "Archived 12 conversations",
                "Moved 12 conversations to Inbox",
                "Moved 12 conversations to Trash",
                "Restored 12 conversations from Trash",
                "Marked 12 as spam",
                "Marked 12 as not spam",
                "Marked 12 as read",
                "Marked 12 as unread",
                "Starred 12 conversations",
                "Unstarred 12 conversations",
                "Marked 12 as important",
                "Marked 12 as not important",
                "Added Travel to 12 conversations",
                "Added Travel and Work to 12 conversations",
                "Moved 12 conversations to Projects/Atlas",
                "Snoozed 12 conversations until Mon 08:00",
                "Moved 12 conversations back to Inbox",
                "Muted 12 conversations",
                "Unmuted 12 conversations",
            ]
        );
    }

    #[test]
    fn toast_text_without_context_is_the_short_form() {
        let empty = ToastContext::default();
        for (action, _) in every_action(1) {
            let text = action.toast_text(&empty);
            assert!(!text.contains('"'), "{text}");
            assert!(!text.contains("  ") && !text.ends_with(' '), "{text:?}");
        }
        let one = keys(1);
        let text = |a: MailAction| a.toast_text(&empty);
        assert_eq!(
            text(MailAction::Archive {
                threads: one.clone()
            }),
            "Archived"
        );
        assert_eq!(
            text(MailAction::SetRead {
                threads: one.clone(),
                read: true
            }),
            "Marked as read"
        );
        // A system destination still gets its friendly name; an unknown
        // user label gets none rather than its raw id.
        assert_eq!(
            text(MailAction::Move {
                threads: one.clone(),
                from: None,
                to: LabelId::new("INBOX"),
            }),
            "Moved to Inbox"
        );
        assert_eq!(
            text(MailAction::Move {
                threads: one.clone(),
                from: None,
                to: LabelId::new("Label_9"),
            }),
            "Moved"
        );
        assert_eq!(
            text(MailAction::Snooze {
                threads: one.clone(),
                wake_at: Timestamp(0)
            }),
            "Snoozed"
        );
        // Label changes the names cannot describe.
        let labels = |add: &[&str], remove: &[&str]| {
            text(MailAction::ModifyLabels {
                threads: keys(3),
                delta: LabelDelta::new(add, remove),
            })
        };
        assert_eq!(
            labels(&["STARRED"], &[]),
            "Added Starred to 3 conversations"
        );
        assert_eq!(
            labels(&[], &["Label_1"]),
            "Removed a label from 3 conversations"
        );
        assert_eq!(
            labels(&[], &["Label_1", "Label_2"]),
            "Removed 2 labels from 3 conversations"
        );
        assert_eq!(
            labels(&["Label_1"], &["Label_2"]),
            "Changed labels on 3 conversations"
        );
        assert_eq!(
            labels(&["Label_1"], &[]),
            "Changed labels on 3 conversations"
        );
        // An empty selection has no target at all.
        assert_eq!(
            text(MailAction::Archive { threads: vec![] }),
            "Archived 0 conversations"
        );
    }

    #[test]
    fn toast_subjects_are_one_short_line() {
        let archive = MailAction::Archive { threads: keys(1) };
        let with = |subject: &str| {
            archive.toast_text(&ToastContext {
                subject: Some(subject.into()),
                ..ToastContext::default()
            })
        };
        assert_eq!(with("  Re:\r\n  lunch\t? "), "Archived \"Re: lunch ?\"");
        assert_eq!(with("   "), "Archived (no subject)");
        assert_eq!(with("a\u{7}b"), "Archived \"ab\"");
        let long = "Quarterly planning for the Atlas project and everything around it";
        let text = with(long);
        assert_eq!(
            text,
            "Archived \"Quarterly planning for the Atlas projec…\""
        );
        assert!(text.chars().count() <= "Archived \"\"".len() + 40);
        // Exactly 40 characters are kept whole.
        let forty = "x".repeat(40);
        assert_eq!(with(&forty), format!("Archived \"{forty}\""));
        // Unicode is cut on characters, not bytes.
        let wide = "é".repeat(60);
        assert_eq!(with(&wide), format!("Archived \"{}…\"", "é".repeat(39)));
    }
}

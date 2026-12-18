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
use crate::ids::{
    AccountId, DraftId, LabelId, MessageId, MutationId, SharedLabelId, ThreadId, ThreadKey,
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
/// The variants map 1:1 onto Gmail API calls. All ids are within the account
/// the outbox entry belongs to.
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
}

impl Mutation {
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
            Mutation::SaveDraft { .. }
            | Mutation::DeleteDraft { .. }
            | Mutation::SendDraft { .. }
            | Mutation::CreateLabel { .. }
            | Mutation::UpdateLabel { .. }
            | Mutation::DeleteLabel { .. } => None,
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
            | Mutation::DeleteLabel { label_id } => swap(label_id, from, to),
            Mutation::TrashThreads { .. }
            | Mutation::UntrashThreads { .. }
            | Mutation::SaveDraft { .. }
            | Mutation::DeleteDraft { .. }
            | Mutation::SendDraft { .. } => false,
        }
    }

    /// Threads whose every message is affected by [`Self::label_delta`].
    pub fn thread_ids(&self) -> &[ThreadId] {
        match self {
            Mutation::ModifyThreads { thread_ids, .. }
            | Mutation::TrashThreads { thread_ids }
            | Mutation::UntrashThreads { thread_ids } => thread_ids,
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
            | Mutation::SendDraft { draft_id, .. } => Some(draft_id),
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
            | MailAction::ModifySharedLabels { threads, .. } => threads,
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
        }
    }

    /// The thread-level label delta this action applies, for the actions that
    /// are a plain "apply this delta to every message of each thread".
    ///
    /// `None` for [`MailAction::Trash`]/[`MailAction::Untrash`] (they map to
    /// `Mutation::TrashThreads`/`UntrashThreads`), for
    /// `SetStarred { starred: true }` (message-level: only the newest message
    /// is starred, via `Mutation::ModifyMessages`) and for
    /// [`MailAction::ModifySharedLabels`] (the delta differs per account).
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
            | MailAction::ModifySharedLabels { .. } => return None,
        })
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
}

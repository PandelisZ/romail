//! Events pushed from the service to the UI, and the fan-out bus that
//! carries them.

use crate::ids::{AccountId, DraftId, LabelId, MessageId, MutationId, SharedLabelId, ThreadId};
use crate::model::Account;
use crate::store::ChangeSet;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// What an account's sync worker is doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncPhase {
    /// Nothing in flight; waiting for the next poll.
    #[default]
    Idle,
    /// First sync (or full resync) is downloading the mailbox.
    Initial,
    /// Applying `history.list` changes.
    Incremental,
    /// Sending queued local changes.
    Outbox,
    /// The last attempt failed with a transient error; will retry.
    Backoff,
    /// No usable network; will retry.
    Offline,
    /// The account must sign in again; sync is stopped.
    AuthRequired,
    /// The worker has been stopped.
    Stopped,
}

/// Snapshot of one account's sync worker, for the status bar.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStatus {
    pub phase: SyncPhase,
    /// Initial sync progress: threads downloaded so far.
    pub threads_done: u64,
    /// Initial sync progress: estimated total (0 = unknown).
    pub threads_total: u64,
    /// Outbox entries still waiting.
    pub pending_mutations: u32,
    /// Last error, user-presentable; `None` when healthy.
    pub error: Option<String>,
}

/// Everything the service tells the UI. Delivered in order per subscriber.
///
/// Events are *invalidation hints*, not data: on receipt the UI re-reads what
/// it shows from the store (on a background task). That keeps events small
/// and makes missed/coalesced events harmless.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ServiceEvent {
    /// The account list changed (added, removed, reordered, renamed,
    /// alias/colour/notification rule edited, authentication state changed).
    AccountsChanged,
    /// An OAuth flow started with `MailService::begin_add_account` finished
    /// successfully; the account is in the store and its sync has started.
    AccountAdded { flow_id: u64, account: Account },
    /// An OAuth flow failed or was cancelled. `message` is user-presentable.
    AuthFailed { flow_id: u64, message: String },
    /// The label list or label counts of an account changed.
    LabelsChanged { account_id: AccountId },
    /// Threads were added/changed/removed in the cache (sync or local
    /// action). Lists showing an affected label refresh; an open reader
    /// showing an affected thread reloads.
    ThreadsChanged { changes: ChangeSet },
    /// Mail that **just arrived**: messages added by an incremental sync
    /// (history `messagesAdded`) that are unread and not sent/draft/spam/
    /// trash. Never emitted by the initial sync, a full resync, a backfill
    /// or remote search. Not limited to the Inbox (mail that skips the Inbox
    /// is included); consumers filter with `notify::should_notify`.
    ///
    /// This is the trigger for notifications and for one-time-code handling
    /// ("arrived live" in `OtpConfig::should_act`). The messages are in the
    /// store when the event is published; their bodies may not be (the
    /// integration pipeline loads the thread when it needs the text).
    NewMail {
        account_id: AccountId,
        message_ids: Vec<MessageId>,
    },
    /// A message body finished downloading.
    BodyLoaded {
        account_id: AccountId,
        thread_id: ThreadId,
        message_id: MessageId,
    },
    /// A sync worker changed phase or progress.
    SyncStatusChanged {
        account_id: AccountId,
        status: SyncStatus,
    },
    /// Drafts of an account changed (saved, deleted, re-keyed, sent).
    DraftsChanged { account_id: AccountId },
    /// A queued send was accepted by the server.
    MessageSent {
        account_id: AccountId,
        draft_id: DraftId,
        message_id: MessageId,
    },
    /// An outbox entry failed permanently. `message` is user-presentable.
    MutationFailed {
        account_id: AccountId,
        mutation_id: MutationId,
        message: String,
    },
    /// A label was created/renamed/recoloured/deleted through the service,
    /// or its local preferences changed.
    LabelEdited {
        account_id: AccountId,
        label_id: LabelId,
    },
    /// Gmail assigned a real id to a locally created label. Anything holding
    /// `local_id` (the current view, a selection, a picker) switches to
    /// `label_id`. `LabelsChanged` follows.
    LabelIdAssigned {
        account_id: AccountId,
        local_id: LabelId,
        label_id: LabelId,
    },
    /// Shared labels changed: created, renamed, recoloured, reordered,
    /// deleted, or their links changed. `id` is `None` when several may have
    /// changed (e.g. an account was removed). Re-read with
    /// `MailStore::list_shared_labels`; a list showing an affected
    /// `MailboxView::SharedLabel` refreshes.
    SharedLabelsChanged { id: Option<SharedLabelId> },
}

/// A tiny multi-subscriber broadcast built on unbounded async channels.
///
/// `publish` never blocks and can be called from any thread. Each subscriber
/// gets every event published after it subscribed, in order. Subscribers
/// whose receiver was dropped are pruned on the next publish.
///
/// The GPUI side awaits `receiver.recv().await` inside a foreground
/// `cx.spawn`; tests use `receiver.recv_blocking()` / `try_recv()`.
pub struct EventBus<T: Clone> {
    senders: Mutex<Vec<async_channel::Sender<T>>>,
}

impl<T: Clone> Default for EventBus<T> {
    fn default() -> Self {
        Self {
            senders: Mutex::new(Vec::new()),
        }
    }
}

impl<T: Clone> EventBus<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribe(&self) -> async_channel::Receiver<T> {
        let (tx, rx) = async_channel::unbounded();
        self.senders.lock().push(tx);
        rx
    }

    /// Deliver `event` to every live subscriber. Returns how many got it.
    pub fn publish(&self, event: T) -> usize {
        let mut senders = self.senders.lock();
        senders.retain(|tx| tx.try_send(event.clone()).is_ok());
        senders.len()
    }

    pub fn subscriber_count(&self) -> usize {
        self.senders.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bus_fans_out_in_order_and_prunes() {
        let bus: EventBus<u32> = EventBus::new();
        assert_eq!(bus.publish(0), 0);
        let a = bus.subscribe();
        let b = bus.subscribe();
        assert_eq!(bus.publish(1), 2);
        assert_eq!(bus.publish(2), 2);
        assert_eq!(a.try_recv().unwrap(), 1);
        assert_eq!(a.try_recv().unwrap(), 2);
        assert!(a.try_recv().is_err());
        drop(b);
        assert_eq!(bus.publish(3), 1);
        assert_eq!(bus.subscriber_count(), 1);
        assert_eq!(a.recv_blocking().unwrap(), 3);
    }

    #[test]
    fn bus_works_across_threads() {
        let bus = std::sync::Arc::new(EventBus::<ServiceEvent>::new());
        let rx = bus.subscribe();
        let publisher = bus.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..100 {
                publisher.publish(ServiceEvent::AccountsChanged);
            }
        });
        handle.join().unwrap();
        let mut n = 0;
        while rx.try_recv().is_ok() {
            n += 1;
        }
        assert_eq!(n, 100);
    }

    #[test]
    fn events_serialize_with_tag() {
        let e = ServiceEvent::LabelsChanged {
            account_id: AccountId(2),
        };
        assert_eq!(
            serde_json::to_string(&e).unwrap(),
            r#"{"event":"labels_changed","account_id":2}"#
        );
    }
}

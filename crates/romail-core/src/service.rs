//! The app-facing facade: the only API the GPUI layer needs for mail.
//!
//! `romail-gmail` provides the implementation (`GmailService`), built from an
//! `Arc<dyn MailStore>`, an [`crate::config::AppConfig`] and a
//! [`crate::backend::TokenStore`]. It owns one sync worker thread per account
//! plus a small pool for on-demand fetches.
//!
//! ## How the UI uses it
//!
//! * **Reads** go straight to [`MailService::store`] (list pages, threads,
//!   labels, drafts): fastest path, no indirection.
//! * **Writes and anything that may need the network** go through the
//!   service methods below.
//! * **Changes** come back as [`ServiceEvent`]s from [`MailService::subscribe`].
//!
//! Every method may block (disk; some also network, marked **[network]**).
//! Call them from `cx.background_spawn`, never from the UI thread.

use crate::backend::LabelSpec;
use crate::cancel::CancelToken;
use crate::error::{Error, Result};
use crate::event::{ServiceEvent, SyncStatus};
use crate::ids::{AccountId, DraftId, LabelId, MessageId, MutationId, SharedLabelId, ThreadKey};
use crate::model::MessageBody;
use crate::model::{Account, Draft, Label, LabelColor, LabelPrefs, RenderedBody, ThreadDetail};
use crate::mutation::{ActionReceipt, MailAction};
use crate::query::{PageRequest, ThreadPage};
use crate::shared::{SharedLabel, SharedLabelSpec, SharedLabelSuggestion};
use crate::store::MailStore;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

/// An OAuth sign-in in progress.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthFlow {
    /// Correlates with `ServiceEvent::AccountAdded` / `AuthFailed`.
    pub flow_id: u64,
    /// Google's consent page for this flow. The **app** opens it in the
    /// system browser (and offers it for copying); the service only listens
    /// on the loopback redirect.
    pub authorize_url: String,
}

/// Handle to a queued send, for "Undo send".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendReceipt {
    pub account_id: AccountId,
    pub draft_id: DraftId,
    /// The outbox entry; cancel it to undo.
    pub mutation_id: MutationId,
    /// The message leaves at this time (end of the undo window).
    pub sends_at: Timestamp,
}

/// Where a label colour change goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorTarget {
    /// Only in Romail (`LabelPrefs::color_override`); Gmail keeps its colour.
    /// Any `#rrggbb` works. Available for system labels too.
    Local,
    /// Change the label's colour in Gmail (queued `Mutation::UpdateLabel`)
    /// and drop the local override. Gmail accepts only colours from its
    /// label palette; `Error::Invalid` (user-presentable) for any other
    /// colour, and for system labels.
    Gmail,
}

/// The app-facing facade. The UI, the MCP server and the notification/
/// deep-link handlers all go through one shared instance.
///
/// Methods with a default body that returns `Error::unimplemented` were added
/// after the first implementations existed (requirements A-I); **every real
/// service must override all of them**.
pub trait MailService: Send + Sync + 'static {
    // ----- plumbing --------------------------------------------------------

    /// A new subscription to service events (see [`crate::event::EventBus`]).
    fn subscribe(&self) -> async_channel::Receiver<ServiceEvent>;

    /// The local cache, for direct reads.
    fn store(&self) -> Arc<dyn MailStore>;

    /// Start a sync worker for every authenticated account. Idempotent.
    /// Returns immediately; progress arrives as `SyncStatusChanged`.
    fn start(&self) -> Result<()>;

    /// Stop all workers and wait (bounded) for them to finish their current
    /// step. The service can be started again.
    fn shutdown(&self);

    // ----- accounts --------------------------------------------------------

    /// Begin adding an account: starts the loopback listener and returns the
    /// URL to open. Completion is reported by `ServiceEvent::AccountAdded` or
    /// `AuthFailed` with the same `flow_id`. If the Google account is already
    /// present its tokens are refreshed instead (re-authentication).
    /// `Error::Config` if no OAuth client id is configured.
    fn begin_add_account(&self) -> Result<AuthFlow>;

    /// Abort a pending flow (closes the listener). Emits `AuthFailed`.
    fn cancel_add_account(&self, flow_id: u64);

    /// Sign out: stop its worker, revoke/delete tokens, delete cached data.
    /// **[network]** (token revocation is best-effort).
    fn remove_account(&self, account: AccountId) -> Result<()>;

    /// Update display name / signature / position / tag (alias + colour) /
    /// notification rule. The alias is cleaned with
    /// `Account::normalize_alias` and the colour with `color::normalize_hex`
    /// (`Error::Invalid` if it is not a colour). Emits `AccountsChanged`.
    /// The add-account screen offers alias and colour too and applies them
    /// through this method once `AccountAdded` has arrived.
    fn update_account(&self, account: &Account) -> Result<()>;

    // ----- sync ------------------------------------------------------------

    /// Wake the worker(s) to sync now (`None` = all accounts). Non-blocking.
    fn sync_now(&self, account: Option<AccountId>);

    /// Current status of an account's worker.
    fn sync_status(&self, account: AccountId) -> SyncStatus;

    // ----- reading ---------------------------------------------------------

    /// The thread with **all bodies present**: returns from cache when
    /// complete, otherwise fetches the missing bodies first. **[network]**
    /// when bodies are missing. Offline with missing bodies returns the
    /// cached detail (bodies `None`) rather than an error if the thread
    /// itself is cached.
    fn load_thread(&self, key: &ThreadKey) -> Result<ThreadDetail>;

    /// Convert an untrusted body into display-safe blocks (pure CPU: plain
    /// text is linkified and quote-folded; HTML is parsed and reduced to an
    /// allow-list of text styles). Never fetches anything.
    fn render_body(&self, body: &MessageBody) -> RenderedBody;

    /// Make sure an attachment is on disk and return its path (inside the
    /// app's attachments directory, filename sanitised). **[network]** on
    /// first use. Honour `cancel` between chunks.
    fn fetch_attachment(
        &self,
        account: AccountId,
        message: &MessageId,
        part_id: &str,
        cancel: &CancelToken,
    ) -> Result<PathBuf>;

    /// Server-side search for when the local cache is incomplete: runs the
    /// Gmail query, merges the matching threads into the cache and returns
    /// them as a page (newest first). `page_token` continues a previous
    /// call. **[network]**
    fn search_remote(
        &self,
        account: AccountId,
        query: &str,
        page: &PageRequest,
        page_token: Option<&str>,
    ) -> Result<(ThreadPage, Option<String>)>;

    // ----- actions ---------------------------------------------------------

    /// Apply a user action optimistically (local cache + outbox) and return
    /// immediately with an undo receipt. Never touches the network; the
    /// worker pushes it later. Emits `ThreadsChanged` (+ `LabelsChanged`).
    fn apply(&self, action: &MailAction) -> Result<ActionReceipt>;

    /// Undo a previous action by applying the receipt's inverse actions.
    fn undo(&self, receipt: &ActionReceipt) -> Result<()>;

    /// Dismiss a failed outbox entry or cancel a pending one.
    fn cancel_mutation(&self, id: MutationId) -> Result<bool>;

    /// Queue a failed outbox entry again ("Retry" next to a failure): its
    /// change is re-applied to the cache and replayed like a new one (a
    /// failed send goes out again without an undo window). Returns `false`
    /// if `id` is not a failed entry (already retried or dismissed). The new
    /// entry has a new id; `MutationFailed` is published again if it fails
    /// again.
    ///
    /// Entries only fail when the server *refuses* them; being offline never
    /// fails an entry, so there is nothing to retry after an outage.
    fn retry_mutation(&self, id: MutationId) -> Result<bool> {
        let _ = id;
        Err(Error::Invalid(
            "retrying a failed change is not supported here".into(),
        ))
    }

    // ----- labels ----------------------------------------------------------

    //
    // Label edits are **optimistic and queued**, like thread actions: the
    // cache changes at once, a `Mutation::{Create,Update,Delete}Label` goes
    // to the outbox, and the worker pushes it to Gmail (so they work
    // offline and replay in order with the thread changes that depend on
    // them). None of these touch the network. Each emits `LabelEdited` and
    // `LabelsChanged`; a failed push surfaces as `MutationFailed` and the
    // next label sync restores the server's truth.

    /// Create a user label. The name is validated with
    /// `labels::validate_label_name` and must not clash with an existing
    /// label of the account (`Error::Invalid`). The returned label has a
    /// `local:` id until Gmail assigns one (`LabelIdAssigned`). A nested name
    /// (`a/b`) does not require the parent to exist.
    fn create_label(&self, account: AccountId, spec: &LabelSpec) -> Result<Label>;

    /// Change one user label's name, Gmail colour and/or sidebar visibility
    /// (the spec replaces all three). Does **not** rename descendants; use
    /// [`MailService::rename_label`] for renames. `Error::Invalid` for system
    /// labels, except that their `show_in_sidebar` may be changed (stored
    /// locally only; Gmail does not allow editing system labels).
    fn update_label(&self, account: AccountId, id: &LabelId, spec: &LabelSpec) -> Result<Label>;

    /// Delete a user label (not its descendants, which keep their full
    /// names). Also removes shared-label links to it.
    fn delete_label(&self, account: AccountId, id: &LabelId) -> Result<()>;

    /// Rename, nest (`b` -> `a/b`) or un-nest a user label **together with
    /// its subtree**: computes `labels::rename_plan` and queues one update
    /// per affected label. Returns the renamed label. If the label is linked
    /// to a shared label, the shared label keeps its own name.
    fn rename_label(&self, account: AccountId, id: &LabelId, new_name: &str) -> Result<Label> {
        let _ = (account, id, new_name);
        Err(Error::unimplemented("MailService::rename_label"))
    }

    /// Set (`Some`) or clear (`None`) a label's colour, locally or in Gmail;
    /// see [`ColorTarget`]. Clearing with `ColorTarget::Local` removes the
    /// override (Gmail's colour shows again); clearing with
    /// `ColorTarget::Gmail` removes the colour in Gmail.
    fn set_label_color(
        &self,
        account: AccountId,
        id: &LabelId,
        color: Option<&LabelColor>,
        target: ColorTarget,
    ) -> Result<Label> {
        let _ = (account, id, color, target);
        Err(Error::unimplemented("MailService::set_label_color"))
    }

    /// Replace a label's local preferences (colour override, notification
    /// rule). Emits `LabelEdited`.
    fn set_label_prefs(
        &self,
        account: AccountId,
        id: &LabelId,
        prefs: &LabelPrefs,
    ) -> Result<Label> {
        let _ = (account, id, prefs);
        Err(Error::unimplemented("MailService::set_label_prefs"))
    }

    // ----- shared labels (see `crate::shared`) -------------------------------
    //
    // Reads go to the store (`list_shared_labels`). Every method here emits
    // `SharedLabelsChanged` (plus `LabelsChanged` for accounts whose labels
    // were created/renamed) and never touches the network.

    /// Create a shared label and link it in each of `accounts`: in every
    /// account the user label of that name is used if it exists, otherwise
    /// one is created (queued). `accounts` may be empty. `Error::Invalid`
    /// for a bad or duplicate name.
    fn create_shared_label(
        &self,
        spec: &SharedLabelSpec,
        accounts: &[AccountId],
    ) -> Result<SharedLabel> {
        let _ = (spec, accounts);
        Err(Error::unimplemented("MailService::create_shared_label"))
    }

    /// Promote an existing user label to a shared label of the same name
    /// (and effective colour), linked to that label, and additionally link
    /// `also_link` accounts by name (find or create). If a shared label of
    /// that name already exists, the label is linked to it instead.
    fn promote_label_to_shared(
        &self,
        account: AccountId,
        label: &LabelId,
        also_link: &[AccountId],
    ) -> Result<SharedLabel> {
        let _ = (account, label, also_link);
        Err(Error::unimplemented("MailService::promote_label_to_shared"))
    }

    /// Make `account` participate. With `label = Some(id)` that label is
    /// linked (merging a differently named label is allowed); with `None`
    /// the account's label named like the shared label is used, or created.
    fn link_shared_label(
        &self,
        id: SharedLabelId,
        account: AccountId,
        label: Option<&LabelId>,
    ) -> Result<SharedLabel> {
        let _ = (id, account, label);
        Err(Error::unimplemented("MailService::link_shared_label"))
    }

    /// Stop `account` participating. Its Gmail label and the threads
    /// carrying it are untouched.
    fn unlink_shared_label(&self, id: SharedLabelId, account: AccountId) -> Result<SharedLabel> {
        let _ = (id, account);
        Err(Error::unimplemented("MailService::unlink_shared_label"))
    }

    /// Rename and/or recolour a shared label. A rename also renames every
    /// linked Gmail label (queued; a linked label whose new name would clash
    /// in its account is left alone and stays linked). With
    /// `push_color_to_gmail` the colour is also set on the linked labels in
    /// Gmail where it is in Gmail's palette (others keep theirs).
    fn update_shared_label(
        &self,
        id: SharedLabelId,
        spec: &SharedLabelSpec,
        push_color_to_gmail: bool,
    ) -> Result<SharedLabel> {
        let _ = (id, spec, push_color_to_gmail);
        Err(Error::unimplemented("MailService::update_shared_label"))
    }

    /// Change sidebar order/visibility of shared labels: `order` lists ids
    /// in the new order (ids not listed keep their relative order after).
    fn reorder_shared_labels(&self, order: &[SharedLabelId]) -> Result<()> {
        let _ = order;
        Err(Error::unimplemented("MailService::reorder_shared_labels"))
    }

    /// Delete a shared label. With `delete_gmail_labels` the linked labels
    /// are deleted in their accounts too (queued); otherwise they stay as
    /// ordinary labels.
    fn delete_shared_label(&self, id: SharedLabelId, delete_gmail_labels: bool) -> Result<()> {
        let _ = (id, delete_gmail_labels);
        Err(Error::unimplemented("MailService::delete_shared_label"))
    }

    /// Same-named labels across accounts that could be merged, and existing
    /// shared labels that could absorb another account's label. Pure read;
    /// the default implementation is complete.
    fn shared_label_suggestions(&self) -> Result<Vec<SharedLabelSuggestion>> {
        let store = self.store();
        let mut labels = Vec::new();
        for account in store.list_accounts()? {
            labels.extend(store.list_labels(account.id)?);
        }
        let shared = store.list_shared_labels()?;
        Ok(crate::shared::suggest_shared_labels(&labels, &shared))
    }

    /// Accept a suggestion: create the shared label (or extend the existing
    /// one) and link exactly the suggested members.
    fn accept_shared_label_suggestion(
        &self,
        suggestion: &SharedLabelSuggestion,
    ) -> Result<SharedLabel> {
        let _ = suggestion;
        Err(Error::unimplemented(
            "MailService::accept_shared_label_suggestion",
        ))
    }

    // ----- composing -------------------------------------------------------

    /// A fresh blank draft (`local:` id, signature applied) stored locally.
    fn new_draft(&self, account: AccountId) -> Result<Draft>;

    /// A draft replying to (`ComposeMode::Reply`/`ReplyAll`) or forwarding
    /// (`Forward`) `message`: recipients, subject, threading headers and
    /// the quoted original are filled in. The message's body must be cached
    /// (call `load_thread` first); otherwise the quote is empty.
    fn new_reply(
        &self,
        thread: &ThreadKey,
        message: &MessageId,
        mode: crate::model::ComposeMode,
    ) -> Result<Draft>;

    /// Persist draft edits locally and queue an upload to Gmail Drafts
    /// (coalesced). Cheap enough to call on a debounce while typing.
    /// Sets `updated_at`.
    fn save_draft(&self, draft: &Draft) -> Result<()>;

    /// Delete a draft locally and (queued) on the server.
    fn discard_draft(&self, account: AccountId, id: &DraftId) -> Result<()>;

    /// Validate (at least one valid recipient, attachments readable, size
    /// under Gmail's 25 MB limit), save, and queue the send after the
    /// configured undo window. Returns immediately. `Error::Invalid` with a
    /// user-presentable message when validation fails.
    fn send_draft(&self, draft: &Draft) -> Result<SendReceipt>;

    /// Cancel a queued send within the undo window; the draft stays.
    /// Returns false if it has already been sent.
    fn undo_send(&self, receipt: &SendReceipt) -> Result<bool>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app holds `Arc<dyn MailService>`; keep the trait object-safe.
    #[test]
    fn mail_service_is_object_safe() {
        fn _takes(_: &dyn MailService) {}
    }
}

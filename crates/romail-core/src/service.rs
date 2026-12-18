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
use crate::error::Result;
use crate::event::{ServiceEvent, SyncStatus};
use crate::ids::{AccountId, DraftId, LabelId, MessageId, MutationId, ThreadKey};
use crate::model::MessageBody;
use crate::model::{Account, Draft, Label, RenderedBody, ThreadDetail};
use crate::mutation::{ActionReceipt, MailAction};
use crate::query::{PageRequest, ThreadPage};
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

    /// Update display name / signature / position / colour.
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

    // ----- labels ----------------------------------------------------------

    /// Create a user label on the server and in the cache. **[network]**
    fn create_label(&self, account: AccountId, spec: &LabelSpec) -> Result<Label>;

    /// Rename/recolour a user label. **[network]**
    fn update_label(&self, account: AccountId, id: &LabelId, spec: &LabelSpec) -> Result<Label>;

    /// Delete a user label. **[network]**
    fn delete_label(&self, account: AccountId, id: &LabelId) -> Result<()>;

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

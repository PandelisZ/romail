//! [`ImapBackend`]: [`MailBackend`] over IMAP + SMTP for one account.
//!
//! **Stub.** Construction, capabilities and `close` are real; every method
//! that needs a server answers `Error::unimplemented` (an error, never a
//! panic) until the IMAP owner implements the modules listed in the crate
//! docs.

use crate::provider::TrustRoots;
use romail_core::account::{
    AccessTokenSource, AppPassword, Capabilities, ServerSettings, SyncCursor,
};
use romail_core::backend::{
    ChangePage, HistoryPage, LabelSpec, ListThreadsRequest, MailBackend, MessageFormat, Profile,
    PushSignal, RemoteDraftRef, RemoteLabel, RemoteMessage, RemoteThread, SentMessage,
    ThreadIdPage,
};
use romail_core::ids::{AccountId, AttachmentId, DraftId, HistoryId, LabelId, MessageId, ThreadId};
use romail_core::mutation::LabelDelta;
use romail_core::{CancelToken, Error, Result};
use std::sync::Arc;
use std::time::Duration;

/// See the module docs. One per account, shared by the sync worker, the
/// push thread and on-demand fetches (`Send + Sync`; connections come from
/// an internal pool).
pub struct ImapBackend {
    account_id: AccountId,
    email: String,
    settings: ServerSettings,
    // Held for the lifetime of the backend so reconnecting needs no Keychain
    // prompt. `AppPassword` redacts itself in `Debug` and is zeroed on drop.
    #[allow(dead_code)]
    password: Option<AppPassword>,
    #[allow(dead_code)]
    oauth: Option<Arc<dyn AccessTokenSource>>,
    #[allow(dead_code)]
    roots: TrustRoots,
    #[allow(dead_code)]
    pool_size: usize,
}

impl ImapBackend {
    pub(crate) fn new(
        account_id: AccountId,
        email: String,
        settings: ServerSettings,
        password: Option<AppPassword>,
        oauth: Option<Arc<dyn AccessTokenSource>>,
        roots: TrustRoots,
        pool_size: usize,
    ) -> Self {
        Self {
            account_id,
            email,
            settings,
            password,
            oauth,
            roots,
            pool_size,
        }
    }

    pub fn email(&self) -> &str {
        &self.email
    }

    pub fn settings(&self) -> &ServerSettings {
        &self.settings
    }
}

impl std::fmt::Debug for ImapBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the password, never a token.
        f.debug_struct("ImapBackend")
            .field("account_id", &self.account_id)
            .field("email", &self.email)
            .field("imap", &self.settings.imap)
            .field("smtp", &self.settings.smtp)
            .finish_non_exhaustive()
    }
}

fn todo<T>(what: &str) -> Result<T> {
    Err(Error::unimplemented(&format!("ImapBackend::{what}")))
}

impl MailBackend for ImapBackend {
    fn account_id(&self) -> AccountId {
        self.account_id
    }

    fn capabilities(&self) -> Capabilities {
        // To be refined from the server's CAPABILITY answer once connected
        // (no IDLE -> `push = false`, no CREATE rights -> `user_labels`).
        Capabilities::imap(self.settings.provider)
    }

    fn current_cursor(&self) -> Result<SyncCursor> {
        todo("current_cursor")
    }

    fn changes_since(&self, _cursor: &SyncCursor, _page_token: Option<&str>) -> Result<ChangePage> {
        todo("changes_since")
    }

    fn wait_for_push(&self, _timeout: Duration, _cancel: &CancelToken) -> Result<PushSignal> {
        todo("wait_for_push")
    }

    fn close(&self) {}

    fn profile(&self) -> Result<Profile> {
        todo("profile")
    }

    fn list_labels(&self) -> Result<Vec<RemoteLabel>> {
        todo("list_labels")
    }

    fn create_label(&self, _spec: &LabelSpec) -> Result<RemoteLabel> {
        todo("create_label")
    }

    fn update_label(&self, _id: &LabelId, _spec: &LabelSpec) -> Result<RemoteLabel> {
        todo("update_label")
    }

    fn delete_label(&self, _id: &LabelId) -> Result<()> {
        todo("delete_label")
    }

    fn list_thread_ids(&self, _request: &ListThreadsRequest) -> Result<ThreadIdPage> {
        todo("list_thread_ids")
    }

    fn get_threads(&self, _ids: &[ThreadId], _format: MessageFormat) -> Result<Vec<RemoteThread>> {
        todo("get_threads")
    }

    fn get_messages(
        &self,
        _ids: &[MessageId],
        _format: MessageFormat,
    ) -> Result<Vec<RemoteMessage>> {
        todo("get_messages")
    }

    /// IMAP has no history ids; the engine uses the cursor methods.
    fn history(&self, _start: HistoryId, _page_token: Option<&str>) -> Result<HistoryPage> {
        Err(Error::HistoryExpired)
    }

    fn modify_threads(&self, _ids: &[ThreadId], _delta: &LabelDelta) -> Result<()> {
        todo("modify_threads")
    }

    fn modify_messages(&self, _ids: &[MessageId], _delta: &LabelDelta) -> Result<()> {
        todo("modify_messages")
    }

    fn trash_threads(&self, _ids: &[ThreadId]) -> Result<()> {
        todo("trash_threads")
    }

    fn untrash_threads(&self, _ids: &[ThreadId]) -> Result<()> {
        todo("untrash_threads")
    }

    fn send_message(&self, _rfc822: &[u8], _thread_id: Option<&ThreadId>) -> Result<SentMessage> {
        todo("send_message")
    }

    fn create_draft(
        &self,
        _rfc822: &[u8],
        _thread_id: Option<&ThreadId>,
    ) -> Result<RemoteDraftRef> {
        todo("create_draft")
    }

    fn update_draft(
        &self,
        _id: &DraftId,
        _rfc822: &[u8],
        _thread_id: Option<&ThreadId>,
    ) -> Result<RemoteDraftRef> {
        todo("update_draft")
    }

    fn delete_draft(&self, _id: &DraftId) -> Result<()> {
        todo("delete_draft")
    }

    /// IMAP cannot send a stored draft; the engine builds the message and
    /// calls `send_message` (see the trait docs).
    fn send_draft(&self, _id: &DraftId) -> Result<SentMessage> {
        Err(Error::unsupported("sending a stored draft directly"))
    }

    fn get_attachment(&self, _message: &MessageId, _attachment: &AttachmentId) -> Result<Vec<u8>> {
        todo("get_attachment")
    }
}

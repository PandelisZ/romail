//! `impl MailStore for SqliteStore`: thin, each method is one read on a
//! pooled read-only connection or one write transaction on the writer.

use rumomail_core::Result;
use rumomail_core::backend::RemoteLabel;
use rumomail_core::cancel::CancelToken;
use rumomail_core::channels::{Channel, ChannelExample, ChannelSpec, FiledBy, Filing};
use rumomail_core::contacts::{
    Contact, ContactAttachment, ContactMeta, ContactQuery, ContactStats, CrmEntry, PersonContext,
};
use rumomail_core::filters::{BlockedSender, Filter, RemoteFilter, VacationSettings};
use rumomail_core::identity::{Identity, Me, RemoteIdentity};
use rumomail_core::ids::{
    AccountId, ChannelId, DraftId, FilterId, LabelId, MessageId, MutationId, SharedLabelId,
    ThreadKey,
};
use rumomail_core::mcp::McpAuditEntry;
use rumomail_core::model::{
    Account, Address, Draft, Label, LabelPrefs, Message, MessageBody, NewAccount, SyncState,
    ThreadDetail, ThreadSummary,
};
use rumomail_core::mutation::{Mutation, PendingMutation};
use rumomail_core::query::{AccountScope, PageRequest, ThreadPage, ThreadQuery};
use rumomail_core::shared::{SharedLabel, SharedLabelSpec};
use rumomail_core::snooze::SnoozedThread;
use rumomail_core::store::{ChangeSet, LocalMutationResult, MailStore, RemoteBatch, StoreStats};
use rumomail_core::syncpolicy::BackfillPolicy;
use rumomail_core::time::Timestamp;

use crate::db::SqliteStore;
use crate::{
    accounts, audit, channels, contacts, identities, local, mail, outbox, query, rules, shared,
    write,
};

impl SqliteStore {
    /// Drop cached bodies, oldest mail first, until at most `max_bytes` of
    /// body text remain. Returns how many bodies were dropped; they are
    /// fetched again on demand. [`MailStore::optimize`] calls this with
    /// [`crate::StoreOptions::body_cache_max_bytes`].
    pub fn prune_bodies(&self, max_bytes: u64) -> Result<u64> {
        self.write(|c| mail::prune_bodies(c, max_bytes))
    }

    /// Total bytes of cached body text.
    pub fn body_cache_bytes(&self) -> Result<u64> {
        self.read(|c| {
            let total: i64 = c.query_row(
                "SELECT COALESCE(SUM(body_size), 0) FROM messages WHERE has_body = 1",
                [],
                |r| r.get(0),
            )?;
            Ok(total.max(0) as u64)
        })
    }
}

impl MailStore for SqliteStore {
    // ----- accounts --------------------------------------------------------

    fn list_accounts(&self) -> Result<Vec<Account>> {
        self.read(accounts::list_accounts)
    }

    fn get_account(&self, id: AccountId) -> Result<Option<Account>> {
        self.read(|c| accounts::get_account(c, id))
    }

    fn find_account_by_email(&self, email: &str) -> Result<Option<Account>> {
        self.read(|c| accounts::find_account_by_email(c, email))
    }

    fn insert_account(&self, new: &NewAccount) -> Result<Account> {
        self.write(|c| accounts::insert_account(c, new))
    }

    fn update_account(&self, account: &Account) -> Result<()> {
        self.write(|c| accounts::update_account(c, account))
    }

    fn delete_account(&self, id: AccountId) -> Result<()> {
        self.write(|c| accounts::delete_account(c, id))
    }

    // ----- sender identities ------------------------------------------------

    fn list_identities(&self, scope: AccountScope) -> Result<Vec<Identity>> {
        self.read(|c| identities::list_identities(c, scope))
    }

    fn save_identity(&self, identity: &Identity) -> Result<()> {
        self.write(|c| identities::save_identity(c, identity))
    }

    fn delete_identity(&self, account: AccountId, email: &str) -> Result<bool> {
        self.write(|c| identities::delete_identity(c, account, email))
    }

    fn replace_remote_identities(
        &self,
        account: AccountId,
        remote: &[RemoteIdentity],
    ) -> Result<bool> {
        self.write(|c| identities::replace_remote_identities(c, account, remote))
    }

    fn me(&self) -> Result<Me> {
        self.read(identities::me)
    }

    // ----- sync state ------------------------------------------------------

    fn sync_state(&self, account: AccountId) -> Result<SyncState> {
        self.read(|c| accounts::sync_state(c, account))
    }

    fn set_sync_state(&self, account: AccountId, state: &SyncState) -> Result<()> {
        self.write(|c| accounts::set_sync_state(c, account, state))
    }

    // ----- labels ----------------------------------------------------------

    fn list_labels(&self, account: AccountId) -> Result<Vec<Label>> {
        self.read(|c| accounts::list_labels(c, account))
    }

    fn get_label(&self, account: AccountId, id: &LabelId) -> Result<Option<Label>> {
        self.read(|c| accounts::get_label(c, account, id))
    }

    fn replace_labels(&self, account: AccountId, labels: &[RemoteLabel]) -> Result<bool> {
        self.write(|c| accounts::replace_labels(c, account, labels))
    }

    fn upsert_label(&self, account: AccountId, label: &RemoteLabel) -> Result<()> {
        self.write(|c| accounts::upsert_label(c, account, label))
    }

    fn delete_label(&self, account: AccountId, id: &LabelId) -> Result<ChangeSet> {
        self.write(|c| accounts::delete_label(c, account, id))
    }

    fn set_label_prefs(&self, account: AccountId, id: &LabelId, prefs: &LabelPrefs) -> Result<()> {
        self.write(|c| accounts::set_label_prefs(c, account, id, prefs))
    }

    fn rebind_label(
        &self,
        account: AccountId,
        local_id: &LabelId,
        remote_id: &LabelId,
    ) -> Result<ChangeSet> {
        self.write(|c| accounts::rebind_label(c, account, local_id, remote_id))
    }

    // ----- shared labels ---------------------------------------------------

    fn list_channels(&self, scope: AccountScope) -> Result<Vec<Channel>> {
        self.read(|c| channels::list_channels(c, scope))
    }

    fn ensure_starter_channels(&self) -> Result<bool> {
        self.write(channels::ensure_starter_channels)
    }

    fn create_channel(&self, spec: &ChannelSpec) -> Result<Channel> {
        self.write(|c| channels::create_channel(c, spec))
    }

    fn update_channel(&self, id: ChannelId, spec: &ChannelSpec) -> Result<Channel> {
        self.write(|c| channels::update_channel(c, id, spec))
    }

    fn delete_channel(&self, id: ChannelId) -> Result<Vec<ChangeSet>> {
        self.write(|c| channels::delete_channel(c, id))
    }

    fn file_threads(
        &self,
        threads: &[(ThreadKey, ChannelId)],
        by: FiledBy,
    ) -> Result<Vec<ChangeSet>> {
        self.write(|c| channels::file_threads(c, threads, by))
    }

    fn cloud_rows(&self) -> Result<Vec<(String, String)>> {
        self.read(|c| {
            let mut stmt = c.prepare_cached("SELECT key, value FROM cloud_items")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    fn save_cloud_rows(&self, rows: &[(String, Option<String>)]) -> Result<()> {
        self.write(|c| {
            for (key, value) in rows {
                match value {
                    Some(value) => c
                        .prepare_cached(
                            "INSERT INTO cloud_items (key, value) VALUES (?1, ?2)
                             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                        )?
                        .execute([key, value])?,
                    None => c
                        .prepare_cached("DELETE FROM cloud_items WHERE key = ?1")?
                        .execute([key])?,
                };
            }
            Ok(())
        })
    }

    fn channel_filings(&self, account: AccountId) -> Result<Vec<Filing>> {
        self.read(|c| channels::channel_filings(c, account))
    }

    fn put_channel_filings(&self, filings: &[Filing]) -> Result<Vec<ChangeSet>> {
        self.write(|c| channels::put_channel_filings(c, filings))
    }

    fn channel_places(&self) -> Result<Vec<(ChannelSpec, u32)>> {
        self.read(channels::channel_places)
    }

    fn put_channel(&self, spec: &ChannelSpec, position: u32) -> Result<()> {
        self.write(|c| channels::put_channel(c, spec, position))
    }

    fn channels_of(&self, threads: &[ThreadKey]) -> Result<Vec<(ThreadKey, ChannelId)>> {
        self.read(|c| channels::channels_of(c, threads))
    }

    fn unfiled_threads(
        &self,
        since: Option<Timestamp>,
        window: Option<usize>,
        limit: usize,
    ) -> Result<Vec<ThreadKey>> {
        self.read(|c| channels::unfiled_threads(c, since, window, limit))
    }

    fn unfile_sorted(&self) -> Result<Vec<ChangeSet>> {
        self.write(channels::unfile_sorted)
    }

    fn channel_notes_due(&self) -> Result<Option<Timestamp>> {
        self.read(channels::channel_notes_due)
    }

    fn save_channel_notes(&self, notes: &[(ChannelId, String)], upto: Timestamp) -> Result<()> {
        self.write(|c| channels::save_channel_notes(c, notes, upto))
    }

    fn channel_left_alone(&self, limit: usize) -> Result<Vec<ChannelExample>> {
        self.read(|c| channels::channel_left_alone(c, limit))
    }

    fn channel_examples(&self, per_channel: usize) -> Result<Vec<ChannelExample>> {
        self.read(|c| channels::channel_examples(c, per_channel))
    }

    fn list_shared_labels(&self) -> Result<Vec<SharedLabel>> {
        self.read(shared::list_shared_labels)
    }

    fn create_shared_label(&self, spec: &SharedLabelSpec) -> Result<SharedLabel> {
        self.write(|c| shared::create_shared_label(c, spec))
    }

    fn update_shared_label(&self, label: &SharedLabel) -> Result<()> {
        self.write(|c| shared::update_shared_label(c, label))
    }

    fn delete_shared_label(&self, id: SharedLabelId) -> Result<bool> {
        self.write(|c| shared::delete_shared_label(c, id))
    }

    fn link_shared_label(
        &self,
        id: SharedLabelId,
        account: AccountId,
        label: &LabelId,
    ) -> Result<()> {
        self.write(|c| shared::link_shared_label(c, id, account, label))
    }

    fn unlink_shared_label(&self, id: SharedLabelId, account: AccountId) -> Result<bool> {
        self.write(|c| shared::unlink_shared_label(c, id, account))
    }

    // ----- MCP audit trail -------------------------------------------------

    fn append_mcp_audit(&self, entry: &McpAuditEntry) -> Result<i64> {
        self.write(|c| audit::append(c, entry))
    }

    fn list_mcp_audit(&self, before: Option<i64>, limit: u32) -> Result<Vec<McpAuditEntry>> {
        self.read(|c| audit::list(c, before, limit))
    }

    fn prune_mcp_audit(&self, keep: u32) -> Result<u64> {
        self.write(|c| audit::prune(c, keep))
    }

    // ----- snooze ----------------------------------------------------------

    fn due_snoozes(
        &self,
        account: AccountId,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<SnoozedThread>> {
        self.read(|c| local::due_snoozes(c, account, now, limit))
    }

    fn list_snoozes(&self, scope: AccountScope) -> Result<Vec<SnoozedThread>> {
        self.read(|c| local::list_snoozes(c, scope))
    }

    // ----- filters, vacation responder, blocked senders --------------------

    fn list_filters(&self, account: AccountId) -> Result<Vec<Filter>> {
        self.read(|c| rules::list_filters(c, account))
    }

    fn replace_filters(&self, account: AccountId, filters: &[RemoteFilter]) -> Result<bool> {
        self.write(|c| rules::replace_filters(c, account, filters))
    }

    fn rebind_filter(
        &self,
        account: AccountId,
        local_id: &FilterId,
        remote_id: &FilterId,
    ) -> Result<()> {
        self.write(|c| rules::rebind_filter(c, account, local_id, remote_id))
    }

    fn vacation(&self, account: AccountId) -> Result<Option<VacationSettings>> {
        self.read(|c| rules::vacation(c, account))
    }

    fn put_vacation(&self, account: AccountId, settings: &VacationSettings) -> Result<()> {
        self.write(|c| rules::put_vacation(c, account, settings))
    }

    fn list_blocked_senders(&self, scope: AccountScope) -> Result<Vec<BlockedSender>> {
        self.read(|c| rules::list_blocked_senders(c, scope))
    }

    fn block_sender(&self, sender: &BlockedSender) -> Result<bool> {
        self.write(|c| rules::block_sender(c, sender))
    }

    fn unblock_sender(&self, account: AccountId, email: &str) -> Result<Option<BlockedSender>> {
        self.write(|c| rules::unblock_sender(c, account, email))
    }

    fn is_sender_blocked(&self, account: AccountId, email: &str) -> Result<bool> {
        self.read(|c| rules::is_sender_blocked(c, account, email))
    }

    // ----- VIPs ------------------------------------------------------------

    fn list_vips(&self) -> Result<Vec<String>> {
        self.read(contacts::list_vips)
    }

    fn set_vip(&self, email: &str, vip: bool) -> Result<bool> {
        self.write(|c| contacts::set_vip(c, email, vip))
    }

    fn is_vip(&self, email: &str) -> Result<bool> {
        self.read(|c| contacts::is_vip(c, email))
    }

    // ----- contacts view ---------------------------------------------------

    fn list_contacts(&self, query: &ContactQuery) -> Result<Vec<Contact>> {
        self.read(|c| contacts::list_contacts(c, query))
    }

    fn get_contact(&self, scope: AccountScope, email: &str) -> Result<Option<Contact>> {
        self.read(|c| contacts::get_contact(c, scope, email))
    }

    // ----- contacts CRM ----------------------------------------------------

    fn get_contact_meta(&self, email: &str) -> Result<Option<ContactMeta>> {
        self.read(|c| contacts::get_contact_meta(c, email))
    }

    fn put_contact_meta(&self, meta: &ContactMeta) -> Result<ContactMeta> {
        self.write(|c| contacts::put_contact_meta(c, meta))
    }

    fn delete_contact_meta(&self, email: &str) -> Result<bool> {
        self.write(|c| contacts::delete_contact_meta(c, email))
    }

    fn list_contact_tags(&self) -> Result<Vec<(String, u32)>> {
        self.read(contacts::list_contact_tags)
    }

    fn set_suggestions_hidden(&self, email: &str, hidden: bool) -> Result<bool> {
        self.write(|c| contacts::set_suggestions_hidden(c, email, hidden))
    }

    fn merge_contacts(&self, primary: &str, alias: &str) -> Result<()> {
        self.write(|c| contacts::merge_contacts(c, primary, alias))
    }

    fn unmerge_contact(&self, alias: &str) -> Result<bool> {
        self.write(|c| contacts::unmerge_contact(c, alias))
    }

    fn contact_emails(&self, email: &str) -> Result<Vec<String>> {
        self.read(|c| contacts::emails_of(c, email))
    }

    fn list_crm(&self, query: &ContactQuery) -> Result<Vec<CrmEntry>> {
        self.read(|c| contacts::list_crm(c, query))
    }

    fn contact_stats(&self, scope: AccountScope, email: &str) -> Result<ContactStats> {
        self.read(|c| contacts::contact_stats(c, scope, email))
    }

    fn contact_attachments(
        &self,
        scope: AccountScope,
        email: &str,
        limit: u32,
    ) -> Result<Vec<ContactAttachment>> {
        self.read(|c| contacts::contact_attachments(c, scope, email, limit))
    }

    fn people_context(&self, emails: &[String], budget: usize) -> Result<Vec<PersonContext>> {
        self.read(|c| contacts::people_context(c, emails, budget))
    }

    // ----- threads: reads --------------------------------------------------

    fn list_threads(&self, query: &ThreadQuery, page: &PageRequest) -> Result<ThreadPage> {
        self.read(|c| query::list_threads(c, query, page))
    }

    fn list_threads_cancellable(
        &self,
        query: &ThreadQuery,
        page: &PageRequest,
        cancel: &CancelToken,
    ) -> Result<ThreadPage> {
        self.read_cancellable(cancel, |c| query::list_threads(c, query, page))
    }

    fn count_threads(&self, query: &ThreadQuery) -> Result<u64> {
        self.read(|c| query::count_threads(c, query))
    }

    fn get_thread_summaries(&self, keys: &[ThreadKey]) -> Result<Vec<ThreadSummary>> {
        self.read(|c| query::get_thread_summaries(c, keys))
    }

    fn thread_recipients(&self, keys: &[ThreadKey]) -> Result<Vec<(ThreadKey, Address)>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        self.read(|c| mail::thread_recipients(c, keys))
    }

    fn get_thread(&self, key: &ThreadKey) -> Result<Option<ThreadDetail>> {
        self.read(|c| mail::get_thread(c, key))
    }

    fn get_message(&self, account: AccountId, id: &MessageId) -> Result<Option<Message>> {
        self.read(|c| mail::get_message(c, account, id))
    }

    fn get_body(&self, account: AccountId, id: &MessageId) -> Result<Option<MessageBody>> {
        self.read(|c| mail::get_body(c, account, id))
    }

    fn messages_missing_body(&self, key: &ThreadKey) -> Result<Vec<MessageId>> {
        self.read(|c| mail::messages_missing_body(c, key))
    }

    // ----- threads: writes from sync ----------------------------------------

    fn apply_remote_batch(&self, account: AccountId, batch: &RemoteBatch) -> Result<ChangeSet> {
        self.write(|c| write::apply_remote_batch(c, account, batch))
    }

    fn put_body(&self, account: AccountId, id: &MessageId, body: &MessageBody) -> Result<()> {
        self.write(|c| write::put_body(c, account, id, body).map(|_| ()))
    }

    fn clear_mailbox(&self, account: AccountId) -> Result<()> {
        self.write(|c| mail::clear_mailbox(c, account))
    }

    fn prune_mailbox(
        &self,
        account: AccountId,
        policy: BackfillPolicy,
        now: Timestamp,
    ) -> Result<ChangeSet> {
        // One short transaction per batch: the writer is free in between.
        let mut changes = ChangeSet::empty(account);
        loop {
            let (step, more) = self.write(|c| mail::prune_step(c, account, policy, now))?;
            changes.merge(step);
            if !more {
                break;
            }
        }
        if !changes.threads_removed.is_empty() {
            self.write(|c| mail::reset_backfill_after_prune(c, account))?;
        }
        Ok(changes)
    }

    // ----- optimistic local mutations + outbox ------------------------------

    fn apply_local_mutation(
        &self,
        account: AccountId,
        mutation: &Mutation,
        next_attempt_at: Timestamp,
    ) -> Result<LocalMutationResult> {
        self.write(|c| outbox::apply_local_mutation(c, account, mutation, next_attempt_at))
    }

    fn due_mutations(
        &self,
        account: AccountId,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<PendingMutation>> {
        self.read(|c| outbox::due_mutations(c, account, now, limit))
    }

    fn list_mutations(&self, scope: AccountScope) -> Result<Vec<PendingMutation>> {
        self.read(|c| outbox::list_mutations(c, scope))
    }

    fn get_mutation(&self, id: MutationId) -> Result<Option<PendingMutation>> {
        self.read(|c| outbox::get_mutation(c, id))
    }

    fn complete_mutation(&self, id: MutationId) -> Result<()> {
        self.write(|c| outbox::complete_mutation(c, id).map(|_| ()))
    }

    fn retry_mutation(
        &self,
        id: MutationId,
        error: &str,
        next_attempt_at: Timestamp,
    ) -> Result<()> {
        self.write(|c| outbox::retry_mutation(c, id, error, next_attempt_at))
    }

    fn fail_mutation(&self, id: MutationId, error: &str) -> Result<()> {
        self.write(|c| outbox::fail_mutation(c, id, error))
    }

    fn fail_mutation_as(
        &self,
        id: MutationId,
        error: &str,
        kind: rumomail_core::mutation::FailureKind,
    ) -> Result<()> {
        self.write(|c| outbox::fail_mutation_as(c, id, error, Some(kind)))
    }

    fn cancel_mutation(&self, id: MutationId) -> Result<bool> {
        self.write(|c| outbox::complete_mutation(c, id))
    }

    // ----- drafts ----------------------------------------------------------

    fn save_draft(&self, draft: &Draft) -> Result<()> {
        self.write(|c| outbox::save_draft(c, draft))
    }

    fn get_draft(&self, account: AccountId, id: &DraftId) -> Result<Option<Draft>> {
        self.read(|c| outbox::get_draft(c, account, id))
    }

    fn list_drafts(&self, scope: AccountScope) -> Result<Vec<Draft>> {
        self.read(|c| outbox::list_drafts(c, scope))
    }

    fn delete_draft(&self, account: AccountId, id: &DraftId) -> Result<bool> {
        self.write(|c| outbox::delete_draft(c, account, id))
    }

    fn rebind_draft(
        &self,
        account: AccountId,
        local_id: &DraftId,
        remote_id: &DraftId,
    ) -> Result<()> {
        self.write(|c| outbox::rebind_draft(c, account, local_id, remote_id))
    }

    // ----- contacts --------------------------------------------------------

    fn suggest_contacts(
        &self,
        scope: AccountScope,
        prefix: &str,
        limit: u32,
    ) -> Result<Vec<Address>> {
        self.read(|c| outbox::suggest_contacts(c, scope, prefix, limit))
    }

    // ----- settings --------------------------------------------------------

    fn get_setting(&self, key: &str) -> Result<Option<String>> {
        SqliteStore::get_setting(self, key)
    }

    fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        SqliteStore::set_setting(self, key, value)
    }

    fn delete_setting(&self, key: &str) -> Result<()> {
        SqliteStore::delete_setting(self, key)
    }

    // ----- maintenance -----------------------------------------------------

    fn stats(&self) -> Result<StoreStats> {
        let mut stats = self.read(mail::stats)?;
        if let Some(path) = self.path() {
            let size = |suffix: &str| {
                let mut name = path.as_os_str().to_owned();
                name.push(suffix);
                std::fs::metadata(name).map(|m| m.len()).unwrap_or(0)
            };
            stats.db_bytes = size("") + size("-wal");
        }
        Ok(stats)
    }

    fn optimize(&self) -> Result<()> {
        if self.options.body_cache_max_bytes > 0 {
            self.prune_bodies(self.options.body_cache_max_bytes)?;
        }
        // Each step is its own short write so readers and the sync worker
        // are never held up for long.
        self.with_writer(|conn| {
            let run = |sql: &str| {
                conn.execute_batch(sql)
                    .map_err(rumomail_core::Error::storage)
            };
            // Incremental FTS merge: bounded work per call.
            run("INSERT INTO messages_fts (messages_fts, rank) VALUES ('merge', 500);")?;
            run("PRAGMA optimize;")?;
            // PASSIVE never waits for readers; it checkpoints what it can.
            conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))
                .map_err(rumomail_core::Error::storage)?;
            Ok(())
        })
    }
}

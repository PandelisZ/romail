//! Migrations. Forward-only; never edit a shipped one, append a new one and
//! bump [`crate::db::SCHEMA_VERSION`].

/// v1: bootstrap.
pub(crate) const V1_SETTINGS: &str = "CREATE TABLE settings (
         key   TEXT PRIMARY KEY NOT NULL,
         value TEXT NOT NULL
     ) WITHOUT ROWID;";

/// v2: the mail cache.
///
/// Design notes (why the tables look the way they do):
///
/// * `messages` is the source of truth. `threads`, `thread_labels` and
///   `label_counts` are derived and rewritten for every touched thread in the
///   same transaction as the message change.
/// * `thread_labels` is the only table a list view scans: its primary key is
///   the per-account display order and `thread_labels_all` is the unified
///   (all accounts) display order, so a page is one index range scan with no
///   sort, followed by primary-key lookups in `threads`.
/// * `threads.membership` remembers exactly which `thread_labels` rows exist
///   for the thread so they can be deleted by primary key (no secondary
///   index on `(account_id, thread_id)` is needed).
/// * `label_counts` makes `count_threads` and the sidebar counts O(1).
/// * `messages.flags` is a bitmask of the system labels search filters on
///   (see `codec::flags`) and `messages.thread_date` is the owning thread's
///   `last_date`, so search can order hits newest-thread-first without
///   touching `threads`.
/// * `bodies` is a separate table so metadata reads never page bodies in.
/// * `messages_fts` is contentless (text is not stored twice) with
///   `contentless_delete` so rows can be replaced and deleted by rowid.
///   No stemmer: every bare word is a prefix query, and prefix queries on
///   stemmed tokens lose matches while the user is still typing.
pub(crate) const V2_MAIL: &str = "
CREATE TABLE accounts (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    email         TEXT NOT NULL UNIQUE,
    display_name  TEXT NOT NULL,
    position      INTEGER NOT NULL,
    color_index   INTEGER NOT NULL,
    signature     TEXT NOT NULL DEFAULT '',
    authenticated INTEGER NOT NULL DEFAULT 1,
    created_at    INTEGER NOT NULL
);

CREATE TABLE sync_state (
    account_id             INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    history_id             INTEGER,
    initial_sync_done      INTEGER NOT NULL DEFAULT 0,
    initial_page_token     TEXT,
    initial_threads_synced INTEGER NOT NULL DEFAULT 0,
    last_synced_at         INTEGER,
    last_error             TEXT
);

CREATE TABLE labels (
    account_id      INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    id              TEXT NOT NULL,
    name            TEXT NOT NULL,
    kind            INTEGER NOT NULL,
    color_bg        TEXT,
    color_text      TEXT,
    show_in_sidebar INTEGER NOT NULL,
    PRIMARY KEY (account_id, id)
) WITHOUT ROWID;

CREATE TABLE label_counts (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    label_id   TEXT NOT NULL,
    total      INTEGER NOT NULL DEFAULT 0,
    unread     INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, label_id)
) WITHOUT ROWID;

CREATE TABLE threads (
    account_id      INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    id              TEXT NOT NULL,
    subject         TEXT NOT NULL,
    snippet         TEXT NOT NULL,
    participants    TEXT NOT NULL,
    last_date       INTEGER NOT NULL,
    message_count   INTEGER NOT NULL,
    unread          INTEGER NOT NULL,
    starred         INTEGER NOT NULL,
    important       INTEGER NOT NULL,
    has_attachments INTEGER NOT NULL,
    has_draft       INTEGER NOT NULL,
    label_ids       TEXT NOT NULL,
    membership      TEXT NOT NULL,
    PRIMARY KEY (account_id, id)
) WITHOUT ROWID;

CREATE TABLE thread_labels (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    label_id   TEXT NOT NULL,
    last_date  INTEGER NOT NULL,
    thread_id  TEXT NOT NULL,
    PRIMARY KEY (account_id, label_id, last_date DESC, thread_id DESC)
) WITHOUT ROWID;

CREATE INDEX thread_labels_all
    ON thread_labels (label_id, last_date DESC, account_id DESC, thread_id DESC);

CREATE TABLE messages (
    rowid             INTEGER PRIMARY KEY,
    account_id        INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    id                TEXT NOT NULL,
    thread_id         TEXT NOT NULL,
    from_name         TEXT,
    from_email        TEXT NOT NULL,
    to_json           TEXT NOT NULL,
    cc_json           TEXT NOT NULL,
    bcc_json          TEXT NOT NULL,
    reply_to_json     TEXT NOT NULL,
    subject           TEXT NOT NULL,
    snippet           TEXT NOT NULL,
    date              INTEGER NOT NULL,
    label_ids         TEXT NOT NULL,
    size_estimate     INTEGER NOT NULL,
    rfc822_message_id TEXT,
    in_reply_to       TEXT,
    references_json   TEXT NOT NULL,
    history_id        INTEGER,
    flags             INTEGER NOT NULL DEFAULT 0,
    thread_date       INTEGER NOT NULL,
    has_body          INTEGER NOT NULL DEFAULT 0,
    body_size         INTEGER NOT NULL DEFAULT 0,
    UNIQUE (account_id, id)
);

CREATE INDEX messages_thread ON messages (account_id, thread_id, date);

CREATE TABLE bodies (
    message_rowid INTEGER PRIMARY KEY REFERENCES messages(rowid) ON DELETE CASCADE,
    plain         TEXT,
    html          TEXT
);

CREATE TABLE attachments (
    message_rowid INTEGER NOT NULL REFERENCES messages(rowid) ON DELETE CASCADE,
    position      INTEGER NOT NULL,
    part_id       TEXT NOT NULL,
    attachment_id TEXT NOT NULL,
    filename      TEXT NOT NULL,
    mime_type     TEXT NOT NULL,
    size          INTEGER NOT NULL,
    content_id    TEXT,
    inline        INTEGER NOT NULL,
    PRIMARY KEY (message_rowid, position)
) WITHOUT ROWID;

CREATE VIRTUAL TABLE messages_fts USING fts5(
    subject, sender, recipients, cc, body, filenames,
    tokenize = 'unicode61 remove_diacritics 2',
    content = '',
    contentless_delete = 1
);

CREATE TABLE drafts (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    id         TEXT NOT NULL,
    json       TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (account_id, id)
) WITHOUT ROWID;

CREATE TABLE outbox (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id      INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    mutation        TEXT NOT NULL,
    state           INTEGER NOT NULL DEFAULT 0,
    created_at      INTEGER NOT NULL,
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL,
    last_error      TEXT
);

CREATE INDEX outbox_account ON outbox (account_id, state, id);

CREATE TABLE contacts (
    account_id     INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    email          TEXT NOT NULL,
    name           TEXT,
    sent_count     INTEGER NOT NULL DEFAULT 0,
    received_count INTEGER NOT NULL DEFAULT 0,
    last_seen      INTEGER NOT NULL,
    PRIMARY KEY (account_id, email)
) WITHOUT ROWID;
";

/// v3: account tags, label preferences, shared labels and the MCP audit
/// trail (requirements A-F).
///
/// * `accounts.alias` / `accounts.color` are the account tag; `notify` is
///   the account's `NotifyRule` (see `accounts::notify_code`).
/// * `labels.override_*` / `labels.notify` are `LabelPrefs`: local-only
///   columns that the label sync never writes, so they survive it.
/// * A shared label links at most one label per account
///   (`PRIMARY KEY (shared_id, account_id)`) and a label belongs to at most
///   one shared label (`UNIQUE (account_id, label_id)`), which is what lets
///   a merged list be a k-way merge of `thread_labels` range scans without
///   de-duplication.
/// * `mcp_audit` has no foreign key on purpose: entries outlive accounts.
pub(crate) const V3_TAGS_SHARED_AUDIT: &str = "
ALTER TABLE accounts ADD COLUMN alias TEXT;
ALTER TABLE accounts ADD COLUMN color TEXT;
ALTER TABLE accounts ADD COLUMN notify INTEGER NOT NULL DEFAULT 1;

ALTER TABLE labels ADD COLUMN override_bg TEXT;
ALTER TABLE labels ADD COLUMN override_text TEXT;
ALTER TABLE labels ADD COLUMN notify INTEGER;

CREATE TABLE shared_labels (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    name            TEXT NOT NULL COLLATE NOCASE UNIQUE,
    color_bg        TEXT,
    color_text      TEXT,
    position        INTEGER NOT NULL,
    show_in_sidebar INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE shared_label_links (
    shared_id  INTEGER NOT NULL REFERENCES shared_labels(id) ON DELETE CASCADE,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    label_id   TEXT NOT NULL,
    PRIMARY KEY (shared_id, account_id),
    UNIQUE (account_id, label_id)
) WITHOUT ROWID;

CREATE TABLE mcp_audit (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    at          INTEGER NOT NULL,
    tool        TEXT NOT NULL,
    client      TEXT,
    account_id  INTEGER,
    outcome     TEXT NOT NULL,
    summary     TEXT NOT NULL,
    duration_ms INTEGER NOT NULL
);
";

/// v4: connection kinds and backend-neutral sync positions (foundation for
/// IMAP accounts and progressive backfill).
///
/// * `accounts.connection`: `serde_json(account::Connection)`; NULL = Gmail
///   API (every account that existed before this migration). Never a secret.
/// * `sync_state.cursor`: the backend's opaque incremental-sync position
///   (`account::SyncCursor`); `history_id` stays for Gmail API accounts.
/// * `sync_state.backfill`: `serde_json(syncpolicy::BackfillState)`.
pub(crate) const V4_CONNECTIONS_CURSOR: &str = "
ALTER TABLE accounts ADD COLUMN connection TEXT;
ALTER TABLE sync_state ADD COLUMN cursor TEXT;
ALTER TABLE sync_state ADD COLUMN backfill TEXT;
";

/// The full-text index. v5 rebuilds it with prefix indexes: without them a
/// prefix query merges the posting lists of every term that starts with the
/// prefix before it returns its first row, which for one or two letters is
/// most of the index (hundreds of milliseconds on a 100k-message cache, and
/// not interruptible). With them a short prefix is a single term whose
/// posting list is streamed and can be probed for one rowid in microseconds.
/// Cost: the index roughly doubles in size (about +40 % on the whole
/// database).
pub(crate) const FTS_TABLE: &str = "
CREATE VIRTUAL TABLE messages_fts USING fts5(
    subject, sender, recipients, cc, body, filenames,
    tokenize = 'unicode61 remove_diacritics 2',
    content = '',
    contentless_delete = 1,
    prefix = '1 2 3'
);
";

/// Longest prefix (in characters) that has its own FTS index; see
/// [`FTS_TABLE`].
pub(crate) const FTS_MAX_INDEXED_PREFIX: usize = 3;

/// v5: round-3 store features.
///
/// * `thread_local` is the durable home of what only this Mac knows about a
///   thread: the snooze wake time and the "resurfaced" sort boost. It is
///   keyed by thread and is **not** part of `threads`, so `clear_mailbox`
///   and a full resync do not lose a wake time. `threads.snoozed_until`,
///   `threads.resurfaced_at`, `threads.muted` and `threads.sort_date` are
///   the denormalised copies the list reads (rewritten with the rest of the
///   aggregate whenever the thread is recomputed).
/// * `threads.sort_date` = `max(last_date, resurfaced_at)` is the display
///   order: it is what `thread_labels.last_date` and `messages.thread_date`
///   hold from now on (identical to `last_date` for every existing row).
/// * `messages.unsubscribe`: `serde_json(UnsubscribeInfo)`, NULL for
///   ordinary mail.
/// * `filters`, `vacation`, `blocked_senders`: caches of Gmail settings and
///   the local block rules.
/// * The full-text index is dropped and recreated with prefix indexes; the
///   Rust half of the migration (`db::v5_rebuild`) refills it and rewrites
///   snippets that still carry a quoted "On … wrote:" header.
pub(crate) const V5_ROUND3: &str = "
CREATE TABLE thread_local (
    account_id    INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    thread_id     TEXT NOT NULL,
    snoozed_until INTEGER,
    snoozed_at    INTEGER,
    resurfaced_at INTEGER,
    PRIMARY KEY (account_id, thread_id)
) WITHOUT ROWID;

CREATE INDEX thread_local_due ON thread_local (account_id, snoozed_until)
    WHERE snoozed_until IS NOT NULL;

ALTER TABLE threads ADD COLUMN sort_date INTEGER NOT NULL DEFAULT 0;
ALTER TABLE threads ADD COLUMN snoozed_until INTEGER;
ALTER TABLE threads ADD COLUMN resurfaced_at INTEGER;
ALTER TABLE threads ADD COLUMN muted INTEGER NOT NULL DEFAULT 0;
UPDATE threads SET sort_date = last_date;

ALTER TABLE messages ADD COLUMN unsubscribe TEXT;

CREATE TABLE filters (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    id         TEXT NOT NULL,
    spec       TEXT NOT NULL,
    PRIMARY KEY (account_id, id)
) WITHOUT ROWID;

CREATE TABLE vacation (
    account_id INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    settings   TEXT NOT NULL
);

CREATE TABLE blocked_senders (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    email      TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    filter_id  TEXT,
    PRIMARY KEY (account_id, email)
) WITHOUT ROWID;

DROP TABLE messages_fts;
";

/// v7 (round 4): `outbox.failure` is the `FailureKind` of a failed entry
/// (snake_case; NULL = unknown, read as `Permanent`). The Waiting
/// membership (A16) and the contact recount (A25) are the Rust half
/// (`db::v7_backfill`); the Waiting view needs no index of its own: it is a
/// range of the `thread_labels` primary key (and of `thread_labels_all`).
pub(crate) const V7_ROUND4: &str = "
ALTER TABLE outbox ADD COLUMN failure TEXT;
";

/// v8 (A18): the contacts the user marked VIP. Keyed by the normalised
/// address (`contacts::normalize_email`) and **not** by account: a VIP is a
/// person, whatever account their mail reaches, and the flag survives the
/// address leaving the cache. Idempotent (a test may rewind `user_version`).
pub(crate) const V8_VIP: &str = "
CREATE TABLE IF NOT EXISTS vip_contacts (
    email      TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL
) WITHOUT ROWID;
";

/// v9 (learning): the local activity log the heartbeat learns from, its
/// suggestions, the rules the user accepted (or that RumoMail applied by
/// itself) and the heartbeat's run history (`rumomail_core::learn`). No
/// message bodies; subjects are cut to 120 characters. Rows of a removed
/// account go with it. Idempotent (a test may rewind `user_version`).
pub(crate) const V9_LEARNING: &str = "
CREATE TABLE IF NOT EXISTS activity (
    id         INTEGER PRIMARY KEY,
    ts         INTEGER NOT NULL,
    account_id INTEGER REFERENCES accounts(id) ON DELETE CASCADE,
    thread_id  TEXT,
    message_id TEXT,
    sender     TEXT,
    domain     TEXT,
    list       TEXT,
    newsletter INTEGER NOT NULL DEFAULT 0,
    subject    TEXT NOT NULL DEFAULT '',
    labels     TEXT NOT NULL DEFAULT '[]',
    kind       TEXT NOT NULL,
    value      TEXT,
    source     TEXT NOT NULL,
    msg_date   INTEGER
);
CREATE INDEX IF NOT EXISTS activity_ts ON activity (ts);
CREATE INDEX IF NOT EXISTS activity_sender ON activity (sender, ts);
CREATE INDEX IF NOT EXISTS activity_thread ON activity (account_id, thread_id);

CREATE TABLE IF NOT EXISTS learn_suggestions (
    id         TEXT PRIMARY KEY NOT NULL,
    kind       TEXT NOT NULL,
    account_id INTEGER REFERENCES accounts(id) ON DELETE CASCADE,
    target     TEXT NOT NULL,
    label      TEXT,
    label_name TEXT,
    reason     TEXT NOT NULL,
    confidence REAL NOT NULL,
    evidence   INTEGER NOT NULL,
    state      TEXT NOT NULL,
    origin     TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    example    TEXT
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS learn_rules (
    id         INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    matcher    TEXT NOT NULL,
    action     TEXT NOT NULL,
    origin     TEXT NOT NULL,
    suggestion TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS learn_runs (
    id          INTEGER PRIMARY KEY,
    started_at  INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    deep        INTEGER NOT NULL,
    ai          INTEGER NOT NULL,
    notified    INTEGER NOT NULL,
    summary     TEXT NOT NULL
);
";

/// v10: the contacts CRM.
///
/// Like `vip_contacts`, every table is keyed by the normalised address
/// (`contacts::normalize_email`) with no account foreign key, so the user's
/// data survives account removal and mail leaving the cache.
///
/// * `contact_meta`: one row per person that has user data, keyed by the
///   primary address; `fields_json` is `serde_json(Vec<ContactField>)`.
/// * `contact_tags`: the tags of a `contact_meta` row (case-insensitively
///   unique per person).
/// * `contact_aliases`: merged addresses; `alias` is never itself a
///   primary (`email`) of another row.
/// * `contact_hidden`: addresses never offered in composer suggestions.
///   Per address, not per person: hiding a dead alias leaves the person's
///   other addresses suggested, and a merge or unmerge changes nothing here.
///
/// Idempotent (a test may rewind `user_version`).
pub(crate) const V10_CRM: &str = "
CREATE TABLE IF NOT EXISTS contact_meta (
    email            TEXT PRIMARY KEY NOT NULL,
    display_name     TEXT,
    company          TEXT,
    title            TEXT,
    phone            TEXT,
    website          TEXT,
    notes            TEXT NOT NULL DEFAULT '',
    fields_json      TEXT NOT NULL DEFAULT '[]',
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS contact_tags (
    email TEXT NOT NULL,
    tag   TEXT NOT NULL COLLATE NOCASE,
    PRIMARY KEY (email, tag)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS contact_tags_tag ON contact_tags (tag);

CREATE TABLE IF NOT EXISTS contact_aliases (
    alias      TEXT PRIMARY KEY NOT NULL,
    email      TEXT NOT NULL,
    created_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS contact_aliases_email ON contact_aliases (email);

CREATE TABLE IF NOT EXISTS contact_hidden (
    email      TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL
) WITHOUT ROWID;
";

/// v11: sender identities (`rumomail_core::identity`).
///
/// * `identities`: the addresses an account can send as besides (or, for
///   a Gmail-reported primary, describing) its own. `source` is
///   `IdentitySource::code` (1 = imported from Gmail's send-as list and
///   replaced on every refresh, 2 = added by the user). `email` is
///   normalised (`contacts::normalize_email`). The user's choice of default
///   is the setting `identity.default.<account>`; `is_default` records
///   Gmail's `isDefault` for imported rows.
/// * `messages.delivered_json` (added by the Rust half, which can check
///   whether it exists): `Message::delivered_to`.
///
/// Idempotent (a test may rewind `user_version`).
pub(crate) const V11_IDENTITIES: &str = "
CREATE TABLE IF NOT EXISTS identities (
    account_id  INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    email       TEXT NOT NULL,
    name        TEXT NOT NULL DEFAULT '',
    reply_to    TEXT,
    signature   TEXT,
    source      INTEGER NOT NULL,
    is_default  INTEGER NOT NULL DEFAULT 0,
    verified    INTEGER NOT NULL DEFAULT 1,
    position    INTEGER NOT NULL DEFAULT 0,
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (account_id, email)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS identities_email ON identities (email);
";

/// v12: channels (`rumomail_core::channels`).
///
/// * `channels`: `fallback` is 1 for exactly one row (`#general`).
/// * `channel_threads`: the channel of a conversation. No foreign key to
///   `threads`, so filing survives a full resync; the row goes when the
///   server no longer has the conversation. `by_user` rows are the sorter's
///   examples. The listed membership is the pseudo-label
///   `write::channel_label` in `thread_labels`.
///
/// Idempotent (a test may rewind `user_version`).
pub(crate) const V12_CHANNELS: &str = "
CREATE TABLE IF NOT EXISTS channels (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL UNIQUE,
    description TEXT NOT NULL DEFAULT '',
    fallback    INTEGER NOT NULL DEFAULT 0,
    position    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS channel_threads (
    account_id  INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    thread_id   TEXT NOT NULL,
    channel_id  INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    by_user     INTEGER NOT NULL,
    filed_at    INTEGER NOT NULL,
    PRIMARY KEY (account_id, thread_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS channel_threads_channel
    ON channel_threads (channel_id, by_user, filed_at);
";

/// v14: what the rumomail.com sync knows about each item
/// (`rumomail_cloud::engine::State`). In this database, because losing the
/// accounts without this would look like deleting them.
///
/// Idempotent (a test may rewind `user_version`).
pub(crate) const V14_CLOUD: &str = "
CREATE TABLE IF NOT EXISTS cloud_items (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;
";

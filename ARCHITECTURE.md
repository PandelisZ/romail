# RumoMail architecture

RumoMail is a native macOS mail client for Gmail written in Rust with GPUI. An
account is connected over **IMAP + SMTP with an app password by default**, or
over the Gmail REST API with OAuth (advanced). Priorities, in
order: **speed** (instant start from a local cache, 120 fps lists, no UI-thread
blocking), **keyboard-first** operation, **multiple accounts**, **safety with
untrusted mail**, and **built-in AI** through the local Roder CLI.

This document is the contract for everyone working on the code. The
authoritative signatures live in `crates/rumomail-core`; when this document and
the code disagree, the code in `rumomail-core` wins and this file must be fixed.

Contents: 1 Crates · 2 Threading model · 3 Data model and SQLite schema ·
4 Sync · 5 Security rules · 6 Performance budget · 7 GPUI (pinned rev and
cheat-sheet) · 8 rumomail-app module ownership · 9 Default keymap · 10 Testing
and demo mode · 11 Build notes · 12 Roder notes · 13 Account tags, labels and
label colours · 14 Shared labels · 15 MCP server · 16 macOS integration
(notifications, one-time codes, notch popup, widget, deep links) ·
17 Connection kinds and the IMAP backend · 18 Round-3 features (snooze,
send later, backfill, polling and push, outbox view, filters, vacation,
unsubscribe, block, rich text, contacts, shortcuts, clipboard watchdog,
accessibility) · 19 Visual design and brand assets · 20 Ownership for the
round-3 phases

Sections 13-16 and the additions marked **(A-I)** elsewhere were added after
the first crates were written. Where an earlier implementation does not yet
do what they say, the implementation is what has to change.

Sections 17-20 and the additions marked **(R3)** describe round 3. Their
contracts are in `rumomail-core` with real signatures; implementations that do
not exist yet are **stubs that return `Error::unimplemented` (never panic)**
and are marked `STUB (<owner>)` in the code. Section 20 says who replaces
which stub.

---

## 1. Crates

One cargo workspace, one shared `target/` directory. Do not create extra
target dirs or worktrees.

```
crates/rumomail-core    domain types, Error, contracts (traits). No heavy deps.
crates/rumomail-store   SQLite cache (rusqlite bundled, WAL, FTS5), outbox, sync state
crates/rumomail-gmail   OAuth, Gmail REST client, MIME, sync engine + outbox (backend-neutral),
                      service facade, mock Gmail server
crates/rumomail-imap    IMAP + SMTP backend (app password / XOAUTH2), own protocol layer,
                      mock IMAP + SMTP servers                                   (R3)
crates/rumomail-ai      Roder integration (prompts, streaming, cancellation)
crates/rumomail-roder   RumoMail's Roder distribution: ChatGPT sign-in and model client, linked in
crates/rumomail-mcp     built-in MCP server (loopback Streamable HTTP) + stdio bridge binary `rumomail-mcp`
crates/rumomail-platform macOS integration: notifications, clipboard, notch popup, one-time-code
                      extractor, widget snapshot, Keychain secrets, rumomail:// plumbing
crates/rumomail-app     GPUI application, binary `rumomail`
apple/RumoMailWidget    WidgetKit extension (Swift/SwiftUI), built by scripts/bundle.sh
```

Dependency direction (no cycles, no sideways edges except where shown):

```
rumomail-app ──> rumomail-gmail ──> rumomail-core
     │              (dev: rumomail-store for tests)
     ├────────> rumomail-imap ───> rumomail-core   (dev: rumomail-gmail[mock], rumomail-store)   (R3)
     ├────────> rumomail-store ──> rumomail-core
     ├────────> rumomail-ai ─────> rumomail-roder ──> rumomail-core
     ├────────> rumomail-mcp ────> rumomail-core   (dev: rumomail-store, rumomail-gmail[mock], rmcp client)
     ├────────> rumomail-platform > rumomail-core
     └────────> rumomail-core
```

`rumomail-gmail` never depends on `rumomail-imap`: the engine reaches an IMAP
account only as `Arc<dyn MailBackend>` obtained from an
`Arc<dyn BackendProvider>` that the app registers
(`GmailService::with_provider`). `rumomail-imap` depends on `rumomail-gmail` only
in tests, to run the real engine against its mock servers.

`rumomail-gmail` receives the store as `Arc<dyn MailStore>`; it never names
`SqliteStore` outside tests. `rumomail-ai` knows nothing about mail storage.
`rumomail-mcp` sees only `Arc<dyn McpHost>` (no store type, no Gmail client, no
token store). `rumomail-platform` knows nothing about Gmail or SQLite; the
one-time-code extractor reaches `rumomail-mcp`/`rumomail-ai` callers only as an
`Arc<dyn OneTimeCodeScanner>` handed over by the app.

### Contracts (all in `rumomail-core`)

| Contract | Module | Implemented by | Expected concrete type |
|---|---|---|---|
| `MailStore` | `store` | rumomail-store | `SqliteStore` (`open(path)`, `open_in_memory()`) |
| `MailBackend` | `backend` | rumomail-gmail, rumomail-imap | `GmailClient`, `ImapBackend` (one per account) |
| `BackendProvider` **(R3)** | `account` | rumomail-imap (and rumomail-gmail internally for the API kind) | `ImapProvider::new(secrets, sync_config)` |
| `AccessTokenSource` **(R3)** | `account` | rumomail-gmail | OAuth access tokens for IMAP `XOAUTH2` |
| `TokenStore` | `backend` | rumomail-gmail | `KeychainTokenStore`, `FileTokenStore`, `MemoryTokenStore` |
| `MailService` | `service` | rumomail-gmail | `GmailService::new(store, config, token_store)` |
| `AiEngine` | `ai` | rumomail-ai | `RoderEngine::new(AiConfig)` |
| `McpHost` | `mcp` | rumomail-app (tests: over the mock stack) | consumed by `rumomail_mcp::McpServer` |
| `SecretStore` | `mcp` | rumomail-platform | `KeychainSecretStore`; `MemorySecretStore` (core, tests/demo) |
| `OneTimeCodeScanner` | `otp` | rumomail-platform | `otp::Extractor` |
| `Notifier`, `Clipboard`, `NotchPresenter`, `WidgetWriter` | `platform` | rumomail-platform | real AppKit types + recording fakes (`fake`) |
| `Printer`, `AppearanceSource` **(R3)** | `platform` | rumomail-platform | `NSPrintOperation` printer; system appearance reader; fakes |

Other shared pieces in core: ids (`ids`), model types (`model`), the outbox
vocabulary (`mutation`: `MailAction` → `Mutation`, `LabelDelta`,
`ActionReceipt`), list queries and paging (`query`), the Gmail-style search
parser (`search`), events and `EventBus` (`event`), configuration and file
locations (`config`), `CancelToken` (`cancel`), `Timestamp` (`time`).

**(A-I)** Pure logic every crate must agree on also lives in core, with
tests: colours (`color`), label hierarchy (`labels`), shared labels
(`shared`), notification rules and payloads (`notify`), MCP settings, tool
table, permission verdicts, confirmation broker and audit entry (`mcp`),
one-time-code types, freshness rule and redaction (`otp`), notch request,
widget snapshot and platform events (`platform`), `rumomail://` links
(`deeplink`).

**(R3)** New core modules: `account` (connection kinds, capabilities,
server settings, `AppPassword`, connection test + error taxonomy,
`SyncCursor`, `BackendProvider`), `snooze`, `syncpolicy` (backfill policy and
state, adaptive polling), `filters` (Gmail filters, vacation responder,
blocked senders), `unsubscribe`, `richtext`, `contacts`, `keys` (shortcut
overrides and conflict rules); `cancel::Supersede` (latest-request-wins
cancellation for search-as-you-type); `labels::ReservedLabel`
(`Romail/Snoozed`, `Romail/Muted`); in `platform`: `ClipboardWatch`,
`SystemAppearance`, `PrintDocument`.

**Default-bodied trait methods.** The `MailStore` and `MailService` methods
added for A-I have default bodies returning `Error::unimplemented(..)` so
existing implementations kept compiling. That is scaffolding, not a contract:
`SqliteStore`, the mock `MemoryStore`, `GmailService` and the demo provider
must override every one (lists in sections 3 and 13-15).

The same holds for the round-3 methods (lists in sections 3, 17 and 18).

If a contract must change: make the smallest change in `rumomail-core`, keep
every crate compiling, and say so in your report.

### Composition (what `rumomail-app` does at startup)

```rust
let config = AppConfig::load()?;                       // + CLI overrides / demo
let store: Arc<dyn MailStore> = Arc::new(SqliteStore::open(config.paths.database_file())?);
let tokens: Arc<dyn TokenStore> = /* Keychain, or File in demo mode */;
let secrets: Arc<dyn SecretStore> = /* Keychain, or rumomail_imap FileSecretStore in demo mode */;
let imap = Arc::new(ImapProvider::new(secrets.clone(), config.sync.clone()));        // (R3)
let service: Arc<dyn MailService> = Arc::new(
    GmailService::new(store.clone(), config.clone(), tokens).with_provider(imap));
let ai: Arc<dyn AiEngine> = Arc::new(RoderEngine::new(config.ai.clone()));
// open the window (paints from the cache) and only then: service.start()
```

---

## 2. Threading model (the async story)

**Decision: no async runtime of our own. Blocking code on background threads,
results delivered to GPUI.** The one tokio runtime is a single thread inside
`rumomail-roder`, for the Roder code linked in there; nothing else uses it, and
callers of that crate block like anywhere else. Three kinds of execution:

1. **UI thread** (GPUI foreground executor). Runs `render`, action handlers,
   and `cx.spawn` futures. It may only touch in-memory view state. It must
   never call the store, the mail service, the AI engine, the file system or a
   process. Budget per frame: 8 ms.

2. **GPUI background executor** (`cx.background_spawn(async move { .. })`, a
   thread pool). All calls into `MailStore`, `MailService` and `AiEngine` from
   the UI go through it. Those APIs are synchronous and blocking by contract,
   so the closure simply calls them. Everything passed in is `Send + 'static`
   (`Arc<dyn MailStore>`, owned queries).

3. **Long-lived OS threads owned by the service crates** (`std::thread`): one
   sync worker per account, a small fetch pool, the OAuth loopback listener,
   the mock server, and one reader thread per Roder process. They push
   progress to the UI over `async_channel` (re-exported as
   `rumomail_core::async_channel`), which works on any executor.

### The two patterns every view uses

Request/response (load a page, apply an action):

```rust
let store = self.store.clone();                // Arc<dyn MailStore>
let query = self.query.clone();
self.load_task = Some(cx.spawn(async move |this, cx| {
    let page = cx.background_spawn(async move {
        store.list_threads(&query, &PageRequest::top(100))   // blocking, off-thread
    }).await;
    this.update(cx, |this, cx| {               // back on the UI thread
        this.apply_page(page);
        cx.notify();
    }).ok();                                   // view may be gone: ignore
}));
```

Storing the `Task` in a field cancels the previous request when it is replaced
(stale results are dropped at the next `.await`). Use `.detach()` only for
fire-and-forget work.

Push (service events, AI token stream):

```rust
let events = service.subscribe();              // async_channel::Receiver<ServiceEvent>
cx.spawn(async move |this, cx| {
    while let Ok(event) = events.recv().await {
        if this.update(cx, |this, cx| this.on_service_event(event, cx)).is_err() { break; }
    }
}).detach();
```

Events are **invalidation hints** (`ServiceEvent::ThreadsChanged { changes }`):
the view re-reads what it shows from the store on a background task. Coalesce
bursts (one reload in flight, one queued).

Cancellation: dropping a GPUI `Task` cancels at the next `.await` but cannot
interrupt a blocking call. Long blocking operations therefore take a
`CancelToken` (attachment download) or return a handle that cancels on drop
(`AiStream`).

Working example at the pinned rev: `crates/rumomail-app/src/ui/thread_list.rs`
(`ThreadListView::new`) and its test `crates/rumomail-app/tests/shell.rs`.

### Rules inside the service crates

* `SqliteStore`: one writer connection behind a mutex plus a small pool of
  read-only connections (WAL), so a list query never waits for a sync
  transaction. Keep write transactions short (batch ≤ ~200 threads).
* HTTP is `ureq` (blocking, rustls). Per-account concurrency is bounded by
  `SyncConfig::max_concurrency` using scoped threads or a small pool.
* Never hold a lock while doing network I/O.

---

## 3. Data model and SQLite schema

Types: `rumomail-core/src/model.rs`. Ids are per-account Gmail strings; anything
crossing accounts carries `AccountId` (`ThreadKey = (AccountId, ThreadId)`).
Times are `Timestamp` = Unix **milliseconds** UTC (= Gmail `internalDate`).

### Pragmas (already implemented in `rumomail-store/src/db.rs`)

`journal_mode=WAL`, `synchronous=NORMAL`, `foreign_keys=ON`,
`temp_store=MEMORY`, `cache_size=-32000` (32 MB), `mmap_size=256 MB`,
`busy_timeout=5s`, prepared-statement cache 128. Migrations are forward-only,
tracked by `PRAGMA user_version` (`MIGRATIONS` array; v1 = `settings` table).
SQLite is compiled with optimisation even in dev builds (see §11).

### Schema sketch (store agent finalises; names are suggestions, semantics are not)

```sql
CREATE TABLE accounts (
  id INTEGER PRIMARY KEY,            -- AccountId
  email TEXT NOT NULL UNIQUE,        -- lower-case
  display_name TEXT NOT NULL, position INTEGER NOT NULL, color_index INTEGER NOT NULL,
  signature TEXT NOT NULL DEFAULT '', authenticated INTEGER NOT NULL DEFAULT 1,
  created_at INTEGER NOT NULL);

CREATE TABLE sync_state (            -- SyncState, one row per account
  account_id INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
  history_id INTEGER, initial_sync_done INTEGER NOT NULL DEFAULT 0,
  initial_page_token TEXT, initial_threads_synced INTEGER NOT NULL DEFAULT 0,
  last_synced_at INTEGER, last_error TEXT);

CREATE TABLE labels (
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  id TEXT NOT NULL, name TEXT NOT NULL, kind INTEGER NOT NULL,       -- 0 system, 1 user
  color_bg TEXT, color_text TEXT, show_in_sidebar INTEGER NOT NULL,
  PRIMARY KEY (account_id, id)) WITHOUT ROWID;

CREATE TABLE threads (               -- denormalised ThreadSummary: the list reads only this
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  id TEXT NOT NULL, subject TEXT NOT NULL, snippet TEXT NOT NULL,
  participants TEXT NOT NULL,        -- JSON [{name,email}]
  last_date INTEGER NOT NULL, message_count INTEGER NOT NULL,
  unread INTEGER NOT NULL, starred INTEGER NOT NULL, important INTEGER NOT NULL,
  has_attachments INTEGER NOT NULL, has_draft INTEGER NOT NULL,
  label_ids TEXT NOT NULL,           -- JSON ["INBOX",...]
  PRIMARY KEY (account_id, id)) WITHOUT ROWID;

CREATE TABLE thread_labels (         -- membership index that drives every list view
  account_id INTEGER NOT NULL, label_id TEXT NOT NULL,
  last_date INTEGER NOT NULL, thread_id TEXT NOT NULL, unread INTEGER NOT NULL,
  PRIMARY KEY (account_id, label_id, last_date DESC, thread_id DESC)) WITHOUT ROWID;
-- unified views: CREATE INDEX thread_labels_all ON thread_labels(label_id, last_date DESC, account_id DESC, thread_id DESC);
-- counts: label totals/unread are COUNT(*) over this table (index-only) or a maintained label_counts table.

CREATE TABLE messages (
  rowid INTEGER PRIMARY KEY,         -- FTS docid
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  id TEXT NOT NULL, thread_id TEXT NOT NULL,
  from_name TEXT, from_email TEXT NOT NULL,
  to_json TEXT NOT NULL, cc_json TEXT NOT NULL, bcc_json TEXT NOT NULL, reply_to_json TEXT NOT NULL,
  subject TEXT NOT NULL, snippet TEXT NOT NULL, date INTEGER NOT NULL,
  label_ids TEXT NOT NULL,           -- JSON; source of truth for labels
  size_estimate INTEGER NOT NULL, rfc822_message_id TEXT, in_reply_to TEXT, references_json TEXT NOT NULL,
  history_id INTEGER, has_body INTEGER NOT NULL DEFAULT 0,
  UNIQUE (account_id, id));
CREATE INDEX messages_thread ON messages(account_id, thread_id, date);

CREATE TABLE bodies (                -- separate table: list/reader metadata reads never page in bodies
  message_rowid INTEGER PRIMARY KEY REFERENCES messages(rowid) ON DELETE CASCADE,
  plain TEXT, html TEXT);            -- html is raw + untrusted; never rendered as HTML

CREATE TABLE attachments (
  message_rowid INTEGER NOT NULL REFERENCES messages(rowid) ON DELETE CASCADE,
  part_id TEXT NOT NULL, attachment_id TEXT NOT NULL, filename TEXT NOT NULL,
  mime_type TEXT NOT NULL, size INTEGER NOT NULL, content_id TEXT, inline INTEGER NOT NULL,
  PRIMARY KEY (message_rowid, part_id)) WITHOUT ROWID;

CREATE VIRTUAL TABLE messages_fts USING fts5(   -- rowid = messages.rowid
  subject, sender, recipients, body, filenames,
  tokenize = 'porter unicode61 remove_diacritics 2',
  content = '', contentless_delete = 1);        -- contentless: text is not stored twice

CREATE TABLE drafts (
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  id TEXT NOT NULL, json TEXT NOT NULL, updated_at INTEGER NOT NULL,   -- serde_json(Draft)
  PRIMARY KEY (account_id, id)) WITHOUT ROWID;

CREATE TABLE outbox (
  id INTEGER PRIMARY KEY AUTOINCREMENT,         -- MutationId; replay order
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  mutation TEXT NOT NULL,                       -- serde_json(Mutation), shape pinned by tests in core
  state INTEGER NOT NULL DEFAULT 0,             -- 0 pending, 1 failed
  created_at INTEGER NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
  next_attempt_at INTEGER NOT NULL, last_error TEXT);

CREATE TABLE contacts (              -- composer autocomplete; maintained on message upsert
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  email TEXT NOT NULL, name TEXT, sent_count INTEGER NOT NULL DEFAULT 0,
  received_count INTEGER NOT NULL DEFAULT 0, last_seen INTEGER NOT NULL,
  PRIMARY KEY (account_id, email)) WITHOUT ROWID;

CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;  -- exists (v1)
```

#### Schema additions (A-I): a new migration, never an edit of an applied one

```sql
-- A. account tag + F. per-account notification rule
ALTER TABLE accounts ADD COLUMN alias TEXT;                        -- Account::alias, NULL = unset
ALTER TABLE accounts ADD COLUMN color TEXT;                        -- '#rrggbb', NULL = palette[color_index]
ALTER TABLE accounts ADD COLUMN notify INTEGER NOT NULL DEFAULT 1; -- NotifyRule: 0 all, 1 inbox_only, 2 important, 3 none

-- B. local label colour override + F. per-label notification rule (LabelPrefs).
-- labels.color_bg/color_text stay "what Gmail says". Prefs are local-only and
-- must survive replace_labels/upsert_label, hence separate columns that the
-- label sync never writes.
ALTER TABLE labels ADD COLUMN override_bg TEXT;
ALTER TABLE labels ADD COLUMN override_text TEXT;
ALTER TABLE labels ADD COLUMN notify INTEGER;                      -- NULL = no override

-- D. shared labels
CREATE TABLE shared_labels (
  id INTEGER PRIMARY KEY AUTOINCREMENT,        -- SharedLabelId, never reused
  name TEXT NOT NULL COLLATE NOCASE UNIQUE,
  color_bg TEXT, color_text TEXT,
  position INTEGER NOT NULL, show_in_sidebar INTEGER NOT NULL DEFAULT 1);
CREATE TABLE shared_label_links (
  shared_id INTEGER NOT NULL REFERENCES shared_labels(id) ON DELETE CASCADE,
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  label_id TEXT NOT NULL,                      -- may be 'local:…' until rebind_label
  PRIMARY KEY (shared_id, account_id),         -- one link per account
  UNIQUE (account_id, label_id)) WITHOUT ROWID;-- a Gmail label belongs to at most one shared label

-- E. MCP audit trail (no message content, no codes, no tokens)
CREATE TABLE mcp_audit (
  id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL,
  tool TEXT NOT NULL, client TEXT, account_id INTEGER,   -- no FK: entries outlive accounts
  outcome TEXT NOT NULL,                       -- AuditOutcome, snake_case
  summary TEXT NOT NULL, duration_ms INTEGER NOT NULL);
```

#### Schema additions (R3)

**v4 is applied (`schema::V4_CONNECTIONS_CURSOR`)** and implemented in
`rumomail-store` by the foundation step:

```sql
ALTER TABLE accounts   ADD COLUMN connection TEXT;  -- serde_json(account::Connection); NULL = Gmail API. Never a secret.
ALTER TABLE sync_state ADD COLUMN cursor TEXT;      -- account::SyncCursor (opaque per backend)
ALTER TABLE sync_state ADD COLUMN backfill TEXT;    -- serde_json(syncpolicy::BackfillState)
```

`insert_account` / `update_account` / `list_accounts` round-trip
`Account::connection`; `sync_state` / `set_sync_state` round-trip `cursor` and
`backfill`; `apply_remote_batch` writes `RemoteBatch::{cursor, backfill}` in
the batch's transaction.

**v5 is reserved for the store owner** (one migration; names are
suggestions, semantics are not):

```sql
-- Snooze wake times + resurfacing + mute (ThreadLocal). Keyed by thread, NOT a
-- column of `threads`: clear_mailbox and a full resync must not lose a wake time.
CREATE TABLE thread_local (
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  thread_id TEXT NOT NULL,
  snoozed_until INTEGER,             -- wake time; NULL = not snoozed (or snoozed elsewhere)
  snoozed_at INTEGER,
  resurfaced_at INTEGER,             -- sort key boost after a wake; cleared by a newer message
  PRIMARY KEY (account_id, thread_id)) WITHOUT ROWID;
CREATE INDEX thread_local_due ON thread_local(account_id, snoozed_until) WHERE snoozed_until IS NOT NULL;
-- thread_labels.last_date and threads' ordering use ThreadSummary::sort_date()
-- = max(last_date, resurfaced_at). `muted` is derived: the thread carries the
-- account's Romail/Muted label.

ALTER TABLE messages ADD COLUMN unsubscribe TEXT;   -- serde_json(UnsubscribeInfo); NULL for ordinary mail

CREATE TABLE filters (                              -- Gmail filters cache (Gmail API accounts)
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  id TEXT NOT NULL,                                 -- 'local:…' until rebind_filter
  spec TEXT NOT NULL,                               -- serde_json(FilterSpec)
  PRIMARY KEY (account_id, id)) WITHOUT ROWID;
CREATE TABLE vacation (
  account_id INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
  settings TEXT NOT NULL);                          -- serde_json(VacationSettings)
CREATE TABLE blocked_senders (
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  email TEXT NOT NULL,                              -- lower-case
  created_at INTEGER NOT NULL, filter_id TEXT,
  PRIMARY KEY (account_id, email)) WITHOUT ROWID;   -- is_sender_blocked = PK lookup
```

The outbox table is unchanged: the new work rides in `mutation` JSON
(`snooze_threads`, `unsnooze_threads`, `send_scheduled`, `create_filter`,
`delete_filter`, `update_vacation`; shapes pinned by tests in core).
`next_attempt_at` of a `SendScheduled` row is its `send_at`. The existing
`contacts` table feeds the contacts view (aggregated across accounts by
address). Backfill policy per account is a `settings` row
(`syncpolicy::backfill_policy_key`). Keymap overrides, snooze presets and the
polling policy are `config.toml` sections (`[keymap]`, `[snooze]`,
`[sync.polling]`).

New/changed `MailStore` obligations (R3), all default-bodied stubs today
unless noted:

* `apply_remote_batch`: apply `RemoteBatch::label_sets` (complete label set
  per cached message; today refused with an error when non-empty); clear a
  wake time when server data shows a snoozed thread back in the Inbox or
  without the `Romail/Snoozed` label; clear `resurfaced_at` when a newer
  message arrives; store `Message::unsubscribe`; store **cleaned snippets**
  (`model::clean_snippet`) in `messages.snippet` and the thread summary, so
  the search overlay, MCP, notifications and the widget stop showing the
  "On … wrote:" header (M1).
* `apply_local_mutation`: `SnoozeThreads` / `UnsnoozeThreads` (delta + wake
  time + `resurfaced_at`), `CreateFilter` / `DeleteFilter` (filter row),
  `UpdateVacation` (cached settings), `SendScheduled` (outbox row only).
  Today these get the generic treatment only: the label delta is applied and
  the outbox row written, nothing else.
* `list_threads` / `count_threads`: `MailboxView::Reserved` and
  `MailboxView::Contact` (today: error); fill `ThreadSummary::local`; order
  by `sort_date`.
* `list_threads_cancellable` (P2): interrupt the running statement on that
  reader connection (`sqlite3_progress_handler` checking the `CancelToken`,
  or `Connection::get_interrupt_handle`), return `Error::Cancelled`, leave the
  connection usable; and bound one- and two-letter / very common prefix
  queries (newest-first early termination) to the 30 ms budget.
* `due_snoozes`, `list_snoozes`, `list_filters`, `replace_filters`,
  `rebind_filter`, `vacation`, `put_vacation`, `list_blocked_senders`,
  `block_sender`, `unblock_sender`, `is_sender_blocked`, `list_contacts`,
  `get_contact`, `prune_mailbox`, `get_mutation` (default works; an indexed
  override is welcome), `clear_mailbox` keeps wake times.
* `reserved_label` has a complete default (lookup by name).

A shared-label list is a `thread_labels` scan over the linked
`(account_id, label_id)` pairs merged in the usual order (few pairs: a k-way
merge of index-ordered scans, or `WHERE (account_id, label_id) IN (VALUES …)
ORDER BY last_date DESC, account_id DESC, thread_id DESC` with de-duplication
of a thread that carries two linked labels). Counts are sums over the links.
The outbox table is unchanged: label CRUD rides in `mutation` JSON
(`create_label` / `update_label` / `delete_label`, shapes pinned in core).
Notification config, one-time-code config, notch config and MCP config are
**not** in SQLite: they are sections of `config.toml` (`AppConfig`).

New/changed `MailStore` obligations (A-I): `update_account` persists `alias`,
`color`, `notify`; `list_labels`/`get_label` fill `Label::local`;
`replace_labels`/`upsert_label` keep prefs, keep `local:` labels and re-overlay
pending label edits; `delete_label` drops shared links; `apply_local_mutation`
handles the three label mutations; `list_threads`/`count_threads` handle
`MailboxView::SharedLabel` and resolve `label:` per account and against shared
names; plus the default-bodied methods to override: `set_label_prefs`,
`rebind_label`, `list_shared_labels`, `create_shared_label`,
`update_shared_label`, `delete_shared_label`, `link_shared_label`,
`unlink_shared_label`, `append_mcp_audit`, `list_mcp_audit`,
`prune_mcp_audit`.

### Semantics the store must implement (see `rumomail-core/src/store.rs`)

* **Messages are the source of truth for labels.** `threads` and
  `thread_labels` are derived and recomputed for every touched thread inside
  the same transaction.
* **Membership rule.** A thread is listed under label `L` iff some message
  contributes `L`. A message carrying `TRASH` contributes only `TRASH`; one
  carrying `SPAM` contributes only `SPAM`. `ROMAIL_ALL` (All Mail) = any
  non-trash, non-spam message. Summary fields are computed over the non-trash,
  non-spam messages when there are any, otherwise over all messages.
* **Ordering/paging.** `(last_date DESC, account_id DESC, thread_id DESC)`;
  `PageStart::{Top, After(cursor), Offset(n)}`; `count_threads` is cheap.
* **Search.** `MailboxView::Search(text)` → `SearchQuery::parse` → FTS5
  `MATCH` for text/phrases/subject + SQL predicates for the structured
  filters; results are threads, newest first; Trash/Spam excluded unless the
  query names them (`SearchQuery::includes_spam_trash`). Bare words are prefix
  matches. FTS query text is always passed as a bound parameter with tokens
  quoted (user input must not be able to inject FTS syntax errors).
* **`apply_remote_batch`** merges server data and then re-applies the label
  deltas of pending outbox entries for the touched threads (optimistic state
  wins until the server confirms). `body: None` never erases a cached body.
* **`apply_local_mutation`** applies the label delta and appends the outbox
  row atomically.

---

## 4. Sync design

**(R3)** The engine and the outbox are backend-neutral: they hold an
`Arc<dyn MailBackend>` and never name `GmailClient`. Three things changed
relative to the description below, each detailed in section 18: the position
is an opaque `SyncCursor` (`current_cursor` / `changes_since`; `history_id`
is the Gmail API's encoding of it), the initial sync stops at
`SyncConfig::initial_sync_threads` and a **progressive backfill** continues
in the background (the 5,000-conversation cap is gone), and the fixed poll
interval is replaced by **adaptive polling** for API accounts and **IDLE
push** for IMAP accounts.

One worker thread per account (`rumomail-gmail::sync`). The loop:

```
loop {
  drain outbox (due entries, oldest first)
  if !state.initial_sync_done { initial sync step } else { incremental sync }
  publish SyncStatusChanged; wait for poll interval or sync_now() wake-up or shutdown
}
```

### Initial sync (fast first paint, resumable)

1. `profile()` → remember `history_id` **before** listing (anything that
   changes during the download is replayed by the first incremental sync).
2. `list_labels()` → `replace_labels`.
3. Page through `threads.list` newest first (`SyncConfig::page_size`, up to
   `initial_sync_max_threads`). For each page: `get_threads(ids, Metadata)`
   concurrently → `apply_remote_batch` → `ThreadsChanged`. The **first page is
   the Inbox** (`labelIds=INBOX`) so the inbox appears within one round trip;
   then the whole mailbox.
4. After each page persist `SyncState { initial_page_token, initial_threads_synced }`
   so a restart resumes instead of starting over.
5. When done: `initial_sync_done = true`, `history_id` = the value from step 1.
6. Bodies are **not** downloaded up front. They are fetched on demand
   (`MailService::load_thread`, `Full` format) and the worker pre-fetches
   bodies for the newest N inbox threads in idle time so opening recent mail
   is instant.

### Incremental sync (history API)

`history(start = state.history_id)` paged to the end, flattened into
`HistoryChange`s, compacted per message, then:

* `MessageAdded` → fetch those messages/threads (`Metadata`), upsert.
* `LabelsAdded/Removed` → `RemoteBatch::label_changes` (no fetch needed) if the
  message is cached, otherwise fetch it.
* `MessageDeleted` → `deleted_messages`.
* One `apply_remote_batch` with `history_id = page.history_id` (cursor advances
  atomically with the data). Unread messages reported by a `MessageAdded`
  record → `NewMail` (an old message that is only downloaded because one of
  its labels changed is not new mail).
* `Error::HistoryExpired` (HTTP 404) → `clear_mailbox`, restart initial sync.

### Outbox (optimistic mutations)

`MailService::apply(MailAction)` → per account: compute the `Mutation`(s) and
the inverse actions from current state → `MailStore::apply_local_mutation`
(local effect + outbox row, one transaction) → emit `ThreadsChanged` → return
`ActionReceipt` (undo). No network on this path.

The worker replays due entries in id order: success → `complete_mutation`;
transient error (`Error::is_transient`) → `retry_mutation` with exponential
backoff (1 s · 2ⁿ, cap 5 min, ±20 % jitter); `RateLimited` honours
`retry_after`; `AuthRequired` → stop, mark account unauthenticated, emit
`AccountsChanged`; other errors → `fail_mutation` + `MutationFailed` (the next
sync makes the cache match the server again). Sends use
`Mutation::SendDraft { not_before }` = undo-send window. Draft saves are
coalesced: `SaveDraft` reads the draft's current content at replay time.
`rebind_draft` renames `local:` ids once Gmail assigns one.

**(R3)** `Mutation::SendScheduled { draft_id, send_at }` is `SendDraft` held
until `send_at`; both are "send entries" (`Mutation::is_send`) and share the
exactly-once rules below. When `MailBackend::send_draft` answers
`Error::Unsupported` (IMAP), the engine builds the message itself, calls
`send_message` and deletes the server draft. Every outbox change that alters
what `PendingMutation::shows_in_outbox` selects publishes
`ServiceEvent::OutboxChanged`.

What counts as a failure: only an answer in which the server *refuses* the
change (4xx). `Error::Network` and `RateLimited` never fail an entry however
often they repeat (`attempts` only drives the backoff), and entries stopped
by the network are replayed as soon as a download succeeds again, without
waiting for their backoff time. 5xx answers fail an entry only after
`EngineTuning::max_attempts` of them spread over at least
`EngineTuning::give_up_after` (15 min). A failed entry can be queued again
with `MailService::retry_mutation`.

Sending is exactly-once as far as the client can make it: the outbox writes
a `Message-ID` into `Draft::send_message_id` before `messages.send` leaves,
every attempt builds the message under that id, and an attempt that finds
the id already set first looks the message up (`q=rfc822msgid:<id>`) and
treats a hit as sent. `GmailClient` never retries a send on its own. The
service clears the id when the draft's content changes.

Trash/untrash are modelled locally as label deltas (+TRASH −INBOX and the
inverse); the mock server implements the same rule.

**(A-I) Label definitions go through the outbox too.** `create_label`,
`update_label`, `rename_label`, `delete_label` and
`set_label_color(.., ColorTarget::Gmail)` are optimistic: local effect +
`Mutation::CreateLabel { label_id: "local:<uuid>", spec }` /
`UpdateLabel { label_id, spec }` / `DeleteLabel { label_id }`. Replay:

* `CreateLabel` → `labels.create` → `MailStore::rebind_label(local, remote)`
  (label row, message label sets, thread aggregates, shared links and pending
  outbox entries, atomically) → `ServiceEvent::LabelIdAssigned` +
  `LabelsChanged`. A 409 "label exists" means the name is taken on the server
  (created elsewhere meanwhile): look it up by name and rebind to it.
* `UpdateLabel` → `labels.patch` (name, `labelListVisibility`, `color`).
  Nesting is a rename; a subtree rename is one entry per label
  (`labels::rename_plan`). An entry still carrying a `local:` id when it is
  replayed follows the rebind like drafts do.
* `DeleteLabel` → `labels.delete`; skipped if the id is still `local:`; 404
  is success.
* Label sync (`labels.list` → `replace_labels`) must not undo pending label
  edits: the store re-overlays them (section 3).
* Label colours: Gmail accepts only its fixed palette for
  `color.backgroundColor`/`textColor`. `rumomail-gmail` owns the palette table
  (taken from the Gmail API reference, not from memory) and rejects other
  colours with `Error::Invalid` *before* queueing; the mock server enforces
  the same palette so the rule is tested.
* The mock server implements `labels.create/patch/delete` (with the palette
  and duplicate-name rules) and reports label colours in `labels.list`.

`ServiceEvent::NewMail` **(A-I, changed)**: emitted for messages added by an
incremental sync that are unread and not sent/draft/spam/trash, whether or
not they are in the Inbox, and never during initial sync, resync, backfill or
remote search. It is the "just arrived" signal for notifications and one-time
codes; consumers filter with `notify::should_notify`.

### Backoff and rate limiting

Per-account token bucket sized for Gmail's 250 quota units/s per user;
`threads.get` = 10 units, so ≤ ~20 concurrent/s; default concurrency 8.
`MailBackend` implementations never retry (except one token refresh on 401);
the worker owns retry policy. Offline → `SyncPhase::Offline`, retry with
backoff, UI keeps working from cache.

### OAuth

**(R3)** OAuth is now the *advanced* way to connect (section 17). The
scopes requested are `rumomail_gmail::oauth::DEFAULT_SCOPES` (`gmail.modify`,
`gmail.send`, `userinfo.email`, `userinfo.profile`) **plus
`gmail.settings.basic`** (`config::GMAIL_SETTINGS_SCOPE`; filters and vacation
responder), which the gmail owner adds to that list and to the mock OAuth
server. An account
whose stored grant lacks it (`OAuthTokens::has_scope`) reports
`Capabilities::gmail_api_without_settings()`; settings calls answer
`Error::MissingScope` and the UI offers `MailService::begin_reauthorize`.
`https://mail.google.com/` (`GMAIL_IMAP_SCOPE`) is requested only for an IMAP
account that authenticates with XOAUTH2.

Installed-app flow with PKCE (S256) and a loopback redirect
`http://127.0.0.1:<random port>/callback`; `state` is checked; the **app**
opens `AuthFlow::authorize_url` in the system browser. Tokens go to the macOS
Keychain (service `com.rumomail.app`; Romail 0.2.x items under `sh.roder.romail` are read once and copied, `rumomail_core::keychain`, account = e-mail); `FileTokenStore`
(0600 JSON) is for tests and demo mode. Scope: `gmail.modify`. Endpoints and
API base are overridable (`config.toml [google]`, env `RUMOMAIL_GMAIL_API_BASE`,
`RUMOMAIL_OAUTH_AUTH_URL`, `RUMOMAIL_OAUTH_TOKEN_URL`, `RUMOMAIL_OAUTH_REVOKE_URL`).
Client id/secret come only from the user (Settings UI, config file, or env
`RUMOMAIL_GOOGLE_CLIENT_ID` / `RUMOMAIL_GOOGLE_CLIENT_SECRET`). None is embedded.

---

## 5. Security rules

Mail is hostile input. These rules are not negotiable.

1. **No scripts; remote content only in full HTML, as the user chose.**
   `MessageBody::html` is stored raw. The readable view feeds it to
   `render_body`, which parses it and emits `RenderedBody` (blocks of text
   spans with a fixed set of style flags). That view makes no network request
   because of message content: remote images become `ImagePlaceholder`,
   tracking pixels vanish, CSS is ignored,
   `<script>/<style>/<iframe>/<object>/<form>` content is dropped.
   The one exception is full HTML (`[reading] full_html`, on by default;
   `crates/rumomail-html`, `rumomail-app/src/ui/reader/designed.rs`). The HTML
   goes through litehtml's email preparation (charset decoding, legacy
   attributes to CSS, its sanitiser: no `script`, `iframe`, `object`,
   `embed`, `form` or `on*` attribute, no style sheet `<link>`), is laid out
   by litehtml (C++, vendored, no script engine) on a background thread and
   drawn by a GPUI element from the recorded draw calls. Every layout has a
   budget, because litehtml's table layout is exponential in the nesting
   depth: a deadline checked inside litehtml's render paths (RumoMail's patch,
   `vendor/litehtml-sys/README.rumomail.md`), a bounded wait for the
   process-wide layout lock, and a byte-scan preflight that skips mail
   nesting tables deeper than `rumomail_html::MAX_TABLE_DEPTH`. Mail over
   budget is shown readable with a note and remembered
   (`designed/slow.rs`). `import_css`
   returns nothing, so no style sheet or font is ever fetched. Images:
   `cid:` from the message's own parts, `data:`, and `http(s)` only when
   `[reading] load_remote_images` is on (the default): HTTPS only (`http`
   upgraded), no cookies, no Referer, public addresses only, capped in
   size, through one background fetcher with a per-host limit and a disk
   cache (`mail-images/` in the data directory). The reader warms the
   conversations next to the list's cursor ahead of time
   (`rumomail-app/src/ui/reader/warm.rs`) and fetches less for them than
   opening would, never more: remote images only with that setting on,
   never for mail in Spam or Trash, and never one that could be a tracking
   pixel (only images the mail sizes larger than 2 px on both sides); the
   rest load when the message is opened. Warming marks nothing read and
   logs nothing as seen. Its layouts yield to the open conversation's
   (`Budget::yields`, the litehtml-sys patch's waiting count): they stop as
   soon as one of those waits for the engine; mail too slow for a layout
   on demand joins the slow set ahead of time. A link opens only on a click, through the
   reader's normal link path (rule 2). TLS validation is never relaxed.
2. **Links open only on explicit user action** (click/keyboard on a link, with
   the real target shown). Only `http:`, `https:` and `mailto:` (and, in
   full HTML, `tel:` with a plausible number) survive
   sanitisation; `javascript:`, `data:`, `file:` and friends are dropped. When
   the visible text looks like a URL that differs from the target, show the
   target.
3. **Attachments** are saved under the app's attachments dir with sanitised
   file names (no path separators, no leading dots, length-capped) and opened
   only on explicit user action. Never executed.
4. **AI isolation** (details in `rumomail-core/src/ai.rs`): mail text goes into
   the prompt only inside delimited untrusted-data blocks with an instruction
   not to follow anything inside; delimiters are made unforgeable (strip or
   escape the delimiter token from the data, or use a random per-request
   nonce). Roder runs in a fresh empty temp directory, with a scrubbed
   environment, **never** in bypass/auto-approve mode, and every approval or
   tool request is denied/ignored. Model output is untrusted text: shown or
   put in an editable draft, never executed, never auto-sent; generated search
   queries must re-parse with `SearchQuery::parse`.
5. **Secrets.** Never log tokens, auth codes, the client secret or
   `Authorization` headers. `OAuthTokens` and `GoogleConfig` have redacting
   `Debug` impls (tested); do not add derived `Debug` to types holding
   secrets. Tokens never enter SQLite. `config.toml` is written 0600.
6. **SQL** is always parameterised; FTS input is quoted (see §3).
7. **No invented credentials** and no claim of real-Gmail verification: all
   automated testing uses the mock server.
8. **(A-I) MCP clients are semi-trusted.** They hold the bearer token but are
   usually LLM agents that have just read hostile mail. Loopback bind, peer,
   `Host` and `Origin` checks, bearer token, per-call permission verdict,
   in-app confirmation for send/trash/delete-label by default, untrusted-data
   marking of results, rate limit, audit trail. Details in section 15.
9. **(A-I) One-time codes** are detected locally only. A code (or text known
   to contain one) is never logged, never sent to Roder, never written to the
   widget snapshot or the audit trail, and never returned over MCP unless the
   user enabled `mcp.expose_one_time_codes`. `OneTimeCode` has a redacting
   `Debug` and no `Serialize`; callers use `otp::redact_code`. The clipboard
   copy is marked concealed + transient.
10. **(A-I) `rumomail://` links are untrusted input** (any app or web page can
    open one). They only navigate or pre-fill; nothing in a link sends,
    deletes or changes mail. Parsing is strict and size-capped
    (`deeplink::DeepLink::parse`).
11. **(A-I) Notification, notch and widget text** is untrusted e-mail text
    shown as plain text. The widget extension reads one JSON file and has no
    network, database or Keychain access.

12. **(R3) App passwords** are full-access credentials. They exist in the
    text field, in an `AppPassword` in memory (redacting `Debug`, no
    `Serialize`/`Display`, zeroed on drop) and in the Keychain (`SecretStore`
    item `imap-password:<email>`; a 0600 file store only for the mock server's
    fake passwords in tests and demo mode). Never in SQLite, `config.toml`,
    argv, the environment, a log or trace line, an error message, an event,
    an MCP result, the widget snapshot or a panic message. The IMAP/SMTP
    tracer redacts `LOGIN` / `AUTHENTICATE` / `AUTH` lines; a test greps a
    whole mock session's logs and errors for the password.
13. **(R3) No plaintext mail protocols, no unverified TLS.**
    `TransportSecurity` has only `Tls` and `StartTls`; STARTTLS is mandatory
    before any credential and a server that does not offer it is an error
    (`TlsUnavailable`). There is no option, flag or environment variable that
    disables certificate verification. Tests trust a throw-away CA through
    `TrustRoots::PublicAnd`, which is not reachable from user configuration.
14. **(R3) Unsubscribe is always user-initiated** and never follows
    redirects or sends cookies/credentials (`rumomail_core::unsubscribe`). Not
    exposed to AI or MCP.
15. **(R3) Rich-text compose does not touch the reader's sanitiser.** The
    composer edits a `RichText` document (no HTML is ever parsed from user
    input; paste is plain text). Outgoing HTML is generated by
    `RichText::to_html` from an allow-list (`richtext::ALLOWED_TAGS`), with
    escaping and only `http`/`https`/`mailto` links. Incoming mail keeps
    going through `render_body` unchanged; a round-trip test proves the
    reader renders our own HTML to the same blocks.
16. **(R3) The clipboard watchdog** receives a digest of the code, never the
    code (section 18).

---

## 6. Performance budget

Measured on the release build, Apple Silicon, 100k-message cache unless noted.

| Interaction | Budget | How |
|---|---|---|
| Cold start → window with cached inbox painted | ≤ 300 ms | open DB, one indexed page query (≤ 2 ms), no network before first paint |
| Thread list scroll | 120 fps: ≤ 8.3 ms/frame, ≤ 2 ms in our render code | `uniform_list`, fixed row height, rows built only for the visible range, no DB/alloc-heavy work in `render`, pages cached in memory |
| `j`/`k` cursor move | next frame (≤ 8 ms) | in-memory only |
| Label page (100 rows) from SQLite | ≤ 2 ms | `thread_labels` covering index + `threads` PK lookups |
| `count_threads` for a label | ≤ 1 ms | index-only |
| Open a thread whose bodies are cached | ≤ 16 ms to first paint, ≤ 50 ms fully laid out | one `get_thread`, `render_body` off-thread, virtualised `list` for long threads |
| Open a thread needing a body fetch | header instantly, body ≤ network + 20 ms | optimistic header from the summary |
| Local search, typical query | ≤ 30 ms per page | FTS5, contentless index, prefix queries |
| Archive/star/etc. | UI updated ≤ 16 ms | optimistic local transaction (≤ 3 ms), network later |
| Initial sync: inbox visible | ≤ 2 s after sign-in on broadband | inbox-first, metadata format, 8-way concurrency |
| Idle CPU | ~0 % | no polling loops on the UI thread; workers sleep on a condvar/timer |
| Memory | ≤ 250 MB with 100k messages cached | bodies stay in SQLite; list holds summaries for loaded pages only |

The 100k-message rows describe the cache, not what a default sync
downloads: `SyncConfig::initial_sync_max_threads` is 5,000 conversations per
account (0 = no limit), so a real mailbox only reaches that size when the
limit is raised. Older mail is reached through remote search.

The reader is a virtualised `list` of rows (header, one row per body block,
attachments, footer): a message of any length builds only the rows on
screen, and text blocks are cut at 6,000 bytes so no single row is large.

**(R3) open items against this table** (owners in section 20):

* P1 cold start was 335-450 ms against 300 ms. **Done in round 3:** 212-334
  ms, median 278, 9 of 10 runs under 300 on a 54,004-conversation cache
  (README, "What was verified"). `startup.rs` records every stage
  (`rumomail --startup-trace`); `startup::prefetch` reads the accounts and the
  first inbox page on a background thread as soon as the store is open, and
  `Mailbox::new` / `ThreadList::new` take them, so the first frame carries
  mail; the menu bar, `Backend::start` (sync workers, MCP, notification
  permission) and the Roder probe wait for `startup::launching()` to end.
  What remains is AppKit and GPUI window creation and about 115 ms between
  the first build and the first display-link frame, none of it ours.
* P2 one- and two-letter and very common search terms take 80-130 ms against
  30 ms, and a running query could not be cancelled: store owner
  (`list_threads_cancellable`, bounded prefix queries) and search owner
  (`cancel::Supersede`, one generation per keystroke).

Accessibility **(R3, corrected)**: the earlier statement that the pinned GPUI
revision has no accessibility tree was wrong. It ships AccessKit with a macOS
adapter; the app simply never annotated its elements. See section 18,
"Accessibility".

`rumomail-store` carries criterion benches for the SQLite rows of this table
(seeded 100k-message database). Debug-build numbers are not meaningful for
render; they are for SQLite (it is built optimised in every profile).

Measured so far (foundation, debug build): process start → window opened
≈ 110 ms warm; 50,000-row placeholder list scrolls and renders only visible
rows.

---

## 7. GPUI

### Pinned revision

```
https://github.com/zed-industries/gpui.git
rev = edf25d5cdbacf1faa3eaf9cd4923fc40fde7d798   (crate version 0.3.0, edition 2024, toolchain 1.100)
```

Pinned in the workspace `Cargo.toml` for both `gpui` and `gpui_platform`
(feature `font-kit`; text does not render on macOS without it). Source for
reading: `~/.cargo/git/checkouts/gpui-*/edf25d5/`. **Read the source and the
examples there instead of trusting memory; this API moves quickly.** Useful
files (paths relative to that checkout):

| Topic | File |
|---|---|
| App + window boot | `crates/gpui/examples/hello_world.rs`, `docs/src/quick-start.md` |
| Virtualised uniform rows | `crates/gpui/examples/uniform_list.rs`, `crates/gpui/src/elements/uniform_list.rs` |
| Variable-height virtual list | `crates/gpui/examples/list_example.rs`, `crates/gpui/src/elements/list.rs` |
| Text input (IME, selection, clipboard) | `crates/gpui/examples/input.rs`, `crates/gpui/examples/view_example/` (editor, input, text area) |
| Actions, key bindings, contexts | `docs/src/concepts/actions.md`, `crates/gpui/src/keymap/` |
| Focus, tab stops | `docs/src/concepts/focus.md`, `crates/gpui/examples/tab_stop.rs`, `focus_visible.rs` |
| Async, tasks | `docs/src/concepts/async.md` |
| Entities, contexts | `docs/src/concepts/entities.md`, `contexts.md` |
| Tests | `docs/src/concepts/testing.md`, `crates/gpui/examples/testing.rs` |
| Styled/clickable text | `crates/gpui/examples/text.rs`, `text_layout.rs`, `crates/gpui/src/elements/text.rs` |
| Scrolling | `crates/gpui/examples/scrollable.rs` |
| Popovers/overlays | `crates/gpui/examples/popover.rs` (`deferred`, `anchored`) |
| Menus | `crates/gpui/examples/set_menus.rs` |
| Style methods | `crates/gpui/src/styled.rs`, `crates/gpui/src/elements/div.rs`, `interactivity.rs` |

Our own working reference: `crates/rumomail-app/src/{app.rs,keymap.rs,theme.rs}`,
`src/ui/{shell.rs,thread_list.rs}`, `tests/shell.rs`.

### Cheat-sheet (verified against the pinned rev)

**App setup**

```rust
use gpui::{App, AppContext as _, QuitMode, TaskExt as _, WindowOptions, prelude::*};

gpui_platform::application()
    .with_quit_mode(QuitMode::LastWindowClosed)
    .run(|cx: &mut App| {
        cx.set_global(MyGlobal { .. });                    // impl gpui::Global
        cx.bind_keys([KeyBinding::new("cmd-k", TogglePalette, None)]);
        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());  // global handler (runs if nothing on the focus path handled it)
        cx.set_menus([Menu::new("RumoMail").items([MenuItem::action("Quit", Quit)])]);
        cx.open_window(WindowOptions { .. }, |window, cx| cx.new(|cx| Root::new(window, cx)))
            .detach_and_log_err(cx);                       // open_window returns a Task<Result<WindowHandle<V>>>
        cx.activate(true);
    });
```

`WindowOptions` fields used: `window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(w), px(h)), cx)))`,
`titlebar: Some(TitlebarOptions { title, appears_transparent, traffic_light_position })`,
`window_min_size`. `gpui::prelude::*` brings `Context, Render, IntoElement,
ParentElement, Styled, InteractiveElement, StatefulInteractiveElement,
FluentBuilder (.when/.map), AppContext as _, TaskExt as _`.

**Entities and contexts**

* `cx.new(|cx: &mut Context<T>| T { .. }) -> Entity<T>`; `entity.read(cx)`,
  `entity.update(cx, |this, cx| ..)`, `entity.downgrade() -> WeakEntity<T>`,
  `weak.update(cx, ..) -> Result<_>`.
* `Context<T>` derefs to `App`. In a view: `cx.notify()` (redraw),
  `cx.emit(Event)` (needs `impl EventEmitter<Event> for T {}`),
  `cx.subscribe(&entity, |this, emitter, event, cx| ..) -> Subscription`,
  `cx.observe(&entity, |this, observed, cx| ..)`, `cx.observe_global::<G>(..)`.
  **Keep the `Subscription`** (store it in the view) or it is dropped and stops.
* A view is any `T: Render`:
  `fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement`.
  An `Entity<V: Render>` is itself an element: `.child(self.list.clone())`.
* Globals: `cx.global::<G>()`, `cx.set_global(g)`, `cx.global_mut::<G>()`.
* Render closures need owned data; `window`/`cx` handler signature is always
  `(&Event, &mut Window, &mut App)`, or via `cx.listener(|this, event, window, cx| ..)`
  which adds `&mut Self` and `&mut Context<Self>`.

**Elements and styling** (Tailwind-like, on `div()`)

* Layout: `.flex() .flex_col() .flex_1() .flex_none() .items_center()
  .justify_between() .gap_2() .size_full() .w(px(220.)) .h_full() .min_w_0()
  .min_h_0() .p_2() .px_3() .overflow_hidden()`.
* Look: `.bg(hsla) .text_color(..) .border_1() .border_b_1() .border_color(..)
  .rounded_md() .text_sm() .text_xs() .font_weight(FontWeight::SEMIBOLD)
  .font_family("..") .cursor_pointer() .truncate() .line_clamp(n)
  .hover(|s| s.bg(..))`.
* Colours: `hsla(h, s, l, a)` (all 0..1), `rgb(0xRRGGBB)`.
* Conditionals: `.when(cond, |el| ..)`, `.children(iter)`.
* An element needs `.id(..)` before stateful handlers (`.on_click`,
  `.overflow_y_scroll()`, `.tooltip`). Ids: `&'static str`, `usize`,
  `("name", ix)`.
* Mouse: `.on_click(cx.listener(|this, ev: &ClickEvent, window, cx| ..))`,
  `.on_mouse_down(MouseButton::Left, ..)`, `.on_mouse_down_out(..)` (click
  outside, for dismissing overlays), `.on_hover(..)`.
* Scrolling a normal container: `.id("x").overflow_y_scroll()` (+
  `.track_scroll(&ScrollHandle)`).
* Overlays: `deferred(anchored().child(..))` paints above everything
  (`examples/popover.rs`); `.occlude()` stops mouse events reaching what is
  underneath.
* Rich text: `StyledText::new(text).with_highlights([(range, HighlightStyle)])`
  or `.with_runs(Vec<TextRun>)`; clickable ranges with
  `InteractiveText::new(id, styled).on_click(ranges, |range_ix, window, cx| ..)`.
* **Edition 2024 gotcha:** a helper `fn row(&self, cx: &mut Context<Self>) -> impl IntoElement`
  captures the borrow of `self`/`cx`; you cannot collect several of them or
  return them from a list closure. Return `AnyElement` (`.into_any_element()`)
  or a concrete type (`Stateful<Div>`) from such helpers.

**Virtualised lists**

```rust
uniform_list("thread-rows", self.rows.len(),
    cx.processor(|this, range: Range<usize>, window, cx| {
        range.map(|ix| this.render_row(ix, cx)).collect::<Vec<AnyElement>>()
    }))
    .track_scroll(&self.scroll_handle)     // UniformListScrollHandle::new()
    .flex_1()
// self.scroll_handle.scroll_to_item(ix, ScrollStrategy::Nearest | Top | Center | Bottom)
```

All rows must have the same height (the list measures one item). It must sit
in a container with a definite height (`flex_1` inside a `flex_col` with
`min_h_0`, or `h_full`). For variable-height content (reader messages) use
`list(ListState, |ix, window, cx| -> AnyElement)` with
`ListState::new(count, ListAlignment::Top, px(overdraw))`, `state.splice(..)`,
`state.scroll_to_reveal_item(ix)`.

**Actions and key bindings**

```rust
actions!(rumomail, [Archive, Trash]);                        // unit actions `rumomail::Archive`
#[derive(Clone, PartialEq, Action)] #[action(namespace = rumomail, no_json)]
pub struct SwitchAccount { pub index: usize }              // data-carrying, Rust-only

cx.bind_keys([KeyBinding::new("g i", GoToInbox, Some("MailNav"))]);   // sequences are space-separated
div().key_context("MailNav ThreadList")                    // several identifiers allowed
     .track_focus(&self.focus_handle)                      // handlers only fire on the focus path
     .on_action(cx.listener(Self::archive))                // fn archive(&mut self, _: &Archive, window, cx)
```

* Context predicates: `"A"`, `"A || B"`, `"A && !B"`, `"Parent > Child"`.
* Bubble handlers (`.on_action`) stop propagation by default; call
  `cx.propagate()` to let a parent also see it. `.capture_action` runs
  top-down first.
* Deepest context wins; later bindings win ties. A keystroke that could start
  a sequence (`g`) waits briefly for the next key.
* Printable shifted keys: bind the produced character (`"#"`, `"?"`, `"!"`);
  bind letters with shift as `"shift-u"`.
* Dispatch from code: `window.dispatch_action(Box::new(Archive), cx)` or
  `focus_handle.dispatch_action(&Archive, window, cx)`.
* A bound keystroke does not reach the text input. That is why every
  single-letter binding is scoped to `MailNav` (test:
  `single_letter_shortcuts_are_never_global`).

**Focus**

* `let handle = cx.focus_handle();` stored in the view; attach with
  `.track_focus(&handle)`; `impl Focusable for View`.
* Move: `window.focus(&handle, cx)`; `handle.is_focused(window)`,
  `handle.contains_focused(window, cx)`; `window.focus_next(cx)` /
  `focus_prev(cx)` with `.tab_stop(true).tab_index(n)`; `window.blur(cx)`.
* Observe: `cx.on_focus(&handle, window, ..)`, `cx.on_blur(..)`,
  `cx.on_focus_out(..)` (return `Subscription`s).
* When an overlay closes, restore focus to the pane that had it.

**Text input**

GPUI has no ready-made text field. The approach (from `examples/input.rs`):
a view holding `content`, `selected_range`, `marked_range` (IME), a
`FocusHandle`; `impl EntityInputHandler for TextInput` (text_for_range,
selected_text_range, replace_text_in_range, replace_and_mark_text_in_range,
bounds_for_range, ...); a custom `Element` that shapes the line
(`window.text_system().shape_line`), paints selection/cursor and calls
`window.handle_input(&focus_handle, ElementInputHandler::new(bounds, entity), cx)`
in `paint`; editing keys are actions bound under `Some("TextInput")`
(backspace, delete, left/right, shift-select, cmd-a/c/x/v, home/end).
Clipboard: `cx.write_to_clipboard(ClipboardItem::new_string(s))`,
`cx.read_from_clipboard().and_then(|i| i.text())`. Use
`unicode-segmentation` for grapheme boundaries. `examples/view_example/` has a
multi-line text area to adapt for the composer body. One shared
implementation lives in `ui/text_input.rs` (single-line and multi-line).

**Async** (see §2)

* `cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| { .. }) -> Task<R>`
  from `Context<T>`; from `App` the closure gets only `cx`.
  `cx.spawn_in(window, async move |this, cx| ..)` gives an `AsyncWindowContext`.
* `cx.background_spawn(async move { blocking_or_cpu_work() }) -> Task<R>`
  (needs `AppContext` in scope; works on `App`, `Context`, `AsyncApp`).
* Tasks run immediately; dropping a `Task` cancels it; `.detach()` lets it
  run; `Task<Result<..>>::detach_and_log_err(cx)`.
* Timers: `cx.background_executor().timer(Duration).await` (debounce).
  Never `std::thread::sleep` on the UI thread.

**Platform helpers**: `cx.open_url(url)` (system browser),
`cx.prompt_for_paths(PathPromptOptions { .. })` (attachments),
`cx.reveal_path(path)`, `cx.open_with_system(path)`, `window.prompt(..)`
(native alert), `cx.window_appearance()` (light/dark),
`window.set_window_title(..)`, `window.viewport_size()`.

**Tests** (`gpui` dev-dependency with feature `test-support`)

```rust
#[gpui::test]
fn it_works(cx: &mut TestAppContext) {
    cx.update(|cx| app::init(&LaunchOptions::default(), cx));   // theme + keymap
    let (view, cx) = cx.add_window_view(Shell::new);            // -> (Entity<V>, &mut VisualTestContext)
    cx.run_until_parked();                                       // run spawned + background tasks
    cx.simulate_keystrokes("j j enter");                         // also "cmd-k", "g i", "shift-3->#"
    cx.simulate_input("hello");                                  // types into the focused input handler
    view.read_with(cx, |view, cx| assert!(..));
    cx.update(|window, cx| ..);                                  // window access
}
```

The test executor is deterministic and single-threaded: background tasks only
run inside `run_until_parked()`/awaits. Awaiting real threads or I/O panics
with "Parking forbidden" unless `cx.executor().allow_parking()` is called;
prefer in-memory fakes of `MailStore`/`MailService`/`AiEngine` for view tests.

---

## 8. rumomail-app module ownership

Each file has one owner. Do not edit files you do not own; if you need a
change in someone else's file, keep it minimal and report it. New shared
widgets go in `ui/components/`. Panes communicate through **actions**
(`keymap.rs`), **events** (`cx.emit` to the shell) and the shared
`AppState` global; they do not reach into each other's fields.

| Area | Files (under `crates/rumomail-app/src/`) | Notes |
|---|---|---|
| Shell, theme, components | `main.rs`, `lib.rs`, `app.rs`, `theme.rs`, `state.rs` (new: `AppState` global holding `Arc<dyn MailService>`, `Arc<dyn MailStore>`, `Arc<dyn AiEngine>`, accounts, current `ThreadQuery`), `ui/mod.rs`, `ui/shell.rs`, `ui/components/*` (button, icon, avatar, badge, toast/undo bar, modal frame, list-row primitives, scrollbar), `ui/text_input.rs` | Owns layout, pane focus routing, overlay stack, service-event pump |
| Keymap | `keymap.rs`, `ui/help.rs` (`?` overlay) | Adding an action or default binding goes through this owner |
| Thread list | `ui/thread_list.rs` (+ `ui/thread_list/*`) | Virtualised list, paging cache, selection (`x`), thread actions, undo |
| Reader | `ui/reader.rs` (+ `ui/reader/*`) | Conversation view, `RenderedBody` painting, links, attachments, `n`/`p` |
| Composer | `ui/composer.rs` (+ `ui/composer/*`) | New/reply/forward, recipients autocomplete, drafts autosave, send/undo-send |
| Accounts, settings, onboarding | `ui/sidebar.rs`, `ui/settings.rs`, `ui/onboarding.rs`, `ui/accounts.rs` | Sidebar (accounts + labels + counts), OAuth client settings, add/remove account, first-run and demo entry |
| Command palette | `ui/command_palette.rs` | `cmd-k`; lists `keymap::default_shortcuts()` + dynamic commands (go to label, switch account) |
| Search | `ui/search.rs` | `/`; query box, operators help, local results + "search on server" |
| AI panel | `ui/ai_panel.rs` (+ `ui/ai/*`) | `cmd-j`; summarize, draft reply, ask, triage, rewrite, NL search; streams `AiEvent`s |

**(A-I) Ownership additions.** Same owners, new responsibilities:

| Owner | Adds |
|---|---|
| Accounts, settings, onboarding (`ui/sidebar.rs`, `ui/settings.rs`, `ui/accounts.rs`, `ui/onboarding.rs`; new files `ui/settings/*`, `ui/labels.rs`, `ui/shared_labels.rs`, `ui/mcp.rs` belong here) | **A** alias + colour editor in accounts settings and on the add-account screen (`Account::normalize_alias`, `color::ACCOUNT_COLORS` + free hex), account colour/alias in the sidebar and account switcher. **B/C** label manager: nested tree (collapsible, state persisted in `settings`), create / rename / nest / delete, show/hide, colour picker with "only in RumoMail" vs "also in Gmail" (`ColorTarget`), per-label notification rule; sidebar label tree with colours and unread counts. **D** shared-label manager: create, promote, link/unlink accounts, rename/recolour, reorder, delete, merge suggestions (`shared_label_suggestions`); "Shared labels" sidebar section. **E** MCP settings (on/off, port, read-only, per-action policy, expose-codes switch, token show/copy/regenerate, client config snippets, server status), audit trail view, and the confirmation modal fed by `ConfirmationBroker` events. **F-H** settings for notifications (master, quiet hours, badge, preview, per-account rule), one-time codes (`OtpConfig`), notch (`NotchConfig`), and the permission state/"open System Settings" hint. |
| Thread list / Reader | account colour marker (thin bar) + alias on rows in unified and shared-label views; coloured label chips (`Label::effective_color`, shared label colour wins in merged views; nested labels show the leaf with the full path as tooltip); merged lists for `MailboxView::SharedLabel`; `l`/`v` pickers list shared labels first and apply them with `MailAction::ModifySharedLabels`. |
| Composer | From picker shows alias + colour; handles `DeepLink::Compose` pre-fill (never auto-sends). |
| Command palette / Search / Help | actions: go to label (`g l`), manage labels, manage shared labels, new label, new shared label, edit account tag, MCP settings, copy MCP token/config, notification settings, copy last one-time code; account colour/alias in account entries; `label:` completion offering per-account and shared labels; help overlay lists the new keys. |
| Shell / state / integrator (`app.rs`, `state.rs`, new `integration/*`) | `AppState` gains shared labels, `Arc<dyn McpHost>` impl, MCP server handle, platform handles; the sync-event → one-time-code → clipboard/notch/notification pipeline; notification responses and `rumomail://` links → navigation/outbox; widget snapshot writes; Dock badge; `--mcp` flag; `scripts/bundle.sh`. |

What exists today: `app.rs`, `keymap.rs`, `theme.rs`, `ui/shell.rs` (sidebar
and reader are inline placeholders), `ui/thread_list.rs` (placeholder rows,
real virtualisation and navigation). Owners replace the placeholders; the
shell tests in `tests/shell.rs` should be adapted, not deleted.

Key contexts (set by the owning pane; full table in `keymap.rs`): `RumoMail`
(root), `MailNav` (sidebar/list/reader: single-letter shortcuts live),
`Sidebar`, `ThreadList`, `Reader`, `Composer`, `TextInput`, `Modal`, `AiPanel`.
Overlays are siblings of the pane row, never children of a `MailNav` element.

---

## 9. Default keymap

Source of truth: `keymap::default_shortcuts()` (also feeds the help overlay
and command palette). Gmail/Superhuman style.

| Keys | Action | Context |
|---|---|---|
| `j` / `↓`, `k` / `↑` | next / previous | MailNav (also `↑↓` in Modal) |
| `enter` / `o` | open | MailNav |
| `u` | back to list | MailNav |
| `g g`, `shift-g` (`home`, `end`) | top / bottom | MailNav |
| `space`, `shift-space` (`pagedown`, `pageup`) | page down / up | MailNav |
| `n`, `p` | next / previous message | Reader |
| `tab`, `shift-tab` | next / previous pane | MailNav |
| `g i`, `g s`, `g d`, `g t`, `g a` | Inbox, Starred, Drafts, Sent, All Mail | MailNav |
| `/` | search | MailNav |
| `e` | archive | ThreadList, Reader |
| `#` | trash | ThreadList, Reader |
| `!` | report spam | ThreadList, Reader |
| `s` | star / unstar | ThreadList, Reader |
| `shift-u`, `shift-i` | mark unread / read | ThreadList, Reader |
| `l` | label… | ThreadList, Reader |
| `v` | move to… | ThreadList, Reader |
| `x`, `cmd-a` | select thread / select all | ThreadList |
| `z`, `cmd-z` | undo | MailNav / anywhere |
| `c`, `cmd-n` | compose | MailNav / anywhere |
| `r`, `a`, `f` | reply, reply all, forward | ThreadList, Reader |
| `cmd-enter` | send | Composer |
| `cmd-shift-backspace` | discard draft | Composer |
| `cmd-shift-a`, `cmd-shift-c` | attach file, show Cc/Bcc | Composer |
| `cmd-k` | command palette | anywhere |
| `cmd-j` | AI panel | anywhere |
| `cmd-shift-s`, `cmd-shift-r`, `cmd-shift-k` | AI: summarize, draft reply, search | anywhere |
| `cmd-1` (alias `cmd-0`), `cmd-2` … `cmd-9` | all accounts / switch to account 1 … 8 (sidebar order) | anywhere |
| `cmd-r` | sync now | anywhere |
| `cmd-,` | settings | anywhere |
| `escape` | close overlay / back / clear selection | anywhere |
| `enter` | confirm | Modal |
| `?` | keyboard shortcuts | MailNav |
| `cmd-q` | quit | anywhere |

**(A-I) Additions** (the keymap owner adds the actions and bindings; all are
also palette entries):

| Keys | Action | Context |
|---|---|---|
| `g l` | go to label… (picker: per-account labels as a tree + shared labels) | MailNav |
| `l`, `v` | unchanged keys; pickers now list shared labels first, then the account's label tree; typing a new name offers "Create label" | ThreadList, Reader |
| `→` / `←` | expand / collapse a nested label (on a leaf, `←` jumps to the parent) | Sidebar |
| `cmd-shift-l` | manage labels (Settings > Labels) | anywhere |
| `cmd-shift-n` | new label… | anywhere |
| `cmd-enter` / `escape` | approve / deny an MCP confirmation. Plain `enter` deliberately does **not** approve | Modal (MCP confirmation) |
| `cmd-shift-v` | copy the most recent one-time code again (only while it is still fresh) | anywhere |
| (palette only) | manage shared labels, new shared label, edit account tag, MCP settings, copy MCP token, copy MCP client config, notification settings, toggle quiet hours | anywhere |

**(R3) Additions.** Defaults only; every binding can be changed by the user
(section 18, "Shortcut customisation"), and the help overlay and palette show
the *effective* keys.

| Keys | Action | Context |
|---|---|---|
| `h` | snooze… (presets + custom time) | ThreadList, Reader |
| `shift-h` | unsnooze | ThreadList, Reader |
| `m` | mute / unmute thread | ThreadList, Reader |
| `=` | toggle important (`ToggleImportant` had no key) | ThreadList, Reader |
| `g z` | go to Snoozed | MailNav |
| `g o` | go to Outbox (failed and waiting changes, scheduled sends) | MailNav |
| `g c` | go to Contacts | MailNav |
| `shift-r` | reply inline in the reader (the reply editor opens under the message) | Reader |
| `cmd-p` | print / save as PDF | Reader, ThreadList |
| `cmd-b`, `cmd-i`, `cmd-u` | bold, italic, underline | Composer |
| `cmd-shift-x` | strikethrough | Composer |
| `cmd-shift-7`, `cmd-shift-8` | numbered list, bulleted list | Composer |
| `cmd-shift-9` | quote | Composer |
| `cmd-e` | inline code | Composer |
| `cmd-shift-u` | insert / edit link (`cmd-k` stays the palette) | Composer |
| `cmd-shift-enter` | send later… | Composer |
| (palette only) | unsubscribe, block sender, filters, vacation responder, keyboard shortcuts, how much mail to keep, pause/resume backfill, retry all failed, add account | anywhere |

---

## 10. Testing and demo mode

* **No real Google account is used anywhere.** Everything automated runs
  against the mock Gmail + OAuth server in `rumomail-gmail` (feature `mock`),
  an in-process `tiny_http` server on `127.0.0.1:<random port>` that
  implements the endpoints the client uses (profile, labels, threads, messages,
  history, modify/batchModify, trash/untrash, drafts, send, attachments, token
  and authorize endpoints), keeps a history log so incremental sync is real,
  and can inject faults (401, 429 with `Retry-After`, 404 history, 5xx,
  dropped connections).
* **Demo mode**: `rumomail --demo` starts the mock server in-process, points the
  config at it, uses `Paths::demo()` (a separate `demo/` data dir) and a
  `FileTokenStore`, and seeds two or more accounts with realistic mail. It
  exercises the real OAuth, sync, store and UI code paths.
* Unit tests live next to the code; cross-crate flows (sync against the mock
  into a real `SqliteStore`) are integration tests in `rumomail-gmail/tests/`.
  UI behaviour is tested with `#[gpui::test]` (§7).
* Tests are real: no stubbed assertions, no `#[ignore]` to hide failures. If
  something cannot be made to work, say so in the report.
* `cargo build --workspace` and `cargo test --workspace` must stay green.
* **(R3) Mock IMAP + SMTP servers** in `rumomail-imap` (feature `mock`):
  in-process, TLS with a throw-away CA, faithful enough to drive the real
  client code (section 17, "Testing"). `rumomail --demo` connects **at least
  one account through the IMAP path** next to the Gmail API ones. There is
  no local IMAP server on this machine (no dovecot); nothing may be
  installed for the purpose.
* **(R3) Every test run must end.** A `cargo test` you start finishes or is
  killed by you; no test may wait without a deadline (T1: a `thread_list`
  scrolling test was once found hung for hours; its owner finds the cause).
* **(A-I)** Required coverage for the later requirements:
  * store: tags, label prefs surviving label sync, label mutations and
    `rebind_label` (including outbox rewriting), shared-label CRUD/links/merged
    lists/counts/search, audit trail;
  * gmail: label CRUD + colours against the mock (palette rejection, offline
    create-then-apply replayed in order, 409 on create), `NewMail` semantics;
  * mcp: protocol-level tests with a real MCP client (`rmcp`) over Streamable
    HTTP **and** through the `rumomail-mcp` stdio bridge against the mock Gmail
    stack: `initialize`, `tools/list`, every tool, wrong/missing token,
    foreign `Origin`, read-only mode, deny policy, the confirmation flow
    (approve, deny, timeout → pending → retry, approval not reusable for
    different arguments), rate limit, audit entries, code withholding;
  * platform: table-driven one-time-code corpus (positives in several
    languages and formats; negatives: years, prices, phone, order, tracking,
    invoice numbers, dates), notch geometry, snapshot building;
  * end to end (app, recording fakes of the platform traits): the mock server
    injects a 2FA mail → `NewMail` → code detected → clipboard fake holds the
    code (concealed) → `PlatformEvent::{CodeDetected, CodeCopied, NotchShown,
    CodeNotificationPosted}` observed; and the negative: the same mail present
    during initial sync triggers nothing;
  * leakage checks: the code does not appear in logs, MCP results (default
    settings), the Roder prompt, the widget snapshot or the audit trail.

---

## 11. Build notes

* Toolchain pinned by `rust-toolchain.toml` (1.100.0, matching GPUI).
* **Metal shaders.** GPUI normally compiles its shaders at build time with
  `xcrun metal`. On this machine Xcode 27.3 reports the "Metal Toolchain"
  component as *uninstalled* (`xcodebuild -showComponent MetalToolchain`), so
  that step fails. `rumomail-app` therefore enables `gpui_platform/runtime_shaders`
  through its default feature `runtime-shaders` (shaders are compiled by Metal
  when the renderer starts). After `xcodebuild -downloadComponent MetalToolchain`
  you can build with `--no-default-features` to embed a precompiled metallib.
* `[profile.dev.package.libsqlite3-sys] opt-level = 3`: SQLite is always
  optimised, otherwise store tests and the demo are misleadingly slow.
* `[workspace.lints.cargo] unused_dependencies = "allow"`: crate manifests
  pre-declare the dependencies each crate is expected to need so parallel work
  does not collide in `Cargo.toml`/`Cargo.lock`. Prefer the already-declared
  crates; if you must add one, add it to `[workspace.dependencies]` and your
  crate only.
* Pre-declared stack: `rusqlite` (bundled; FTS5 verified by a test), `ureq` 3
  (blocking, rustls), `tiny_http`, `mail-parser`, `mail-builder`, `scraper`
  (HTML → DOM for sanitising), `security-framework` (Keychain), `serde`,
  `serde_json`, `toml`, `base64`, `sha2`, `rand`, `uuid`, `url`,
  `percent-encoding`, `chrono`, `async-channel`, `parking_lot`, `tracing`,
  `tempfile`, `criterion`. Several are newer major versions than you may
  remember (`rand` 0.10, `sha2` 0.11, `base64` 0.23, `ureq` 3, `rusqlite`
  0.44): check the docs in `~/.cargo/registry/src` before using them.
* **(R3)** `rumomail-imap` adds no IMAP/SMTP client crate (the protocol layer
  is ours; reasons in its `lib.rs`). TLS is `rustls` 0.23 with
  `rustls-pki-types` and `webpki-roots`, the exact versions `ureq` already
  resolves to (default crypto provider aws-lc-rs). `rcgen` 0.14 (feature
  `aws_lc_rs`, no ring) creates the mock servers' CA and certificate and is
  only compiled with the `mock` feature. `serde_json` is now a normal
  dependency of `rumomail-core`.
* Logging: `tracing`; level via `RUMOMAIL_LOG` (default `info`), to stderr.
* Concurrent cargo invocations wait on the build lock. Wait; do not kill.

---

## 12. Roder notes (for the AI crate)

* Binary: the release pinned in `scripts/roder/fetch-roder.sh`, which
  `scripts/bundle.sh` puts at `RumoMail.app/Contents/Helpers/roder`.
  `rumomail_ai::find_roder` resolves configured path → the bundle's →
  `~/.local/bin/roder` → `$PATH`. The Canvas sandbox denies the whole bundle
  except that file.
* `roder exec [OPTIONS] [PROMPT]`: `--json` (JSONL events on stdout),
  `--model <BACKEND/PROVIDER/ID>`, `--ephemeral`, `--skip-git-repo-check`,
  `--mode <MODE>` (policy mode), `--profile`, `--output-last-message <FILE>`,
  `-` (prompt from stdin). Default stdout is the final assistant message;
  diagnostics go to stderr. `roder app-server --listen stdio://` speaks
  JSON-RPC.
* **Observed on this machine:** every invocation prints
  `warning: bypass policy mode is active; tool approvals are auto-approved`,
  i.e. the user's Roder configuration defaults to bypass mode. The engine must
  therefore explicitly select a non-bypass policy mode (and/or isolate
  Roder's config/home for the child process) and verify, in a test, that a
  prompt asking for a shell command or file write does not result in one.
  Do not rely on defaults.
* The exact JSONL event schema and app-server protocol were not explored in
  the foundation step; learn them by running `roder exec --json` locally.

---

## 13. Account tags, labels and label colours (A, B, C)

### Account tags (A)

Every account has a **tag**: an alias and a colour, both local (SQLite).

* `Account::alias: Option<String>`; `Account::tag()` (alias, else the local
  part of the address) is what goes wherever space is tight; `Account::label()`
  (alias, else the full address) where there is room. Clean user input with
  `Account::normalize_alias` (trim, no control characters, max 24 chars).
* `Account::color: Option<String>` (`#rrggbb`); `Account::tag_color()` falls
  back to `color::ACCOUNT_COLORS[color_index]`. The picker offers that
  palette plus a free hex field (`color::normalize_hex`).
* The colour identifies the account **everywhere**: sidebar account rows, a
  thin (3 px) marker at the leading edge of each row in unified and
  shared-label views, the composer's From picker, the account switcher, the
  palette, notification subtitles (alias), the notch popup and the widget.
  Use the `Theme` only for neutral colours; never derive an account colour
  from `color_index` directly in a view.
* Editing: accounts settings, and the add-account screen (alias and colour
  fields applied with `MailService::update_account` when `AccountAdded`
  arrives). `update_account` emits `AccountsChanged`.

### Labels (C)

* System and user labels are synced (`labels.list`) with name, visibility and
  Gmail colour. Counts are computed locally.
* **Hierarchy is a naming convention** (`a/b/c`). All tree logic is in
  `rumomail_core::labels`: `build_label_tree` (implicit parents get a node with
  `label: None`; `subtree_unread` for collapsed nodes; `flatten` with an
  expanded-predicate for the virtualised sidebar), `label_leaf/parent/depth`,
  `validate_label_name`, `rename_plan` (rename/nest/un-nest moves the whole
  subtree; clash and cycle checks). Collapsed state is UI state persisted in
  `settings` (`ui.labels.collapsed.<account>` = JSON list of names).
* **CRUD** goes through `MailService` and the outbox (section 4):
  `create_label`, `update_label` (name/visibility/Gmail colour of one label),
  `rename_label` (subtree), `delete_label`, show/hide via
  `LabelSpec::show_in_sidebar`. A created label is usable immediately (it has
  a `local:` id; `LabelIdAssigned` tells views when to switch ids).
* **Apply/remove** (`l`): `MailAction::ModifyLabels`; **move** (`v`):
  `MailAction::Move { from: current view's label, to }`. Both pickers show the
  account's label tree with type-to-filter over full paths and a "Create
  label …" row; with threads from several accounts selected, only shared
  labels and system labels are offered.
* Unread counts: `Label::threads_unread` per label; tree nodes show
  `subtree_unread` when collapsed.

### Label colours (B)

* `Label::color` is **Gmail's** colour, synced. `Label::local.color_override`
  is the user's local override. Views always call `Label::effective_color()`
  (override, else Gmail's, else the theme's neutral chip).
* `MailService::set_label_color(account, id, color, ColorTarget)`:
  `Local` stores the override (any hex; also allowed on system labels);
  `Gmail` queues `UpdateLabel` with the colour, clears the override, and is
  refused with a user-presentable `Error::Invalid` when the colour is not in
  Gmail's palette (the picker shows the palette swatches for this target).
* `LabelColor::from_background` picks a readable text colour
  (`color::contrast_text`).
* Chips in the thread list/reader and sidebar entries use the effective
  colour; in a merged shared-label view the shared label's colour wins.

---

## 14. Shared labels (D)

Module `rumomail_core::shared` (rules in its module docs, logic tested there).

**Model.** A `SharedLabel { id, name, color, position, show_in_sidebar, links,
threads_total, threads_unread }` is app-level metadata; each
`SharedLabelLink { account_id, label_id }` points at an ordinary Gmail user
label. One link per account per shared label; a Gmail label belongs to at most
one shared label. Gmail knows nothing about shared labels, so mail stays
correctly labelled in every other client.

**Linking is by name** (case-insensitive). Linking an account with no label
of that name creates it there through the outbox; the link stores the
`local:` id until `rebind_label`.

| Operation | Service method | Notes |
|---|---|---|
| create | `create_shared_label(spec, accounts)` | find-or-create the label per account |
| promote | `promote_label_to_shared(account, label, also_link)` | keeps name and effective colour |
| link / unlink | `link_shared_label(id, account, Option<label>)`, `unlink_shared_label` | unlink leaves the Gmail label and its threads alone |
| rename / recolour | `update_shared_label(id, spec, push_color_to_gmail)` | rename renames linked labels (skipping clashes); colour is local unless pushed and in Gmail's palette |
| reorder | `reorder_shared_labels` | |
| delete | `delete_shared_label(id, delete_gmail_labels)` | default keeps the Gmail labels |
| merge offers | `shared_label_suggestions()`, `accept_shared_label_suggestion` | `shared::suggest_shared_labels`: same-named unlinked labels in ≥ 2 accounts, or an unlinked label named like an existing shared label |
| apply to threads | `apply(MailAction::ModifySharedLabels { threads, add, remove })` | per thread's account via `shared::resolve_shared_delta`; an unlinked account is linked first ("created on first use"); undo = per-account `ModifyLabels` |
| list | `MailboxView::SharedLabel(id)` | union of the linked labels' threads within the scope |
| search | `label:<name>` | resolved per account and against shared names; spans accounts in unified scope |

All of these emit `ServiceEvent::SharedLabelsChanged` and are local +
outbox only. Housekeeping: deleting a linked Gmail label (here or seen by a
label sync) and removing an account drop the affected links.

**UI.** The sidebar has a "Shared labels" section above the per-account label
trees (colour dot, name, summed unread). Selecting one sets
`MailboxView::SharedLabel` with `AccountScope::All` (or the current account,
where it lists just that account's linked label). Rows show the account
colour marker. A shared view survives an account-scope switch.

---

## 15. MCP server (E)

Crate `rumomail-mcp`; contracts in `rumomail_core::mcp`. The app owns one server
instance for its lifetime and starts/stops it as the setting changes.

**Why it is safe to embed.** Tools run on the server's own worker threads and
call the same blocking `MailService`/`MailStore` methods the UI calls from
`background_spawn`; nothing touches the UI thread. Changes reach the UI as
ordinary `ServiceEvent`s, so an agent's actions appear live.

### Transport

* **Streamable HTTP** at `http://127.0.0.1:<port>/mcp` (default port 47800,
  `[mcp] port`, `RUMOMAIL_MCP_PORT`). Bound to `127.0.0.1` only; there is no
  setting to bind anything else. `POST` carries JSON-RPC and is answered with
  `application/json`; `GET` (server-initiated stream) may answer 405; session
  ids (`Mcp-Session-Id`) and the protocol-version header follow the current
  MCP specification, which the implementer must read rather than recall.
* **stdio bridge**: the `rumomail-mcp` binary proxies newline-delimited
  JSON-RPC on stdin/stdout to the HTTP endpoint (`RUMOMAIL_MCP_URL`,
  `RUMOMAIL_MCP_TOKEN`). It contains no mail logic and exits with a clear error
  if the app is not running or MCP is off.
* Implementation: blocking `tiny_http` + hand-written JSON-RPC (no tokio in
  the app; see the SDK note in `rumomail-mcp/src/lib.rs`). `rmcp` is the test
  client.

### Authentication and request checks (in this order, before the body is read)

1. Peer address must be loopback (`origin::is_loopback_peer`).
2. `Host` must be a loopback name (`origin::host_allowed`) and `Origin`, if
   present, a loopback origin or one of `allowed_origins`
   (`origin::origin_allowed`): DNS-rebinding and drive-by web page defence.
3. `Authorization: Bearer <token>` compared in constant time
   (`token::tokens_match`). The token is generated on first run
   (`token::load_or_create_token`), stored in the Keychain via `SecretStore`
   (`mcp-bearer-token`, service `com.rumomail.app`; Romail 0.2.x items under `sh.roder.romail` are read once and copied, `rumomail_core::keychain`), shown / copied /
   regenerated in Settings together with ready-to-paste client snippets (HTTP
   URL + header, and the stdio bridge command with env).
4. Body size cap, JSON-RPC validation, per-session rate limit
   (`rate_limit_per_minute`, token bucket; exceeding it is a tool error and an
   audit entry, not a dropped connection).

Failures 1-3 are answered with 403/401 and no detail, and audited
(`ForbiddenOrigin` / `Unauthorized`) without the presented token.

### Tools

Names and access classes are `rumomail_core::mcp::tools::ALL` (single source
for `tools/list`, the permission check and the settings screen). Every tool
has a typed JSON Schema, takes `account` as an e-mail address or id where
relevant, paginates with `limit` (bounded) + opaque `cursor`, and returns
compact JSON (no HTML, bodies as sanitised plain text from `render_body`,
truncated with an explicit `truncated: true`).

| Access | Tools |
|---|---|
| Read | `list_accounts`, `list_labels` (incl. shared labels), `search_threads`, `list_threads`, `get_thread`, `get_message`, `get_attachment` (metadata; content only up to `max_attachment_bytes`, text types as text, others base64), `sync_now` |
| Write | `create_draft`, `update_draft`, `modify_labels` (label ids/names **and shared labels**), `archive`, `mark_read`, `mark_unread`, `star`, `create_label`, `set_label_color` |
| Guarded: Send | `send_draft`, `send_message`, `reply` |
| Guarded: Trash | `trash` |
| Guarded: DeleteLabel | `delete_label` |

Resources (optional, read-only): `rumomail://thread/<account>/<id>` and message
resources mirroring `get_thread`/`get_message`.

Writes go **only** through `MailService` (`apply`, `save_draft`,
`send_draft`, label methods), so the outbox, undo-send window, events and
optimistic UI behave exactly as for a user action. Sends keep the undo
window: the user can still cancel a send an agent queued.

### Permissions

`McpConfig` (`[mcp]`): `enabled` (default **false**; `--mcp` enables it for
one run without saving), `read_only`, and a policy per guarded action
(`send`, `trash`, `delete_label`: `allow` / `ask` / `deny`, default **ask**).
For every `tools/call` the server re-reads the config and evaluates
`McpConfig::verdict(tools::access(name))`:

* `Deny(ServerDisabled | ReadOnly | Policy(..))` → tool error with
  `DenyReason::message()`, audited.
* `Allow` → run.
* `Ask(action)` → confirmation flow.

### Confirmation flow ("ask in app")

`rumomail_core::mcp::ConfirmationBroker` (implemented and tested in core) is
shared by the server and the UI via `McpHost::confirmations()`.

1. The server validates the arguments fully, resolves what would happen
   (recipients, subject, **full outgoing body**, thread subjects, label
   name), and builds `NewConfirmation` **from those real values**, with a
   `fingerprint` = SHA-256 over the tool name and canonical arguments.
2. `broker.request(random_id, …)` publishes
   `McpEvent::ConfirmationRequested`; the app shows a modal (and bounces the
   Dock icon / posts a notification if it is not frontmost) with the client's
   claimed name, the action and the details. `cmd-enter` approves, `escape`
   denies; plain `enter` does nothing.
3. The tool call blocks in `broker.wait(id, confirmation_wait_secs)`.
   * Approved → `broker.consume(id, fingerprint)` → run → result.
   * Denied / expired → tool error (`ConfirmationDenied`).
   * Still pending at the timeout → a **pending** result:
     `{"status":"pending_confirmation","confirmation_id":…,"expires_at":…}`.
     The client calls the same tool again with the same arguments plus
     `confirmation_id`; the server consumes the approval (or waits again).
4. An approval is single-use, bound to the fingerprint (a different call
   cannot reuse it), expires after `confirmation_ttl_secs`, and all pending
   requests are denied when the server stops (`deny_all`).

### Untrusted content, codes, audit

* Any result containing e-mail text (subjects, snippets, bodies, attachment
  text, sender names) includes `UNTRUSTED_CONTENT_NOTICE` and keeps the
  e-mail text in clearly separated fields/blocks.
* One-time codes: unless `expose_one_time_codes`, each message's text is run
  through `McpHost::code_scanner()` and a detected code is replaced with
  `otp::REDACTED_CODE` in subject, snippet and body.
* OAuth tokens are unreachable: the server only has `Arc<dyn McpHost>`.
* Audit: every tool call and every rejected request becomes a
  `McpAuditEntry` (time, tool, claimed client, account, outcome, short
  summary without message content, duration) via `McpHost::audit` →
  `MailStore::append_mcp_audit`, pruned to `audit_retention`, viewable in
  Settings > MCP > Activity (`list_mcp_audit`, newest first, keyset paging).

---

## 16. macOS integration (F, G, H, I)

Crate `rumomail-platform` (+ `apple/RumoMailWidget`); contracts in
`rumomail_core::{notify, otp, platform, deeplink}`. The traits (`Notifier`,
`Clipboard`, `NotchPresenter`, `WidgetWriter`, `OneTimeCodeScanner`,
`SecretStore`) are implemented there, with recording fakes for tests. The
**pipeline** that connects them lives in `rumomail-app` (`integration/*`,
integrator-owned) and runs on a background task subscribed to
`ServiceEvent`s; AppKit calls hop to the main thread inside the platform
crate.

### Pipeline for `ServiceEvent::NewMail { account_id, message_ids }`

For each message (store read; body via `load_thread` only if needed):

1. **One-time code?** If `otp.enabled`: `scanner.detect(OtpInput { … })`
   (subject, plain, HTML-derived text, snippet, sender). If a code is found
   and `OtpConfig::should_act(code, arrived_live = true, message.date, now)`:
   1. `PlatformEvent::CodeDetected` (carries no code);
   2. if `auto_copy`: `Clipboard::copy_concealed(code)` → `CodeCopied`;
      schedule `clear_if_unchanged(token)` after `auto_clear_secs` →
      `ClipboardAutoClear`;
   3. if `notch.enabled`: `NotchPresenter::show(NotchRequest { OneTimeCode })`
      → `NotchShown`. Click on the code copies again, click elsewhere opens
      the message (`NotchInteracted`);
   4. if `otp.notify`: `Notifier::post_code` (code text only when
      `show_code_in_notification`) → `CodeNotificationPosted`. Codes ignore
      quiet hours for the notch, not for the OS notification;
   5. `post_action`: `MarkRead` / `Archive` through `MailService::apply`.
   A message handled as a code does **not** also get a new-mail notification.
2. **Notification?** `notify::should_notify(config, account.notify,
   label overrides, message labels, local minute)`: if yes build a
   `MailNotification` (title = sender, subtitle = account alias, body =
   subject + snippet when previews are on; `group_identifier` =
   account/thread) and `Notifier::post_mail` → `MailNotificationPosted`;
   optionally the notch (`notch_for_new_mail`). More than `max_per_sync`
   messages collapse into one summary notification per account.
3. After any `ThreadsChanged`/`LabelsChanged`: recompute the unread Inbox
   count → `Notifier::set_badge` (if `dock_badge`), withdraw notifications of
   threads that are no longer unread, and rebuild the widget snapshot
   (debounced; `WidgetSnapshot::same_content` avoids needless reloads).

Old mail never triggers step 1 or 2: `NewMail` is only emitted for live
arrivals (section 4) and `should_act` additionally checks the message age.

### Notification responses

`UNUserNotificationCenter` delegate → `NotificationAction::from_identifier`
→ `PlatformEvent::NotificationActivated { response }` → the app:
`response.mail_action()` (`Archive`, `MarkRead`) goes to `MailService::apply`
(outbox); `Open` activates the app and opens the thread; `Reply` opens the
thread with a reply draft. Categories/identifiers are constants in
`notify`.

### One-time-code extractor (G)

`rumomail_platform::otp::Extractor` implements `OneTimeCodeScanner`: pure, no
I/O, no regex backtracking hazards on hostile input (bounded input length),
well under 1 ms per message. Returns `OneTimeCode { code, display, service,
confidence }`. The acceptance bar is the table-driven corpus described in
section 10.

### Notch popup (H)

A borderless, non-activating `NSPanel` (`canBecomeKey = false`), window level
above the menu bar, `collectionBehavior` = all Spaces + stationary + full
screen auxiliary, ignores cycle. On the built-in display with a notch
(`NSScreen.safeAreaInsets.top > 0`; notch rect derived from
`auxiliaryTopLeftArea` / `auxiliaryTopRightArea`) it animates out of the
notch; otherwise a pill at top centre below the menu bar. Shows icon + title
+ large monospaced code + "Copied", or a new-mail summary; auto-dismisses
after `notch.duration_ms`; never takes keyboard focus. Geometry is a pure
function of screen metrics (`notch::layout`, unit-tested).

### Widget (I)

* The app writes `WidgetSnapshot` (JSON shape pinned by a test in
  `rumomail_core::platform`; `version` field for compatibility) and asks
  WidgetKit to reload timelines for kind `RumoMailWidget`.
* Location: the App Group container when the build is signed with a team
  (group id derived from the team id by `scripts/bundle.sh`); otherwise a
  documented fallback that the platform agent establishes by experiment
  (`Paths::widget_snapshot_fallback()` is the app-side path; a sandboxed
  extension may not be able to read it, in which case that is reported, not
  papered over).
* Content: total unread, and per account (alias, colour) its unread count
  and newest Inbox threads; rows deep-link with `rumomail://thread/…`, a
  compose button with `rumomail://compose`. **Never** a one-time code: snippets
  of messages with a detected code are blanked.
* The extension is built from the command line and embedded into
  `RumoMail.app/Contents/PlugIns` by `scripts/bundle.sh`, which takes the Apple
  team id as a parameter and ad-hoc signs otherwise. What works ad-hoc versus
  what needs a Developer ID/team is determined by experiment on this machine
  and stated in the platform report.

### Deep links

`rumomail://inbox`, `rumomail://thread/<email>/<thread>`,
`rumomail://label/<email>/<label>`, `rumomail://compose?…`
(`deeplink::DeepLink`, strict parser with round-tripping `Display`).
`Info.plist` registers the scheme; the platform crate turns an open-URL
event into `PlatformEvent::DeepLinkOpened`; the app navigates. `compose`
pre-fills only.

### Bundle

Bundle id `com.rumomail.app` (widget: `com.rumomail.app.widget`), constants in
`rumomail_core::platform`. Notifications, the widget and URL-scheme
registration need the `.app` bundle; under `cargo run`
(`rumomail_platform::running_from_app_bundle() == false`) they degrade to
`NotificationAuthorization::Unavailable` and no-ops, and the notch popup and
clipboard still work.

---

## 17. Connection kinds and the IMAP backend (R3, item I1)

**Decision.** Requiring a Google Cloud OAuth project is the wrong default.
An account is added with **an e-mail address and an app password** and is
reached over IMAP + SMTP. The Gmail REST API stays as an optional, advanced
connection kind; nothing about it may regress.

### Account model (`rumomail_core::account`)

* `Account::connection: Connection` = `GmailApi` | `ImapSmtp { settings }`
  (`ServerSettings`: provider, IMAP and SMTP endpoints, user name, auth
  method; never a secret). Stored as JSON in `accounts.connection`; rows
  from before v4 read as `GmailApi`. `ConnectionKind` is the bare kind.
  New accounts default to `ImapSmtp` **in the UI**; the serde default is
  `GmailApi` only because that is what every old row is.
* `Capabilities` (`MailService::account_capabilities`, `MailBackend::capabilities`,
  `BackendProvider::capabilities`; no network): `server_filters`,
  `vacation_responder`, `remote_label_colors`, `push`, `gmail_search`,
  `multiple_labels`, `user_labels`, `needs_reauthorization`.
  `Capabilities::availability(Feature)` yields `Available`,
  `NeedsReauthorization` or `Unsupported { reason }`, where `reason` is a
  complete sentence for the user. **The UI and MCP never let an unsupported
  call fail: they ask first and show the reason.**

  | Feature | Gmail API | IMAP, Gmail server | IMAP, other server |
  |---|---|---|---|
  | Server-side filters, vacation responder | yes (needs `gmail.settings.basic`; else "Re-authorise") | no: explained | no |
  | Block sender | local rule + Gmail filter | **local rule only**, said plainly | local rule only |
  | Label colour in Gmail | yes (palette) | no: colours stay local (`ColorTarget::Local`); the picker hides "also in Gmail" | no |
  | New mail | adaptive polling | **IDLE push** + slow reconcile poll | IDLE if offered |
  | Server search | Gmail syntax | Gmail syntax (`X-GM-RAW`) | translated subset; else local search |
  | Several labels per message | yes | yes (`X-GM-LABELS`) | no: folders; "label" = move |
  | Snooze, mute (`Romail/*` labels) | yes | yes | yes (folders), if folders can be created |

* Errors: `Error::Unsupported(feature)` and `Error::MissingScope(scope)`
  (`Error::is_unavailable`) are the safety net behind the capability check.
  Neither is retried by the outbox.

### Credentials

* App password: `AppPassword` (cleaned by `from_user_input`: spaces of the
  16-letter Google form removed) → `BackendProvider::store_credentials` →
  `SecretStore` item `account::password_secret_name(email)` in the Keychain
  service `com.rumomail.app`; Romail 0.2.x items under `sh.roder.romail` are read once and copied, `rumomail_core::keychain`. Read back only by `ImapProvider::open`.
* XOAUTH2 (optional): `AuthMethod::XOAuth2`; access tokens come from
  `rumomail-gmail` through `AccessTokenSource` (same OAuth client as the API
  kind, scope `https://mail.google.com/`).
* Security rules 12 and 13 in section 5 apply.

### Engine integration (owner: gmail)

* `GmailService::with_provider(Arc<dyn BackendProvider>)` registers the
  provider of a kind; `GmailService::provider(kind)` finds it. Today the
  registry is stored but **not consulted**: every worker is still built on
  `GmailClient`. The engine owner makes worker construction go through
  `provider.open(account)` for non-API accounts and makes the engine
  backend-neutral:
  * position = `SyncState::effective_cursor()`; initial sync records
    `backend.current_cursor()` **before** listing; incremental sync pages
    `backend.changes_since(cursor, token)` and commits
    `RemoteBatch::cursor` (plus `history_id` for API accounts) with the data;
    `Error::HistoryExpired` (404 history, changed UIDVALIDITY, foreign
    cursor) → `clear_mailbox` + full resync.
  * `HistoryChange::LabelsReplaced` (IMAP reports state, not deltas) →
    `RemoteBatch::label_sets` for cached messages, fetch otherwise. Today
    the engine re-fetches such messages (correct, slower).
  * `send_draft` answering `Unsupported` → build + `send_message` + delete
    the server draft; `update_draft` may return a **new** id (rebind).
  * push: when `capabilities().push`, a second thread per account loops on
    `backend.wait_for_push(timeout, cancel)` and wakes the worker on
    `PushSignal::Changed`; `SyncStatus::push_connected` reflects it; the
    worker only keeps a slow reconcile poll (`PollingPolicy::push_reconcile`).
    `backend.close()` when the worker stops.
* `MailService` (trait, default-bodied stubs today): `test_connection`,
  `connect_account`, `update_connection` (all three run the provider's
  staged test and publish `ConnectionTestProgress` / `ConnectionTestFinished`
  with the caller's `test_id`), `account_capabilities` (default derives it
  from the stored connection), `begin_reauthorize`. `remove_account` calls
  `provider.forget`. `ServiceEvent::CapabilitiesChanged` when the server's
  `CAPABILITY` answer or a re-authorisation changes them.

### Add-account flow (owner: settings/accounts/onboarding UI)

1. Default screen: **"Email + app password"**. Fields: address, app password
   (secure field, spaces tolerated), optional alias and colour. Inline
   guidance for Google addresses, from constants in `account`:
   2-Step Verification must be on (`GOOGLE_TWO_STEP_URL`); open
   `GOOGLE_APP_PASSWORDS_URL`; paste the 16-character password. A warning
   before testing when a Google login does not look like an app password
   (`AppPassword::looks_like_google_app_password`).
2. Servers are auto-filled (`ServerSettings::for_email`: Gmail for
   gmail.com/googlemail.com **and for unknown domains**, since a Workspace
   domain is the common case; iCloud, Fastmail, Yahoo by domain) and are
   editable under **Advanced**, which also holds **"Sign in with Google
   (OAuth client required)"** (the old flow, `begin_add_account`).
3. "Connect" runs `MailService::connect_account` on a background task and
   shows the five `ConnectionStage`s as a live checklist. A failure shows
   `ConnectionErrorKind::message(provider)` (wrong password, app password
   required, IMAP disabled, disabled by the organisation, web login
   required, host not found, unreachable, timeout, certificate invalid, TLS
   unavailable, not a mail server, SMTP rejected, …), the server's own words
   (`ConnectionFailure::detail`, sanitised) and `guidance()` with links that
   open only on click. `classify_login_failure` maps server text to kinds;
   its phrases come from Google's documentation and are **not verified
   against a live server**.
4. First-run onboarding offers this screen; it does not mention OAuth
   credentials unless the user opens Advanced.

### `rumomail-imap` (owner: imap)

Skeleton today (`ImapProvider` with real credential handling, `ImapBackend`
answering `Error::unimplemented`, `ImapCursor` implemented and tested). The
module plan is in `crates/rumomail-imap/src/lib.rs`. Design points:

* **Protocol layer written here**, shared by client and mock server; no
  IMAP/SMTP client crate (the maintained ones are pre-release, tied to a
  runtime or to native-tls, and lack `X-GM-EXT-1` + QRESYNC + a server
  side). Blocking sockets on the engine's threads, rustls for TLS.
* **Gmail mapping** (priority; must be complete):
  * work from the `\All` mailbox (`[Gmail]/All Mail`, located by
    SPECIAL-USE, never by its localised name) so each message is fetched
    once; Trash and Spam are separate mailboxes synced alongside;
  * `MessageId` = `X-GM-MSGID`, `ThreadId` = `X-GM-THRID`, both printed as
    lower-case hex exactly like the REST API prints them, so an account
    could be switched between kinds without re-keying;
  * labels = `X-GM-LABELS` + flags: `\Inbox`→`INBOX`, `\Sent`→`SENT`,
    `\Starred`/`\Flagged`→`STARRED`, `\Important`→`IMPORTANT`,
    `\Draft`→`DRAFT`, no `\Seen`→`UNREAD`, Trash/Spam by mailbox; user
    labels by name (`LabelId` = the label's name for IMAP accounts);
  * changes: `UID STORE ±X-GM-LABELS` / `±FLAGS`; trash = `UID MOVE` to the
    `\Trash` mailbox; untrash the reverse; label create/rename/delete =
    `CREATE` / `RENAME` / `DELETE`;
  * search: `UID SEARCH X-GM-RAW "<gmail query>"`;
  * drafts: `APPEND` to `\Drafts` with `\Draft` (id from `APPENDUID`);
    update = append new + expunge old; **send = SMTP only; Gmail files the
    Sent copy itself, so no `APPEND` to Sent**. The sent message is located
    by `Message-ID` to return its ids.
* **Incremental sync** (`changes_since`): `ENABLE QRESYNC` +
  `SELECT (QRESYNC (uidvalidity modseq))` → `VANISHED (EARLIER)` and changed
  `FETCH` → `MessageDeleted` / `LabelsReplaced`; `UID FETCH uidnext:*` →
  `MessageAdded`. Fallbacks, each correct on its own: CONDSTORE without
  QRESYNC (`CHANGEDSINCE` for flags, `UID SEARCH ALL` diff for deletions),
  and neither (re-read flags of a bounded recent window, diff UIDs). A
  changed UIDVALIDITY → `Error::HistoryExpired`. Cursor = `ImapCursor`
  (per mailbox: UIDVALIDITY, HIGHESTMODSEQ, UIDNEXT), JSON inside
  `SyncCursor`.
* **Push**: IDLE on the Inbox on a dedicated connection, re-issued before
  29 minutes, interrupted by `CancelToken`, reconnect with backoff by the
  caller. Supersedes adaptive polling for IMAP accounts.
* **Pool**: `SyncConfig::imap_pool_size()` connections per account (2..=5,
  default 3, one reserved for IDLE); a connection the server dropped while
  idle is reopened transparently, everything else is the engine's retry.
* **Fetching**: `ENVELOPE` + `BODYSTRUCTURE` + flags + labels +
  `BODY.PEEK[HEADER.FIELDS (References In-Reply-To List-Unsubscribe
  List-Unsubscribe-Post)]` for `Metadata`; text parts and attachments by
  section on demand (`Full`, `get_attachment`). Same newest-first initial
  sync and progressive backfill as API accounts: `list_thread_ids` pages
  down the UID range and its `next_page_token` is the resume point.
* **Other servers** (provider-neutral underneath, lower priority): folders
  as labels (SPECIAL-USE → system ids), `MessageId` =
  `<folder-id>:<uidvalidity>:<uid>`, threading by `References` /
  `In-Reply-To`, STARTTLS, `MOVE` or `COPY` + `UID EXPUNGE`, append the sent
  copy to Sent, search translated from the Gmail-style query.
* **Errors**: the mapping in `MailBackend`'s docs; login failures through
  `classify_login_failure` → `ConnectionFailure::into_error`.

### Testing (owner: imap)

* Mock IMAP + SMTP servers (feature `mock`), in-process, **TLS with a
  throw-away CA** trusted via `TrustRoots::PublicAnd` (verification stays
  on): `X-GM-EXT-1`, CONDSTORE/QRESYNC, IDLE, APPEND/UIDPLUS, MOVE,
  SPECIAL-USE, LITERAL+; personalities (Gmail; plain IMAP with and without
  QRESYNC/CONDSTORE/IDLE); failure injection (each login failure wording,
  `[UNAVAILABLE]`, dropped connection mid-FETCH and mid-IDLE, UIDVALIDITY
  change, SMTP 4xx/5xx, a certificate for the wrong host, no STARTTLS);
  seedable with the same demo mail as the Gmail mock; an API to deliver new
  mail and change flags "from another client".
* End-to-end tests run the **real engine and outbox** (`rumomail-gmail`)
  against it into a real `SqliteStore`: initial sync, backfill, IDLE →
  `NewMail`, every mutation kind, send exactly once, UIDVALIDITY change,
  each fallback level, connection-test taxonomy, password never in logs.
* `rumomail --demo` adds at least one IMAP account (integrator wires the mock
  server and a file-backed secret store).
* No real mailbox and no local IMAP server exist here; **no real-Gmail or
  real-IMAP verification may be claimed**.

---

## 18. Round-3 features (R3)

Each feature runs end to end: core contract → store → backend(s) + mock →
outbox → UI → keyboard → tests. Contracts are in core today; the rest is
stubbed (section 20 lists owners).

### Snooze (`rumomail_core::snooze`)

* Server state is a label: the thread gets the account's `Romail/Snoozed`
  user label (`ReservedLabel::Snoozed`; created hidden on first use through
  the outbox, found again by name) and loses `INBOX`. Other clients see an
  archived, labelled conversation; un-snoozing there (removing the label or
  moving it to the Inbox) un-snoozes here at the next sync.
* The **wake time is local** (`thread_local.snoozed_until`). The account's
  worker checks `MailStore::due_snoozes(account, now, limit)` each cycle and
  sleeps no longer than the next wake time; due threads get
  `Mutation::UnsnoozeThreads { resurfaced_at: Some(now) }` (−label +INBOX,
  `ThreadLocal::resurfaced_at` set so the thread **sorts at the top**:
  `ThreadSummary::sort_date`), then `ServiceEvent::SnoozeEnded`. Overdue
  snoozes are woken at the next start. Stated in the UI: a snooze wakes on
  the Mac that set it.
* `MailAction::Snooze { threads, wake_at }` (validated by
  `snooze::validate_wake_time`), `MailAction::Unsnooze`; presets
  (`SnoozePreset::available/resolve` with a `LocalClock` from the app,
  `[snooze]` config) plus a custom date and time. Sidebar row "Snoozed" =
  `MailboxView::Reserved(Snoozed)`; rows show the wake time
  (`MailStore::list_snoozes`).

### Mute

`MailAction::SetMuted` = `±Romail/Muted −INBOX` as a plain `ModifyThreads`
(Gmail's own mute is not settable through its API). The worker archives new
mail that arrives in a thread carrying the label and does not raise
`NewMail` for it. `ThreadLocal::muted` for the row indicator.

### Send later (scheduled send)

`MailService::schedule_send(draft, send_at)` (`validate_send_time`: 1 minute
to 2 years ahead) queues `Mutation::SendScheduled` with
`next_attempt_at = send_at`. It is **held locally in the outbox**: survives
restarts, leaves when RumoMail runs at or after the time (the dialog says
so), an overdue message goes at the next start. `cancel_scheduled_send`
(also what opening a scheduled draft for editing does), `reschedule_send`,
`list_scheduled`. Exactly-once rules are those of `SendDraft`.

### Progressive backfill (S1; `rumomail_core::syncpolicy`)

Initial sync = Inbox page, then the newest `SyncConfig::initial_sync_threads`
(500) conversations → `initial_sync_done`. Then the worker backfills older
mail: newest first, `backfill_pages_per_cycle` pages then
`backfill_pause_ms`, after the outbox and the incremental sync in each
cycle, never while offline or rate-limited, resumable
(`BackfillState` in `sync_state.backfill`, committed with each page via
`RemoteBatch::backfill`), pausable (`set_backfill_paused`), until
`BackfillPolicy::satisfied_by`. Policy per account (`set_backfill_policy`:
last N months / newest N conversations / everything; default one year;
`SyncConfig::backfill` is the default for accounts without their own).
Narrowing prunes the cache only (`MailStore::prune_mailbox`; starred,
drafts, snoozed and pending threads are kept). Progress:
`SyncStatus::backfill` (`BackfillProgress`, `SyncPhase::Backfill`) in the
status bar and Settings > Accounts. Backfill never raises `NewMail`.
`SyncConfig::initial_sync_max_threads` is ignored.

### Near-real-time new mail (adaptive polling, and push)

Gmail API push needs Cloud Pub/Sub, which a desktop client cannot assume.
API accounts are polled with one `history.list` at
`PollingPolicy::interval(ActivityState)`: 15 s while focused and in use,
45 s when used recently, then 2 min doubling to 15 min while idle; at once
on `ActivityEvent::{Focused, Woke, NetworkChanged}`
(`MailService::note_activity`; the platform crate emits
`PlatformEvent::SystemActivity` for wake and network changes, the shell
reports focus and input). **Trade-off:** new mail on an API account appears
within 15 s at best and up to 15 min on an idle background app. IMAP
accounts have real push (section 17). `SyncStatus::next_poll_at` /
`push_connected` are shown in the account status.

### Outbox view (O1)

`g o` opens "Outbox": entries `PendingMutation::shows_in_outbox` selects
(failures, sends in their undo window, scheduled sends, changes waiting for
a retry), with `Mutation::title()`, the thread or draft subject, the error,
and **Retry** (`MailService::retry_mutation`), **Retry all**
(`retry_all_failed`), **Discard** (`cancel_mutation`). Thread rows and the
reader show a failure badge for `mutation::failed_threads` (click → that
entry). `SyncStatus::failed_mutations` drives the sidebar badge;
`ServiceEvent::OutboxChanged` refreshes all of it.

### Filters, vacation responder, block sender (`rumomail_core::filters`)

Gmail API accounts only for filters and vacation (capability-gated,
scope-gated). Server is the source of truth (`refresh_mail_settings`); edits
are optimistic and queued (`CreateFilter` with a `local:` id rebound by
`MailStore::rebind_filter`, `DeleteFilter`, `UpdateVacation`); edit =
delete + create. **Block sender works everywhere** as a local rule
(`BlockedSender`; the worker trashes new mail from the address through the
outbox and does not announce it); on API accounts the service also queues
`FilterSpec::block_sender` and `BlockOutcome::server_filter` says so.

### Unsubscribe (`rumomail_core::unsubscribe`)

Backends parse `List-Unsubscribe` / `List-Unsubscribe-Post` into
`Message::unsubscribe` at sync time. The reader shows "Unsubscribe" only
when `UnsubscribeInfo::method()` is some; clicking asks for confirmation
showing the target host; `MailService::unsubscribe` then does RFC 8058
one-click `POST` (https only, no cookies/credentials, no redirects), else
queues a `mailto:` message, else returns the page for the app to open.

### Rich-text compose and inline reply (`rumomail_core::richtext`)

`Draft::rich: Option<RichText>` (blocks and spans, the reader's own types);
`Draft::body` is always its plain mirror. Unformatted documents are sent as
`text/plain` exactly as before; otherwise `multipart/alternative` with
`draft_html` (allow-listed tags, escaped, safe links only). The editor
(`ui/composer`, `ui/text_input`) applies `InlineStyle` / `BlockStyle` to the
selection; paste is plain text. **Inline reply**: the reader hosts the same
composer view under the message (`shift-r`), backed by an ordinary reply
draft (`new_reply` / `save_draft` / `send_draft`). A reopened draft is
titled by `Draft::title()` (M1).

### Print

`cmd-p`: the reader builds a `PrintDocument` (subject, account, per message
sender/recipients/date/`RenderedBody`/attachment names) and hands it to
`platform::Printer`, which lays it out as an attributed string and runs
`NSPrintOperation` (the standard panel provides "Save as PDF"). No web view,
nothing remote is loaded.

### Contacts (`rumomail_core::contacts`)

Derived from mail only (the `contacts` table maintained on message upsert),
aggregated by address across accounts, ranked by `Contact::score` (sent to >
received from, recency boost; `is_automated` sinks no-reply senders).
`MailStore::list_contacts(ContactQuery)` / `get_contact`; a contact's
conversations are `MailboxView::Contact(email)`, an ordinary thread list.

**CRM (schema v9, may be renumbered at merge).** The user's own data about
people, keyed by the normalised address and never by account (like
`vip_contacts`), so it survives account removal and mail leaving the cache;
nothing of it is queued for a mail server. `contact_meta` (`ContactMeta`:
display name, company, title, phone, website, notes, custom fields as JSON,
"hide from suggestions"), `contact_tags`, and `contact_aliases` (merged
addresses pointing at a primary; `MailStore::merge_contacts` folds the
alias's record into the primary's). `MailStore::list_crm` is the people list
(the contacts aggregate folded over aliases, plus people that only have a
record, filtered by `ContactFilter` and sorted by `sort_crm`);
`contact_stats` / `contact_attachments` are computed on demand from the
cached messages (nothing is added to the sync write path);
`MailboxView::Contact` covers every address of the person; composer
suggestions leave hidden people out and prefer the CRM display name.
`people_context` gives the AI what the user wrote about the people in a
thread (`AiThread::people`, rendered inside the thread's data block, capped
at `PERSON_CONTEXT_MAX_TOTAL`). `MailService::{update_contact_meta,
add_contact_note, set_suggestions_hidden, merge_contacts, unmerge_contact}`
and the VIP/block defaults end in `contacts_changed`, which the services
publish as `ServiceEvent::ContactsChanged`.

### Shortcut customisation (`rumomail_core::keys`)

Action id = GPUI action name. `[keymap]` (`KeymapOverrides`: action id →
keystrokes replacing all defaults; empty list = unbound).
`keys::effective_bindings(defaults, overrides)` is the single source for
GPUI (`cx.clear_key_bindings()` + `cx.bind_keys`), the help overlay and the
palette. The editor in Settings records a keystroke, normalises it
(`normalize_keys`), checks `validate_binding` (single printable keys only in
`MailNav`-scoped contexts) and `conflicts_with` (`ConflictKind::blocks`),
saves the config and rebinds live. "Reset" per action and "Reset all".

### Clipboard watchdog and termination (C1)

* `SIGTERM` / `SIGINT` / quit: the platform crate installs handlers that set
  a flag and wake the main loop; the app then runs
  `Clipboard::clear_on_exit(token)` for an outstanding code, emits
  `PlatformEvent::Terminating`, flushes and exits. No clipboard call is made
  inside the signal handler itself.
* A crash or `SIGKILL` cannot be handled in-process, hence the **watchdog**:
  right after `copy_concealed` the pipeline calls
  `Clipboard::arm_watchdog(token, clear_at)`, which spawns the app's own
  binary with `--clipboard-watchdog` (`platform::CLIPBOARD_WATCHDOG_FLAG`,
  handled first in `main`, before config, database or window), detached in
  its own session, and writes one JSON line (`ClipboardWatch`: parent pid,
  `changeCount`, **SHA-256 of the code**, deadline) to its stdin. The helper
  polls about once a second and follows `ClipboardWatch::step` (pure, tested
  in core): parent gone or deadline reached → clear **only if** the change
  count and the digest of the current pasteboard string still match → exit.
  The code is never in argv, the environment, a file or a log.
  `disarm_watchdog` when the in-process timer cleared first.

### Accessibility (A1)

The pinned GPUI revision builds an AccessKit tree and has a macOS adapter
(`accesskit_macos::SubclassingAdapter`, `gpui_platform_macos/src/window.rs`),
so there is no bridge of our own: the app annotates its elements and GPUI
mirrors them into NSAccessibility. Upstream `main` has the same code, so the
pin did not move.

**How it is wired.** An element is in the tree only when it has an id *and*
a role. `ui/a11y.rs` is the vocabulary every view uses:

* `div().a11y(id, role, label)`, `.a11y_text(id, text)`,
  `.a11y_heading(id, level, text)` (trait `Accessible`), and
  `a11y::text(id, text)` for a readable string. A plain string child is
  drawn but **not** in the tree, so text that must be read is wrapped.
* `a11y::live(element, assertive)` marks a live region; `a11y::announce`
  speaks a sentence that has no element of its own through the `Announcer`
  entity the shell renders (one zero-size `Status` node, a new node id per
  sentence so repeats are spoken, removed after 8 s).
* The shared components carry roles themselves: `Button`/`IconButton`
  (name = label, else tooltip, else the icon's spoken name; shortcut,
  disabled, selected), `ListRow` (`.label()`, `.position()`, `.active()`),
  `ModalFrame` (dialog named by its title), `Toast` (live status, in the
  status bar's line or floating; errors assertive), `EmptyState`/`Callout`, `Chip` remove buttons, `TextField`
  (its visible label names the input; masked inputs are `PasswordInput`
  and expose no value).

**The tree.** Window → `Mailboxes` list (accounts, mailboxes, labels with
counts, section headings, sync status, Settings) → the list's title row
and search field → the thread list (a list named after the mailbox; each
row is one option whose name is the precomputed `RowDisplay::spoken`: unread, starred, important, people,
message count, subject, snippet, date, attachments, draft, snooze, mute,
labels, account; with position and size of the set, although only the rows
on screen exist) → the reader (a document named after the conversation:
toolbar, subject heading, one level-2 heading per open message with
sender/recipients/date, body paragraphs as text in reading order, links,
attachments, collapsed messages as buttons, notices) → status bar. Overlays
are dialogs: composer (From choices, To/Cc/Bcc groups that list the entered
addresses, Subject, formatting toolbar, Message), command palette, search,
pickers, help, settings (rows say name and value; switches and choices have
state), add account, onboarding, assistant panel.

**Focus and selection.** A pane that holds keyboard focus and moves a
cursor (thread list, sidebar, settings, triage list) marks its cursor row
with `aria_active_descendant()`: the focused accessibility node is the row,
and it moves with `j`/`k`. Overlays whose focus stays in a text field
(palette, search, pickers, recipient suggestions, send later) keep focus on
the field and `announce` the row the selection moved to.

**Actions.** AXPress is GPUI's click at the node: it runs the same
`on_click` handler as the mouse, so no action has a second implementation.
Body links are separate `Link` nodes with an explicit action handler that
goes through the reader's `is_safe_link` check.

**Announcements.** New mail ("3 new messages in Work": count and account,
never sender or subject), every toast, and the one-time-code event: the
toast says "One-time code copied"; the code itself is in no label, value or
announcement, and there is no setting that changes that. Passwords and
other secret settings are never in the tree (masked fields have no value;
settings rows say "set, hidden").

**Cost.** GPUI builds nothing until an assistive client asks
(`nothing_is_built_until_a_client_attaches`); the labels are strings the
views already hold, and the thread row's sentence is built with the row's
other display strings, off the paint path.

**Rules for new UI.** Ids must be unique under their parent (a duplicate
panics in debug builds once a client is attached, and the node is dropped
in release); `tests/accessibility.rs` walks the main views with a client
attached. Text someone must be able to read goes through `a11y::text` or a
labelled parent. Never put a secret in a label.

**Not covered.** No AXShowMenu (the adapter has no such action; everything
a context menu offers is in the palette). Body links are link nodes that
cover their paragraph, not the exact words, and at most 32 per paragraph.
Text fields expose label, value and placeholder; caret and selection
ranges are whatever the composer's `TextInput` reports, and formatting
(bold, lists) inside the editor is not described. Key hints, badges and
chips are part of their row's name, not separate nodes. Inline images are
named by their alt text or file name only. The notch popup, the widget,
the menu-bar item and printed output are not part of this tree (the widget
and menu bar are system UI with their own). The help overlay speaks keys
as their glyphs. Verified by reading the tree through the macOS
accessibility API and pressing elements through it; a session with
VoiceOver by a person has not been done.

### Minor fixes (M1)

`model::accounts_sharing_color` → hint in account settings / add-account
when two accounts share a colour; `=` bound to `ToggleImportant`;
`Draft::title()` for the composer title; `model::clean_snippet` applied by
the store so no consumer shows the "On … wrote:" header.

---

## 19. Visual design and brand assets (R3, items G1 and B1)

### Theme (G1)

The app should read as a first-party app on current macOS: glass chrome,
calm content.

* **Window**: `WindowOptions::window_background =
  WindowBackgroundAppearance::Blurred` (exists at the pinned rev) so the
  desktop shows softly through the **sidebar**; the list and reader sit
  on a calmer, nearly opaque content surface for legibility. Transparent
  titlebar and no title bar of our own: each pane's top row is the title
  bar where it lies (`ui/chrome.rs`), the sidebar's strip holding the
  traffic lights and Compose. The sidebar button is pinned to the window
  just right of the traffic lights (as in Mail and Notes), the same spot
  whether the sidebar is shown, hidden or sliding.
* **Tokens only.** Every colour, radius, shadow, blur tint and duration is a
  `Theme` token (`theme.rs`). No view may contain a colour literal
  (`rgb(..)`, `hsla(..)`, hex); the design owner adds a test in
  `rumomail-app` that scans `src/ui` for them. Tokens to provide at least: `glass_sidebar`, `glass_chrome`,
  `glass_panel` (palette, popovers, toasts, composer, notch) each with a
  **solid fallback**; `surface_content`, `surface_raised`; hairline
  `border_subtle` / `border_strong`; `highlight_inner`; `shadow_panel`;
  text primary/secondary/tertiary; `accent` and `accent_text`; selection
  and focus ring; radii matching the OS (window, panel, control, chip);
  motion durations.
* **Neutral greys**, no blue-tinted surfaces. Colour is used sparingly: the
  **system accent** (`SystemAppearance::accent`, read by
  `platform::AppearanceSource`) for selection, focus and primary actions;
  account and label colours only as small markers.
* **Follows the system**: light and dark variants from
  `SystemAppearance::dark` (unless forced), rebuilt on
  `PlatformEvent::AppearanceChanged`. **Reduce Transparency** → every glass
  token switches to its solid fallback and the window opens opaque
  (`SystemAppearance::translucent(UiConfig::translucency)`); **Increase
  Contrast** → stronger borders, no low-contrast text
  (`high_contrast(UiConfig::high_contrast)`); **Reduce Motion** → no
  transitions.
* SF Pro / system font metrics, restrained motion, floating rounded glass
  panels with hairline borders, a subtle inner highlight and a soft shadow.
* The notch popup and the widget (platform owner) follow the same language.

### Brand and imagery (B1)

App icon (current macOS layered-glass style; legible at 16 px and 1024 px;
light/dark/tinted variants where the OS supports them), logo mark +
wordmark, and one coherent illustration set: onboarding steps, add-account,
empty states (inbox zero, no results, no account, offline), feature
callouts (AI, MCP for agents, 2FA codes, shared labels), widget. One visual
language matching G1: calm, neutral, glassy, one restrained accent; no
stock-art look, **no text baked into illustrations**, nothing resembling
another company's marks.

Images are generated with the Codex plugin (authorised by the user for
this). `assets/README.md` defines the layout (`assets/brand`, `assets/icon`,
`assets/illustrations`, each with `source/`, `prompts/` and exported
sizes), naming and how the app loads them: **bundled resources only, never
fetched at runtime**. Prompts must not contain anything about the user or
this machine. UI owners reference assets by the names in that file and
place them once they exist; a missing asset degrades to no image, never to
an error.

---

## 20. Ownership for the round-3 phases

One owner per file. Do not edit files you do not own; if you need a change
elsewhere, keep it minimal and report it. `rumomail-core` is shared: contract
changes are the smallest possible, keep every crate compiling, and are
reported. Stubs are marked `STUB (<owner>)`.

### Engine

| Owner | Files | Replaces / delivers |
|---|---|---|
| **store** | `crates/rumomail-store/**` | migration **v5** (section 3); every R3 `MailStore` obligation listed there; P2 (cancellable + bounded search, criterion bench for 1-2 letter prefixes); `clean_snippet` on write (M1); its share of P1 (open + first page) |
| **gmail** | `crates/rumomail-gmail/**` (client, oauth, mime, sync engine, service, mock Gmail server, in-memory mock store) | backend-neutral engine + provider registry + push thread (section 17); every R3 `MailService` method; outbox replay of the new mutations; snooze wake-ups, mute and blocked-sender handling in the worker; backfill; adaptive polling; scheduled send; `gmail.settings.basic` + re-authorise; filters/vacation in client **and mock**; `List-Unsubscribe` parsing; `multipart/alternative` building with a reader round-trip test; `AccessTokenSource` for XOAUTH2; `OutboxChanged` & co. |
| **imap** | `crates/rumomail-imap/**` | everything in section 17 "rumomail-imap" and "Testing"; `FileSecretStore` |
| **platform** | `crates/rumomail-platform/**`, `apple/**`, `scripts/**` | clipboard watchdog helper + signal handling (C1); `Printer`; `AppearanceSource` + `AppearanceChanged`; `SystemActivity` (wake, network); notch and widget restyle (G1); app icon into the bundle (B1); V1 items on its side (notifications with the signed bundle, widget with real data, notch focus) |
| **mcp** | `crates/rumomail-mcp/**`, and **only** the `tools` module + tool docs of `crates/rumomail-core/src/mcp.rs` | `list_accounts` reports `connection_kind` and capabilities; unsupported calls answer with the capability's reason; new tools where sensible (`snooze`, `unsnooze`, `mute`, `schedule_send` as guarded Send, `list_outbox`, `list_contacts`, `list_filters`); cleaned snippets; **no** unsubscribe tool, no secrets or app passwords in any result; V1: stdio bridge end to end |

### UI (`crates/rumomail-app/src/ui/`)

| Owner | Files | Delivers |
|---|---|---|
| **composer** | `ui/composer.rs`, `ui/composer/*`, `ui/text_input.rs`, `tests/composer.rs`, `tests/text_input.rs` | rich-text editing and its keys; send later (picker, cancel/edit); `Draft::title()`; the inline-reply editor as an embeddable view; accessibility of fields |
| **mail views** | `ui/thread_list.rs`, `ui/thread_list/*`, `ui/reader.rs`, `ui/reader/*`, `ui/sidebar.rs`, `tests/thread_list.rs`, `tests/reader.rs` | snooze/mute actions and pickers, Snoozed/Outbox/Contacts/Scheduled rows in the sidebar and their lists, failure badges, unsubscribe + block in the reader, print, hosting inline reply, backfill/push status in the sidebar footer, accessibility of list and reader; **T1** (find why the `thread_list` scrolling test could hang, fix the cause) |
| **settings & chrome** | `ui/settings.rs`, `ui/settings/*`, `ui/accounts.rs`, `ui/onboarding.rs`, `ui/help.rs`, `ui/help/*`, `ui/command_palette.rs`, `ui/command_palette/*`, `ui/search.rs`, `ui/search/*`, `keymap.rs`, `tests/settings.rs`, `tests/palette_search.rs` | add-account flow and onboarding (section 17); capability-aware settings (filters, vacation, blocked senders, label colours, re-authorise); "how much mail to keep" + backfill progress; shortcut editor, effective keymap in help and palette; all new actions and default bindings in `keymap.rs` (section 9); search with `Supersede` (P2); colour-clash hint (M1) |

### Shared and integrator-only

| Files | Owner |
|---|---|
| `crates/rumomail-app/src/app.rs`, `state.rs`, `main.rs`, `demo.rs`, `lib.rs`, `ui/mod.rs`, `ui/shell.rs`, `integration/**`, `persist.rs`, `format.rs`, `tests/shell.rs`, `tests/e2e_*.rs`, `tests/stack/**`, `tests/support/**`, `crates/rumomail-app/Cargo.toml`, workspace `Cargo.toml` / `Cargo.lock`, `README.md`, `docs/**` | **integrator only**. UI owners needing a new shell overlay slot, `AppState` field, action routing or a sample-provider method describe it in their report; the integrator wires it. (`demo.rs` is the fake behind view tests: UI owners may add the *minimum* their tests need to it and report it.) |
| `theme.rs`, `ui/components/**`, `assets/**` | **design** (G1/B1) phase; other UI owners use tokens and components, never colour literals. If no separate design agent runs, the integrator owns them. |
| `ui/ai_panel.rs`, `ui/ai_panel/*`, `crates/rumomail-ai/**` | unassigned this round (theme tokens only; integrator for fixes) |
| `crates/rumomail-core/**` | shared contract; smallest change, reported |
| `ARCHITECTURE.md` | integrator; owners append corrections to their own sections |

The integrator also owns: registering `ImapProvider` and the demo IMAP
account, `--clipboard-watchdog` dispatch in `main.rs`, forwarding
`note_activity`, P1 (startup), V1 live verification and screenshots, and the
final README "verified / not verified" statement.

## 21. Round-4 contracts

Round 4 delivers the accepted audit items (`docs/AUDIT.md`), Canvas, GPU
motion, readable mail, real avatars, auto-update preparation and last
round's leftovers. This section is the contract between the round's owners
(section 22). Everything named here exists and compiles; unfinished parts
are marked `STUB (<owner>)` in code, return errors or neutral values, and
never panic. The standing rules hold: performance budgets (section 6), no
work on the UI thread, untrusted e-mail, sanitiser guarantees, secrets never
reaching logs, Roder, MCP results, the widget or the canvas agent, and
mock/`--demo` verification only.

### 21.1 Canvas

The build contract is `docs/CANVAS.md`, "Build contract (round 4)": block
model, persistence, agent runtime, emission tools, streaming, cancellation,
schedule, context bounds and the UI interaction model. Crate layout:

| Piece | Where | Status |
|---|---|---|
| Guardrails (verbatim), `CanvasConfig`, canvas MCP profile (`CANVAS_MAIL_TOOLS`, `canvas_verdict`), `CanvasPrincipal`, `CanvasToolHost`, `CanvasMailAction` | `rumomail_core::canvas` | real |
| `McpHost::canvas_principal` / `canvas_tools` (defaults `None`) | `rumomail_core::mcp` | contract |
| Paths: `canvas/`, `canvas/canvas.db`, `canvas/workspaces/` | `rumomail_core::config::Paths` | real |
| Block model, ops, ownership rules | `rumomail_canvas::{blocks, doc}` | real, tested |
| `Canvas` trait (UI facade), `CanvasEngine`, events | `rumomail_canvas::engine` | engine STUB |
| Store: schema v1, `CanvasStore`, `MemoryCanvasStore` | `rumomail_canvas::store` | memory real; SQLite STUB |
| Roder app-server runtime | `rumomail_canvas::agent::{roder, context, prompt}` | prompt fencing + context fitting real; runtime STUB |
| `canvas_emit` / `canvas_status` / `canvas_context` | `rumomail_canvas::tools` | arg mapping real; host STUB |
| Actions log, schedule, workspaces, markdown fallback | `rumomail_canvas::{actions, schedule, workspace, markdown}` | real, tested |
| `FakeCanvas` (scripted agent) | `rumomail_canvas::fake` | real (view tests, `--demo`) |
| UI | `rumomail_app::ui::canvas` (`CanvasGlobal`, `install`, `CanvasView`) | STUB |
| Keys | `keymap.rs`: `GoToCanvas` `g b`, context `Canvas` (a text-free child of `MailNav` for `rumomail_core::keys` validation and conflicts), `Canvas*` actions, thread actions bound to `ThreadList \|\| Reader \|\| Canvas` | bound |

**MCP server side of the canvas profile (owner engine-items, in
`rumomail-mcp`)**: a request whose bearer token is not the user's MCP token
is offered to `McpHost::canvas_principal`; a canvas principal is served even
when `McpConfig::enabled` is false, `tools/list` returns the allowed mail
tools plus `canvas_tools().tools()`, every call is decided by
`canvas_verdict` (never the confirmation broker), one-time codes are always
redacted, results keep the untrusted-content notice, the audit trail records
client "RumoMail Canvas", and after each mail call the server calls
`CanvasToolHost::record_mail_action` with the receipt's undo actions.
`canvas_*` calls go to `CanvasToolHost::call`. The integrator implements the
two `McpHost` methods by delegating to the installed `Canvas`.

**A16 `list_waiting`** (`rumomail_core::canvas::LIST_WAITING_TOOL`) is a
normal read tool for every MCP client and the canvas agent; it lists
`MailboxView::Waiting` (21.2).

### 21.2 Store v7 and engine items (owner engine-items)

`rumomail-store` migration **v7** (the canvas has its own database and does
not use it):

| Change | For |
|---|---|
| Index for the Waiting view: threads whose newest message is from one of the account's own addresses (`accounts.email` + send-as addresses when known) and older than N days, excluding Trash/Spam, keyset-paged on the usual order. One indexed query; store tests cover the query and paging. `MailboxView::Waiting { older_than_days }` (`rumomail_core::query`, default `WAITING_DEFAULT_DAYS` = 3) is answered by the stores (today: `Error::unimplemented`, STUB). The demo provider already implements it. | A16 |
| `outbox.failure TEXT` (`FailureKind` as snake_case; NULL = unknown/pending), read into `PendingMutation::failure` (field exists; `rumomail-store/src/outbox.rs` writes `None`, STUB). Set by the outbox worker: `Transient` when retries run out on network/429/5xx, `Permanent` on refusal, `MaybeSent` for the plain-SMTP lost final reply (never retried automatically), `StaleTarget` after an unremappable UIDVALIDITY change. | A10, SMTP and UIDVALIDITY leftovers |
| Contacts ranking: a `received_only` flag (or a sent count of 0 joined at query time) and exclusion of addresses seen only in Spam/Trash and of no-reply / notifications / mailer-daemon addresses unless the user wrote to them. | A25 (store side; the composer consumes) |
| Anything else an engine item needs (UIDVALIDITY remap by Message-ID). | leftovers |

Other engine items: **A2** keep running when the window closes
(`QuitMode::Explicit`, reopen on Dock/URL/notification, ⌘Q flushes) with the
app side wired by the integrator and "Open at login" in
`rumomail_platform::login_item` (STUB) + palette `ToggleOpenAtLogin`;
**A14** toast text `MailAction::toast_text(&ToastContext)` in
`rumomail_core::mutation` (STUB returns `describe()`; the icon and motion are
motion's); IMAP IDLE without 100 ms wake-ups; one-click unsubscribe refusing
private-range hosts after DNS resolution and on every redirect; the canvas
MCP profile (21.1); `list_waiting`; reserved labels (A12) never returned by
MCP `list_labels` or offered to the canvas (use
`rumomail_core::labels::is_reserved_name` and the system-label rules).

### 21.3 Readable mail: the body block model (owner reader)

`rumomail_core::model::BodyBlock` gained (all `serde`-compatible with stored
bodies; old JSON still loads):

| Variant / type | Audit | Meaning |
|---|---|---|
| `Table(Box<TableBlock>)` (`header`, `rows`, `align`, `truncated`; caps `TABLE_MAX_COLUMNS` 8, `TABLE_MAX_ROWS` 200, `TABLE_MAX_CELL_CHARS` 500) | R4 | data tables only; layout tables flatten into block flow |
| `Button { label, link }` | R14 | CTA links drawn as buttons; link sanitised, opened only on click via `is_safe_link` |
| `Image(Box<ImageBlock>)` (`alt`, `source: Remote{url} / Inline{content_id} / Unknown`, `link`, `width`, `height`) | R6, R7, R19 | nothing is fetched; `cid:` images come from the message's own attachment bytes, decoded off the UI thread with `rumomail_avatars::decode::decode_bounded` (`DecodeLimits::mail_inline`) |
| `Forwarded(Box<ForwardedHeader>)` | R11 | forwarded-header card |
| `Styled { attrs: BlockAttrs, inner }` (`rtl`, `small`, `muted`, `signature`, `history`, `pull_quote`, `quote_depth`) | R8, R10, R13, R16, R18 | presentation flags; built only with `BodyBlock::styled` (flattens, never nests, never wraps defaults); read with `BodyBlock::parts()` |
| `BodyBlock::{spans, plain_text}`; `RenderedBody::to_plain_text` | | quoting, AI context, print, rich-text conversion use these |
| `ImagePlaceholder { alt }` | | kept for old bodies |

Only `history` blocks (and legacy attribute-less `Quote` blocks) fold.
Other contracts: `RenderOptions { prefer_plain }` +
`MailService::render_body_with` (default calls `render_body`; Gmail
overrides it with `mime::render_body_with`, STUB delegating) and
`ReadingConfig::prefer_plain_text` / `render_options()` for R1;
`rumomail_core::links` (`display_label`, `unwrap_redirect`,
`domain_in_label`, `link_mismatch`, `bare_domain_link`, `MAX_URL_BYTES`;
pass-through STUBs) shared by the converters and the reader for R3, R15 and
R17; mail-parser's `full_encoding` feature is on (R9; the reader fixes
`decode_text`). R10 `format=flowed` is decoded in the parsers (both
backends) without changing `MessageBody`; R11 nested `message/rfc822`
parts are rendered from the attachment on expand and their chip is named
from the inner Subject at parse time. Consumers already handle the new
variants with plain fallbacks: `richtext.rs`, `print.rs` (block layout is
the reader's to improve), `reader/body.rs`, `text_input/rich.rs`. The
fixture corpus `crates/rumomail-app/tests/fixtures/mail_corpus/` (from the
audit; not yet committed) is adopted and committed by the reader owner.

### 21.4 Avatars (owner avatars)

Crate `rumomail-avatars` (no GPUI): `AvatarResolver` (`lookup` non-blocking
in-memory → `Found(AvatarBitmap)` / `None` / `Pending`; `prefetch`;
`subscribe` → `AvatarEvent::{Resolved, Invalidated}`; `set_config`;
`clear`), `AvatarKey { email, bimi_hint }`, `AvatarSlot` with sizes in
points (bitmaps at 2x: chip 16, list row 28, canvas stack 28, widget 32,
reader header 36, notification 64, contact 72), `AvatarBitmap` (premultiplied
BGRA, `Arc<[u8]>`, `source`, `shape` circle/rounded square), `Source` order
(user-chosen, BIMI header, `Face`, Contacts, then remote when
`AvatarConfig::remote_lookups` (default **on**): BIMI DNS, Gravatar, Google
profile, domain icon), `sources::Endpoints` (overridable for loopback
mocks), `cache` (disk index + bitmaps STUB; byte-bounded `MemoryCache`
real; misses cached 7 days, errors 24 h, SWR), `decode::decode_bounded`
(real for raster formats; SVG STUB). `DefaultResolver` is a STUB that
answers `None`. Paths: `Paths::avatar_cache_dir()`. The app installs the
resolver as a GPUI global (integrator, through a function in
`ui/components/avatar*`), turns bitmaps into `RenderImage`s in an LRU, and
swaps a late picture in without relayout. A18 (contact header card) is
avatars' UI item.

### 21.5 Motion (owner motion)

`ui/components/motion` (real, tested): `Spring` + `SpringConfig::{SNAPPY,
GENTLE, BOUNCY}` (retargetable, `step(dt, reduce_motion)` snaps under
Reduce Motion), `Tween` + `Easing`, `IdleFade` (`IdleFade::SCROLLBAR`: the
A1 scrollbar rule: hidden at rest, visible on activity, fade after ~1 s,
frames requested only during the fade), and `Effect` descriptors
(specular sweep, shimmer, glow, glass; STUB painters). Views animate by
calling `window.request_animation_frame()` from `render` while something is
unsettled; keys act on the first frame. A Metal pass, if one is needed, lives
in `rumomail_platform::effects` (STUB, `available()` = false) and is presented
through GPUI's `surface` element or an AppKit layer; the decision is written
up in UI_GUIDE (A7). Motion also owns A1 (one shared scrollbar in
`components/scroll.rs`), A24 glyphs, the A14 toast icon/motion, the context
menu component's look (A6) and the palette visuals.

### 21.6 Updater (owner updater)

`rumomail_core::update`: `UpdateConfig` (`[updates]`: `automatically_check`
true, `automatically_download` false, `feed_url_override`), `UpdaterStatus`,
`UpdateHooks::prepare_to_install` (flush drafts and the outbox; `false`
postpones to quit), `Updater` (`status`, `check_now`, `configure`,
`can_check`). `rumomail_platform::updater::{SparkleUpdater (STUB: always
Unavailable), FakeUpdater}`. Palette/menu action `CheckForUpdates`. The
release work this round is **prepare and dry-run only**: `scripts/release.sh`
with a `--dry-run` default that never creates a GitHub release, pushes tags,
changes repository visibility, submits for notarization or uploads; the
Sparkle steps in `scripts/bundle.sh`; the Info.plist it writes gets
`SUFeedURL` and `SUPublicEDKey` (public key only; the EdDSA private key
stays in the user's login Keychain and is never printed or committed);
`docs/RELEASE.md`. Local verification uses an appcast served from
127.0.0.1 and a scratch copy of the bundle with `--demo`, never the user's
running `dist/RumoMail.app`.

### 21.7 Other cross-crate pieces

| Item | Contract | Owner |
|---|---|---|
| A3 `mailto:` | `DeepLink::parse_mailto` in `rumomail_core::deeplink` (STUB `None`; RFC 6068, to/cc/bcc/subject/body only, same caps and header-injection rules, never sends; add `bcc` to `DeepLink::Compose`); `rumomail_platform::mail_handler::{is_default, make_default}` (STUB); `mailto` in CFBundleURLSchemes (the updater edits the Info.plist section of `scripts/bundle.sh` on app-items' request); palette `MakeDefaultMailApp` | app-items (composer) |
| A2 open at login | `rumomail_platform::login_item::{status, set_enabled}` (STUB); palette `ToggleOpenAtLogin` | engine-items |
| A4 menu bar | actions `ShowAbout`, `HideApp` ⌘H, `HideOthers` ⌥⌘H, `ShowAll`, `Minimize` ⌘M, `Zoom`, `BringAllToFront`, `CheckForUpdates`, `GoToCanvas`, `GoToWaiting`; menus are built in `app.rs` (integrator) from a menu description app-items provides | app-items + integrator |
| A8 sidebar toggle | `ToggleSidebar` ⌘⌃S; the preference and `visible_panes` change are app-items' (state field via integrator) | app-items |
| A6 copy link | `CopyThreadLink` (palette; context menus) | app-items |
| A12 reserved labels | `rumomail_core::labels::is_reserved_name` + system-label checks everywhere labels are offered (pickers, palette, MCP, canvas) | app-items (UI), engine-items (MCP) |
| A21 Assistant page | shows `GUARDRAILS` and Roder's provider/model list | app-items |
| R1 setting | `ReadingConfig::prefer_plain_text` in Settings > Reading | app-items (settings) with reader |
| New `AppConfig` sections | `[reading]`, `[avatars]`, `[canvas]`, `[updates]` | readers: their owners |

New subsystems expose GPUI globals with an `install` function (canvas:
`ui::canvas::install`; avatars and updater likewise) so owners do not need
`AppState` fields; the integrator calls them at startup and wires panes,
overlays and menu items.

### 21.8 Channels

The Inbox sorted into rooms (`#general`, `#newsletters`, the user's own).
Filing writes no Gmail label and moves no mail. It reaches other computers
only through the RumoMail account (21.9).

- **Membership.** `channel_threads` (store v12) says where a conversation is
  filed, one channel at most; a channel *lists* the filed conversations that
  are in the Inbox, through a pseudo-label `recompute_thread` maintains
  (`MailboxView::Channel`). A reply stays where its conversation is.
- **Sorting** (`rumomail_learn::channels`, run by
  `integration::channels::ChannelSorter`). Level-triggered: file the recent
  Inbox conversations that are in no channel, in batches, until none is left.
  New mail, set-up, retry and restart are the same call. Failures back off
  from one to 30 minutes and show as "Sorting paused" in the sidebar.
- **The model** is the quick one of the AI in use, with `reasoning = "none"`:
  Claude Haiku 5.5 with Claude, `gpt-6-luna` with ChatGPT, Gemini Decision 2
  with OpenRouter (`rumomail_ai::models::sorter`; `[channels] model` overrides
  it). The last is a decisions model: it answers one choice question per mail,
  ten mails to a request, through Roder's `roder-ext-decisions` linked into
  `rumomail-roder`, and only at endpoints with zero data retention. It can't
  write, so the notes on channels come from `gpt-6-luna` there. The sorter
  sees each channel's name and description, up to 12 conversations the user
  put there, and per mail the
  sender, subject and snippet, fenced as untrusted. Mail with a one-time code
  goes to `#general` unseen. An answer that names no offered channel counts
  as `#general`.
- **The user wins.** What the user files (`shift-c`) the sorter never moves,
  and it is an example for the mail that follows.
- **Opt-in** (`[channels] enabled`), because sorting sends mail headers and
  snippets to the model provider. `--demo` sorts with a local stand-in.

### 21.9 The RumoMail account and sync

Optional. Someone signed in at rumomail.com has the same mail accounts,
settings, themes, labels, shared labels, channels and filings on every
computer. Mail, passwords and tokens never leave a computer. The service's
contract is `docs/API.md` in its own repository.

- **`rumomail-cloud`** (no GPUI) has the engine, the client and the worker.
  `integration::cloud` connects it to the UI; `Settings > Sync` and the
  introduction show it.
- **Merging** (`engine`, `merge`). Level-triggered: each round reads what is
  here, pulls, merges and pushes. Per item the store keeps the server's
  revision and data and the `base`, what was here then (`cloud_items`, store
  v14); the edits made here are the difference between `base` and now. They
  win over the server field by field. The first time two computers meet, the
  server wins and what only this one has is added. Fields a newer version
  wrote are kept, and items that can't be applied here wait.
- **Names, not ids.** Account ids and label ids differ between computers, so
  everything goes by address and name. Filings are split over 64 items per
  account, so that filing one conversation doesn't send all of them.
- **Never move a password.** A synced server is taken only for an account that
  isn't signed in here, and any password stored for it is deleted first. A
  known provider must have that provider's own hosts. The password form names
  the servers of any other.
- **An account from another computer** arrives signed out and asks for its
  password once. One removed elsewhere is removed here when it has no unsent
  mail and no draft that is only here.
- **Edits during a sync.** Each write compares the item with the snapshot
  first; what the user changed since waits for the next round. An item that is
  there and can't be read is `null` in the snapshot, not missing: missing means
  deleted. Settings are on disk before the sync counts them as taken over.
- **When.** At start, two seconds after a change, when the window comes to the
  front, every two minutes, and 30 seconds to 30 minutes after a failure.
- **Testing.** `RUMOMAIL_ACCOUNT_URL=http://localhost:5173` points a build at a
  local service, and nothing else; `live_two_computers_and_the_platform` runs
  two computers against it.

## 22. Ownership for round 4

One owner per file. Do not edit files you do not own; if you need a change
elsewhere, keep it minimal, mark it, and report it. `rumomail-core` is shared:
contract changes are the smallest possible, keep every crate compiling, and
are reported. Stubs are marked `STUB (<owner>)`.

| Owner | Files (exact paths) | Delivers |
|---|---|---|
| **canvas-engine** | `crates/rumomail-canvas/**`, `crates/rumomail-core/src/canvas.rs` (with the integrator's review for policy changes), `crates/rumomail-ai/RODER.md` (app-server notes) | the engine of `docs/CANVAS.md` "Build contract": SQLite store, Roder app-server runtime, `canvas_*` tool host, schedule thread, actions log + undo through `MailService::apply`, context building with OTP redaction, workspace sandboxing (sandbox-exec feasibility), `CanvasEngine` replacing the stubs |
| **canvas-ui** | `crates/rumomail-app/src/ui/canvas/**`, `crates/rumomail-app/tests/canvas.rs` | the Canvas pane (A5, A13 pattern for any side panel): block rendering and editing, slash menu, ask-in-place, keyboard map, past days, empty state with `GUARDRAIL_SUMMARIES`, sidebar row content (rendered by a function list+sidebar calls) |
| **motion** | `crates/rumomail-app/src/ui/components/motion/**`, `crates/rumomail-app/src/ui/components/scroll.rs`, `ui/components/glass.rs`, `ui/components/icon.rs`, `ui/components/toast.rs`, `ui/components/modal.rs`, `ui/components/button.rs`, `ui/components/list_row.rs`, `ui/components/badge.rs`, `ui/components/key_hint.rs`, `ui/components/tooltip.rs`, `ui/components/empty_state.rs`, `ui/components/split.rs`, `ui/components/perf.rs`, `ui/components/mod.rs`, new `ui/components/context_menu.rs`, `crates/rumomail-app/src/theme.rs`, `crates/rumomail-app/assets/**`, the palette's visuals in `ui/command_palette/` **view code only** (`render` and styling; behaviour is app-items'), `crates/rumomail-platform/src/effects/**`, `crates/rumomail-app/UI_GUIDE.md` (motion and component sections) | A1, A7, A24, A14 icon + motion, A6 menu look, standing alignment rule in shared components, palette motion, Metal decision write-up |
| **reader** | `crates/rumomail-app/src/ui/reader.rs`, `crates/rumomail-app/src/ui/reader/**`, `crates/rumomail-app/tests/reader.rs`, `crates/rumomail-app/tests/fixtures/mail_corpus/**`, `crates/rumomail-gmail/src/mime/render.rs`, `crates/rumomail-gmail/src/mime/parse.rs`, `crates/rumomail-imap/src/mime.rs`, `crates/rumomail-core/src/links.rs`, the `BodyBlock` types in `crates/rumomail-core/src/model.rs` (reported), `crates/rumomail-core/src/richtext.rs` (only the round-4 block arms), `crates/rumomail-platform/src/print.rs` (block layout only) | R1–R20 as accepted, A8 toolbar overflow + back button, A10, A15 |
| **avatars** | `crates/rumomail-avatars/**`, `crates/rumomail-app/src/ui/components/avatar.rs` and any `ui/components/avatar_*.rs` | resolver, sources, cache, decoder; texture LRU and the `Avatar` image path; A18 contact header card (in the contact list header: coordinate the slot with app-items) |
| **app-items** | `crates/rumomail-app/src/ui/thread_list.rs`, `ui/thread_list/**`, `ui/sidebar.rs`, `ui/composer.rs`, `ui/composer/**`, `ui/text_input.rs`, `ui/text_input/**`, `ui/settings.rs`, `ui/settings/**`, `ui/accounts.rs`, `ui/onboarding.rs`, `ui/command_palette.rs`, `ui/command_palette/**` (behaviour), `ui/help.rs`, `ui/help/**`, `ui/search.rs`, `ui/search/**`, `ui/ai_panel.rs`, `ui/ai_panel/**`, `ui/a11y.rs`, `crates/rumomail-core/src/deeplink.rs` (mailto), `crates/rumomail-platform/src/mail_handler.rs`, `crates/rumomail-platform/src/urls.rs` (mailto routing), tests `crates/rumomail-app/tests/{thread_list,composer,text_input,settings,palette_search,chrome,accessibility,ai}.rs` | A3, A4 (menu description; `app.rs` wiring via integrator), A6 (rows, sidebar), A8 sidebar toggle, A9, A11, A12 (UI), A13 (Assistant panel), A17, A19, A20, A21, A22, A23, A25 (UI), leftovers: composer relayout per frame, Assistant strip overlap at 560x420, non-Gmail password label/placeholder |
| **engine-items** | `crates/rumomail-store/**` (incl. migration **v7**), `crates/rumomail-imap/**` except `src/mime.rs`, `crates/rumomail-gmail/**` except `src/mime/render.rs` and `src/mime/parse.rs`, `crates/rumomail-mcp/**`, `crates/rumomail-ai/**` except `RODER.md`, `crates/rumomail-core/src/mutation.rs` (toast text, `FailureKind`), `crates/rumomail-core/src/query.rs`, `crates/rumomail-core/src/unsubscribe.rs`, `crates/rumomail-platform/src/login_item.rs` | A2 (engine side + login item), A14 text, A16 (store query, MCP + canvas tool), A12 (MCP), canvas MCP profile (21.1), leftovers: IMAP IDLE wake-ups, plain-SMTP duplicate send, unsubscribe private-range hosts, UIDVALIDITY stale outbox |
| **updater** | `crates/rumomail-platform/src/updater/**`, `crates/rumomail-core/src/update.rs`, `scripts/release.sh`, `scripts/bundle.sh` (Sparkle steps and the Info.plist it writes, section 3 of the script; other edits to the script on request), `docs/RELEASE.md`, a new `scripts/appcast/**` if needed | Sparkle 2 facade, release script (dry-run), appcast tooling, local-appcast verification; **no publishing** |

### Integrator only

| Files | Notes |
|---|---|
| `crates/rumomail-app/src/app.rs`, `state.rs`, `main.rs`, `demo.rs`, `demo/**`, `lib.rs`, `ui/mod.rs`, `ui/shell.rs`, `keymap.rs`, `integration/**`, `persist.rs`, `format.rs`, `startup.rs`, `brand.rs`, `tests/shell.rs`, `tests/e2e_*.rs`, `tests/stack/**`, `tests/support/**`, `crates/rumomail-app/Cargo.toml`, workspace `Cargo.toml` / `Cargo.lock`, `README.md`, `ARCHITECTURE.md`, `docs/CANVAS.md`, `docs/AUDIT.md` | Owners needing a pane (`Pane::Canvas`), an overlay slot, an `AppState` field, action routing, a menu item, a key, a dependency or a demo-provider method describe it in their report; the integrator wires it. `keymap.rs` already has every round-4 action and default key (section 21.7, CANVAS.md section 6); new keys go through the integrator. Owners may add the *minimum* their tests need to `demo.rs` and report it. |
| `crates/rumomail-core/**` not listed above | shared contract; smallest change, reported |
| `crates/rumomail-platform/**` not listed above, `apple/**` | integrator (fixes only this round) |

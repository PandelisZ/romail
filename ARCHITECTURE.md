# Romail architecture

Romail is a native macOS Gmail client written in Rust with GPUI. Priorities, in
order: **speed** (instant start from a local cache, 120 fps lists, no UI-thread
blocking), **keyboard-first** operation, **multiple accounts**, **safety with
untrusted mail**, and **built-in AI** through the local Roder CLI.

This document is the contract for everyone working on the code. The
authoritative signatures live in `crates/romail-core`; when this document and
the code disagree, the code in `romail-core` wins and this file must be fixed.

Contents: 1 Crates · 2 Threading model · 3 Data model and SQLite schema ·
4 Sync · 5 Security rules · 6 Performance budget · 7 GPUI (pinned rev and
cheat-sheet) · 8 romail-app module ownership · 9 Default keymap · 10 Testing
and demo mode · 11 Build notes · 12 Roder notes

---

## 1. Crates

One cargo workspace, one shared `target/` directory. Do not create extra
target dirs or worktrees.

```
crates/romail-core    domain types, Error, contracts (traits). No heavy deps.
crates/romail-store   SQLite cache (rusqlite bundled, WAL, FTS5), outbox, sync state
crates/romail-gmail   OAuth, Gmail REST client, MIME, sync engine, service facade, mock server
crates/romail-ai      Roder integration (sandboxed process, streaming, cancellation)
crates/romail-app     GPUI application, binary `romail`
```

Dependency direction (no cycles, no sideways edges except where shown):

```
romail-app ──> romail-gmail ──> romail-core
     │              (dev: romail-store for tests)
     ├────────> romail-store ──> romail-core
     ├────────> romail-ai ─────> romail-core
     └────────> romail-core
```

`romail-gmail` receives the store as `Arc<dyn MailStore>`; it never names
`SqliteStore` outside tests. `romail-ai` knows nothing about mail storage.

### Contracts (all in `romail-core`)

| Contract | Module | Implemented by | Expected concrete type |
|---|---|---|---|
| `MailStore` | `store` | romail-store | `SqliteStore` (`open(path)`, `open_in_memory()`) |
| `MailBackend` | `backend` | romail-gmail | `GmailClient` (one per account) |
| `TokenStore` | `backend` | romail-gmail | `KeychainTokenStore`, `FileTokenStore`, `MemoryTokenStore` |
| `MailService` | `service` | romail-gmail | `GmailService::new(store, config, token_store)` |
| `AiEngine` | `ai` | romail-ai | `RoderEngine::new(AiConfig)` |

Other shared pieces in core: ids (`ids`), model types (`model`), the outbox
vocabulary (`mutation`: `MailAction` → `Mutation`, `LabelDelta`,
`ActionReceipt`), list queries and paging (`query`), the Gmail-style search
parser (`search`), events and `EventBus` (`event`), configuration and file
locations (`config`), `CancelToken` (`cancel`), `Timestamp` (`time`).

If a contract must change: make the smallest change in `romail-core`, keep
every crate compiling, and say so in your report.

### Composition (what `romail-app` does at startup)

```rust
let config = AppConfig::load()?;                       // + CLI overrides / demo
let store: Arc<dyn MailStore> = Arc::new(SqliteStore::open(config.paths.database_file())?);
let tokens: Arc<dyn TokenStore> = /* Keychain, or File in demo mode */;
let service: Arc<dyn MailService> = Arc::new(GmailService::new(store.clone(), config.clone(), tokens));
let ai: Arc<dyn AiEngine> = Arc::new(RoderEngine::new(config.ai.clone()));
// open the window (paints from the cache) and only then: service.start()
```

---

## 2. Threading model (the async story)

**Decision: no async runtime of our own. Blocking code on background threads,
results delivered to GPUI.** There is no tokio. Three kinds of execution:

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
   `romail_core::async_channel`), which works on any executor.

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

Working example at the pinned rev: `crates/romail-app/src/ui/thread_list.rs`
(`ThreadListView::new`) and its test `crates/romail-app/tests/shell.rs`.

### Rules inside the service crates

* `SqliteStore`: one writer connection behind a mutex plus a small pool of
  read-only connections (WAL), so a list query never waits for a sync
  transaction. Keep write transactions short (batch ≤ ~200 threads).
* HTTP is `ureq` (blocking, rustls). Per-account concurrency is bounded by
  `SyncConfig::max_concurrency` using scoped threads or a small pool.
* Never hold a lock while doing network I/O.

---

## 3. Data model and SQLite schema

Types: `romail-core/src/model.rs`. Ids are per-account Gmail strings; anything
crossing accounts carries `AccountId` (`ThreadKey = (AccountId, ThreadId)`).
Times are `Timestamp` = Unix **milliseconds** UTC (= Gmail `internalDate`).

### Pragmas (already implemented in `romail-store/src/db.rs`)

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

### Semantics the store must implement (see `romail-core/src/store.rs`)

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

One worker thread per account (`romail-gmail::sync`). The loop:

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
  atomically with the data). New inbox+unread messages → `NewMail`.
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

Trash/untrash are modelled locally as label deltas (+TRASH −INBOX and the
inverse); the mock server implements the same rule.

### Backoff and rate limiting

Per-account token bucket sized for Gmail's 250 quota units/s per user;
`threads.get` = 10 units, so ≤ ~20 concurrent/s; default concurrency 8.
`MailBackend` implementations never retry (except one token refresh on 401);
the worker owns retry policy. Offline → `SyncPhase::Offline`, retry with
backoff, UI keeps working from cache.

### OAuth

Installed-app flow with PKCE (S256) and a loopback redirect
`http://127.0.0.1:<random port>/callback`; `state` is checked; the **app**
opens `AuthFlow::authorize_url` in the system browser. Tokens go to the macOS
Keychain (service `sh.roder.romail`, account = e-mail); `FileTokenStore`
(0600 JSON) is for tests and demo mode. Scope: `gmail.modify`. Endpoints and
API base are overridable (`config.toml [google]`, env `ROMAIL_GMAIL_API_BASE`,
`ROMAIL_OAUTH_AUTH_URL`, `ROMAIL_OAUTH_TOKEN_URL`, `ROMAIL_OAUTH_REVOKE_URL`).
Client id/secret come only from the user (Settings UI, config file, or env
`ROMAIL_GOOGLE_CLIENT_ID` / `ROMAIL_GOOGLE_CLIENT_SECRET`). None is embedded.

---

## 5. Security rules

Mail is hostile input. These rules are not negotiable.

1. **No HTML rendering, no remote content, no scripts.** `MessageBody::html`
   is stored raw and is only ever fed to `render_body`, which parses it and
   emits `RenderedBody` (blocks of text spans with a fixed set of style flags).
   No network request is ever made because of message content: remote images
   become `ImagePlaceholder`, tracking pixels vanish, CSS is ignored,
   `<script>/<style>/<iframe>/<object>/<form>` content is dropped.
2. **Links open only on explicit user action** (click/keyboard on a link, with
   the real target shown). Only `http:`, `https:` and `mailto:` survive
   sanitisation; `javascript:`, `data:`, `file:` and friends are dropped. When
   the visible text looks like a URL that differs from the target, show the
   target.
3. **Attachments** are saved under the app's attachments dir with sanitised
   file names (no path separators, no leading dots, length-capped) and opened
   only on explicit user action. Never executed.
4. **AI isolation** (details in `romail-core/src/ai.rs`): mail text goes into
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

`romail-store` carries criterion benches for the SQLite rows of this table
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

Our own working reference: `crates/romail-app/src/{app.rs,keymap.rs,theme.rs}`,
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
        cx.set_menus([Menu::new("Romail").items([MenuItem::action("Quit", Quit)])]);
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
actions!(romail, [Archive, Trash]);                        // unit actions `romail::Archive`
#[derive(Clone, PartialEq, Action)] #[action(namespace = romail, no_json)]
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

## 8. romail-app module ownership

Each file has one owner. Do not edit files you do not own; if you need a
change in someone else's file, keep it minimal and report it. New shared
widgets go in `ui/components/`. Panes communicate through **actions**
(`keymap.rs`), **events** (`cx.emit` to the shell) and the shared
`AppState` global; they do not reach into each other's fields.

| Area | Files (under `crates/romail-app/src/`) | Notes |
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

What exists today: `app.rs`, `keymap.rs`, `theme.rs`, `ui/shell.rs` (sidebar
and reader are inline placeholders), `ui/thread_list.rs` (placeholder rows,
real virtualisation and navigation). Owners replace the placeholders; the
shell tests in `tests/shell.rs` should be adapted, not deleted.

Key contexts (set by the owning pane; full table in `keymap.rs`): `Romail`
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
| `cmd-1` … `cmd-9`, `cmd-0` | switch account / all accounts | anywhere |
| `cmd-r` | sync now | anywhere |
| `cmd-,` | settings | anywhere |
| `escape` | close overlay / back / clear selection | anywhere |
| `enter` | confirm | Modal |
| `?` | keyboard shortcuts | MailNav |
| `cmd-q` | quit | anywhere |

---

## 10. Testing and demo mode

* **No real Google account is used anywhere.** Everything automated runs
  against the mock Gmail + OAuth server in `romail-gmail` (feature `mock`),
  an in-process `tiny_http` server on `127.0.0.1:<random port>` that
  implements the endpoints the client uses (profile, labels, threads, messages,
  history, modify/batchModify, trash/untrash, drafts, send, attachments, token
  and authorize endpoints), keeps a history log so incremental sync is real,
  and can inject faults (401, 429 with `Retry-After`, 404 history, 5xx,
  dropped connections).
* **Demo mode**: `romail --demo` starts the mock server in-process, points the
  config at it, uses `Paths::demo()` (a separate `demo/` data dir) and a
  `FileTokenStore`, and seeds two or more accounts with realistic mail. It
  exercises the real OAuth, sync, store and UI code paths.
* Unit tests live next to the code; cross-crate flows (sync against the mock
  into a real `SqliteStore`) are integration tests in `romail-gmail/tests/`.
  UI behaviour is tested with `#[gpui::test]` (§7).
* Tests are real: no stubbed assertions, no `#[ignore]` to hide failures. If
  something cannot be made to work, say so in the report.
* `cargo build --workspace` and `cargo test --workspace` must stay green.

---

## 11. Build notes

* Toolchain pinned by `rust-toolchain.toml` (1.100.0, matching GPUI).
* **Metal shaders.** GPUI normally compiles its shaders at build time with
  `xcrun metal`. On this machine Xcode 27.3 reports the "Metal Toolchain"
  component as *uninstalled* (`xcodebuild -showComponent MetalToolchain`), so
  that step fails. `romail-app` therefore enables `gpui_platform/runtime_shaders`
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
* Logging: `tracing`; level via `ROMAIL_LOG` (default `info`), to stderr.
* Concurrent cargo invocations wait on the build lock. Wait; do not kill.

---

## 12. Roder notes (for the AI crate)

* Binary: `~/.local/bin/roder` (0.7.6 here). `romail_ai::find_roder` resolves
  configured path → `~/.local/bin/roder` → `$PATH`.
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

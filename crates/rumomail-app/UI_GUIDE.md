# RumoMail UI guide

How to build a feature inside `rumomail-app`. Read `ARCHITECTURE.md` first for
the contracts (`rumomail-core`), the threading model and the security rules;
this file is about the app crate only.

GPUI is pinned (see the workspace `Cargo.toml`). Its API changes often: when
something here and the compiler disagree, read the source for the pinned rev
under `~/.cargo/git/checkouts/gpui-*/<rev>/crates/gpui` (the `examples/`
directory is the best documentation there is).

## 0. Standing requirements from the user

- **Scrollbars are hidden when idle.** Every scrollable surface (thread list,
  reader, sidebar, settings, composer body, palette and search results,
  popovers) uses overlay scrollbars that are invisible at rest, fade in while
  the content is being scrolled (wheel, trackpad, keyboard, programmatic
  scroll-into-view) or while the pointer is over the scrollbar track, and fade
  out again about a second after scrolling stops. They take no layout space,
  so content does not shift when they appear. The owner of
  `ui/components/scroll.rs` implements this once; feature modules must use
  that component rather than drawing their own (`thread_list.rs` and
  `reader.rs` currently reference scrollbars directly and must be brought in
  line by their owner). Add a test that a scrollbar is not painted when idle.

- **Buttons and icons are vertically aligned.** In every row of controls
  (toolbar, title bar, list rows, sidebar entries, composer header and
  toolbar, settings rows, palette rows, chips, toasts, banners) icons, button
  labels, key hints and adjacent text share one vertical centre line: icons
  are optically centred on the text's x-height/cap-height rather than sitting
  on the baseline or riding high, icon buttons and text buttons in the same
  row have the same height, and icon boxes are square with the glyph centred
  inside. Fix this in the shared components (`ui/components/`: button, icon
  button, list row, chip, key hint) with fixed control heights and centred
  flex alignment so feature modules inherit it; feature modules must not
  nudge icons with ad-hoc margins. Check it by zooming into screenshots of
  each row type in light and dark, and add layout tests asserting that the
  icon and label bounds in a button and in a list row share the same centre
  (within 0.5 px).

- **Playful GPU motion on the command surface (round 4; owner motion; API
  in `ui/components/motion`, contract ARCHITECTURE.md section 21.5).** The command
  palette (cmd-k), action feedback (archive, send, snooze, star, undo, code
  copied) and similar "delight" moments get glass-like shader effects and
  animations that show off the GPU renderer: e.g. a refractive/liquid glass
  palette that springs open with a soft specular sweep, a shimmer following
  the selection, fluid morphs between palette modes, send/archive
  flourishes, a subtle animated highlight on the AI stream. Requirements:
  spring-based and interruptible, never delaying input (keys act on the first
  frame; animation is decoration), 120 fps with no measurable cost when idle,
  honouring Reduce Motion and Reduce Transparency, and tasteful rather than
  noisy. Find out what the pinned GPUI rev allows (gradients, shadows, paths,
  animation helpers, any custom shader or surface hook) and, if true custom
  shaders are not reachable through GPUI, whether a Metal layer composited
  through AppKit behind/above the GPUI content is robust enough.

- **Email bodies must be a pleasure to read (round 4; owner reader; block
  model in ARCHITECTURE.md section 21.3).** The user, reading
  real mail in the reader, finds message rendering and links hard to read.
  Goals: a proper reading column (comfortable measure of roughly 60–80
  characters, generous line height, clear paragraph spacing, a reading-size
  type scale with real hierarchy for headings, lists, quotes, code and
  tables); HTML mail converted faithfully enough that newsletters, receipts
  and notifications keep their structure (sections, buttons, simple tables,
  images shown as blocked-image placeholders with a per-sender "load images"
  choice) instead of collapsing into a run of text; plain-text mail reflowed
  with signatures and quoted replies de-emphasised and collapsible. Links:
  shown as their human label in the accent colour with a subtle underline,
  never as a raw multi-line URL — long bare URLs are shortened to
  domain + trimmed path with the full destination in a hover/focus preview;
  tracking redirects show the real destination where it can be determined
  locally; a link whose label names a different domain than its target is
  flagged; links are keyboard reachable (tab / a hint mode) and open only on
  explicit action; "button" links in HTML mail render as buttons. Verify
  against a corpus of realistic mail (newsletter, receipt, GitHub/CI
  notification, calendar invite, long plain-text thread, forwarded chain,
  marketing mail with heavy tables) with before/after screenshots in light
  and dark, and keep the sanitiser's guarantees intact.

- **Real profile images (round 4; owner avatars; crate `rumomail-avatars`,
  ARCHITECTURE.md section 21.4).** Avatars show real pictures where one
  can be found, falling back to the existing initials avatar. The user's own
  accounts: the Google profile picture when the account is connected through
  OAuth (userinfo `picture`); for app-password accounts, the user's card in
  macOS Contacts if permitted, else an image the user picks in account
  settings. Other people, from the mail itself first: the `BIMI-Indicator`
  header (embedded SVG, sanitised and rasterised locally) and `Face` headers;
  then local sources: macOS Contacts (with the system permission prompt,
  matching by email address). Remote lookups (BIMI via DNS + HTTPS, Gravatar,
  sender-domain icon for company/automated mail) reveal who the user
  corresponds with to third parties; the user decided (2026-12-19) that they
  are **on by default**, with one clearly worded setting to turn them off,
  and that they must be **heavily cached because performance is key**: one
  rate-limited background fetcher (never from the render path, never with
  cookies); a persistent on-disk cache keyed by address/domain holding
  ready-to-draw bitmaps at the slot sizes, with long expiry (weeks),
  stale-while-revalidate refresh, and negative results cached too so an
  address is never looked up twice in a session; an in-memory LRU of decoded
  textures in front of it so a row never decodes or hits disk while
  scrolling; lookups are deduplicated and batched per domain, prefetched for
  the visible page and the next one, and an avatar arriving late swaps in
  without relayout. Cold start must not wait on avatars, and the frame-time
  and idle-CPU budgets stay as they are. Images are decoded off the UI thread,
  sized for their slots (list row, reader header, contacts view, composer
  chips, notifications, widget) and must not cost scroll performance.

## 1. Run it, look at it, test it

```sh
cargo run -p rumomail-app -- --demo                 # the app, on sample data
cargo test -p rumomail-app                          # unit + window-level tests
cargo clippy -p rumomail-app --all-targets

# Render the window to a PNG and quit (no screen-recording permission needed):
cargo run -p rumomail-app --features screenshot -- \
    --demo --dark --window-size 1320x820 --keys "j j enter" --screenshot /tmp/shot.png
```

| Flag | Effect |
|------|--------|
| `--demo` | sample accounts; UI state is kept in `<data-dir>/demo` |
| `--data-dir <DIR>` | where `ui-state.json` (and later the database) lives |
| `--light` / `--dark` | force a theme; default follows the system |
| `--window-size WxH` | open at this size instead of the saved bounds |
| `--keys "<keystrokes>"` | type these after start-up; GPUI syntax, space separated (`"cmd-k a r enter"`, `"g s"`, `"/ p r i y a enter"`) |
| `--perf` | show the frame-time overlay (same as `cmd-alt-p`) |
| `--screenshot <PATH>` | render the window's own scene to a PNG, then quit; only in builds with `--features screenshot` |

`--keys` plus `--screenshot` is the automation hook: drive the app into a
state, capture it, look at the picture. `--screenshot` uses GPUI's
`Window::render_to_image`, which exists only behind GPUI's `test-support`
feature; that is why it is a separate cargo feature and not in release builds.
A screenshot run ignores and never writes `ui-state.json`.

Without that feature, capture the real window with macOS tools (needs the
Screen Recording permission for your terminal): `screencapture -w out.png`
and click the window, or `screencapture -x -R x,y,w,h out.png` with the
bounds from `ui-state.json`. This route was not exercised while building the
shell; the `--screenshot` route was.

**Today every launch runs on the in-memory provider in `src/demo.rs`**, with
or without `--demo`. It implements all of `MailStore` and `MailService`
including account tags, label colours and preferences, nested rename, shared
labels (one, "Travel", is seeded and linked in two accounts; "Finance"
exists in two accounts so a merge suggestion is offered) and the MCP audit
trail. What it does not have: an outbox (changes apply immediately, ids are
never `local:`), Gmail's colour palette check, sync, OAuth and attachments. The app itself never runs on it: the
binary always composes the real store, Gmail service, Roder engine, platform
pipeline and MCP server in `integration::backend::Backend` (`rumomail --demo`
points that same stack at an in-process mock Gmail server). The sample
provider stays as the fake for `#[gpui::test]` view tests
(`Services::sample()`).

## 2. Map of the crate

```
src/
  main.rs            argument parsing, exit codes
  app.rs             bootstrap: init(), window options, menus, --keys/--screenshot
  keymap.rs          every action + the default keymap (the contract between panes)
  theme.rs           design tokens: colours, text sizes, spacing, radii, metrics
  state.rs           AppState (global handles) + Mailbox (shared, observable model)
  persist.rs         ui-state.json: window bounds, pane sizes, theme
  format.rs          dates, sizes, participant summaries
  demo.rs            in-memory MailStore + MailService + AiEngine
  ui/
    shell.rs         root view: layout, focus, overlays, global action handlers
    text_input.rs    TextInput (single/multi line) + TextField chrome
    components/      Button, IconButton, Icon, ListRow, Avatar, Badge, Chip,
                     KeyHint, tooltip, modal, toast, scroll, split, perf
    sidebar.rs  thread_list.rs  reader.rs  composer.rs  command_palette.rs
    search.rs   ai_panel.rs     settings.rs  onboarding.rs  accounts.rs  help.rs
tests/
  shell.rs           window-level tests of the whole shell
  text_input.rs      window-level tests of the text input
```

Every feature module already exists, is mounted in the shell and works at a
baseline level. Its header comment says what the baseline does, what is left
for the owner, and names the entry points. Replace the insides; keep the
entry points (or change them and the shell call site together).

## 3. The three rules

1. **Never block the UI thread.** `MailStore`, `MailService` and `AiEngine`
   are blocking. Call them inside `cx.background_spawn`, apply the result in
   `cx.spawn`. Never from `render`, never directly in an action handler.
2. **Mail content is untrusted.** Views draw `RenderedBody` blocks from
   `MailService::render_body`; they never render HTML, fetch remote content
   or follow a link without a click (`reader::is_safe_link` limits schemes).
   The single exception is the full HTML view (`reader::designed`, on by
   default; the readable view is the alternative),
   which lays the sanitised HTML out with litehtml (`rumomail-html`) and
   paints the recorded draw calls itself; see ARCHITECTURE.md section 5
   rule 1.
   Text handed to the AI engine goes in as data (`AiThread`), and nothing the
   model returns is applied without the user asking.
3. **Single-letter shortcuts live in `MailNav`.** A text field must never be
   inside an element with the `MailNav` key context. Overlays are siblings of
   the pane row for exactly this reason.

The canonical background pattern:

```rust
let store = AppState::store(cx);
let generation = self.generation;              // drop stale results
cx.spawn(async move |this, cx| {
    let rows = cx
        .background_spawn(async move { store.list_threads(&query, &page) })
        .await;
    this.update(cx, |this, cx| {
        if this.generation != generation { return; }
        // apply, then
        cx.notify();
    })
    .ok();                                     // the view may be gone
})
.detach();                                     // or keep the Task to cancel on drop
```

Dropping a `Task` cancels it; `.detach()` lets it finish. Keep the task in a
field when a newer request should replace an older one (`Reader`, `AiPanel`).

## 4. State: reading it and changing it

```rust
use crate::state::{AppState, Mailbox, MailboxEvent, ThreadOp};

let mailbox: Entity<Mailbox> = AppState::mailbox(cx);
let store   = AppState::store(cx);      // Arc<dyn MailStore>
let service = AppState::service(cx);    // Arc<dyn MailService>
let ai      = AppState::ai(cx);         // Arc<dyn AiEngine>
let config  = &AppState::get(cx).config;
```

`Mailbox` holds what more than one pane needs. Read it in `render` with
`mailbox.read(cx)`:

| Read | Meaning |
|------|---------|
| `accounts()`, `account(id)`, `current_account()`, `default_account()` | accounts in sidebar order |
| `labels(account)`, `label(account, id)`, `label_counts(id)`, `inbox_unread(account)` | labels with cached counts |
| `shared_labels()`, `shared_label(id)`, `shared_label_of(account, label)`, `current_shared_label()` | shared labels in sidebar order, counts summed over their links |
| `query()`, `scope()`, `current_label_id()`, `title()` | what the list shows |
| `open_thread()` | the thread in the reader |
| `cursor()`, `selection()`, `is_selected(key)`, `action_targets()` | list cursor and checked threads |
| `sync_status(account)`, `sync_summary()`, `ai_status()`, `loading()` | background state |

Re-render when it changes, react to specific changes:

```rust
// in new():
self._subscriptions = vec![
    cx.observe(&mailbox, |_, _, cx| cx.notify()),
    cx.subscribe(&mailbox, |this, _, event: &MailboxEvent, cx| match event {
        MailboxEvent::QueryChanged => this.reload(cx),
        MailboxEvent::ThreadsChanged(changes) => this.refresh(changes, cx),
        _ => {}
    }),
];
```

`MailboxEvent`: `AccountsChanged`, `LabelsChanged(account)`,
`SharedLabelsChanged`, `QueryChanged`,
`OpenThreadChanged`, `SelectionChanged`, `ThreadsChanged(ChangeSet)`,
`SyncChanged(account)`, `AiStatusChanged`, and `Service(ServiceEvent)` for
everything else the service publishes (drafts, OAuth results, new mail).

Change it with `mailbox.update(cx, |m, cx| ..)`:

| Command | Effect |
|---------|--------|
| `go_to_label(id, cx)`, `go_to_shared_label(id, cx)`, `search(text, cx)`, `set_query(query, cx)` | change the view (clears selection, closes the reader) |
| `set_scope(scope, cx)`, `switch_account(index, cx)`, `cycle_account(±1, cx)` | account scope |
| `set_open_thread(key, cx)`, `set_cursor(key, cx)`, `set_selection(keys, cx)`, `toggle_selected(key, cx)` | reader and selection |
| `dispatch(MailAction, cx)` | apply optimistically through the service, show a toast with Undo, push onto the undo stack |
| `dispatch_quiet(MailAction, cx)` | same without toast or undo (mark read on open) |
| `perform(ThreadOp, cx)` | archive / trash / spam / read / unread / toggle star / toggle important on `action_targets()` |
| `undo(cx)`, `sync_now()`, `reload_accounts(cx)`, `reload_labels(account, cx)`, `reload_shared_labels(cx)` | |

Things without a `Mailbox` command go straight to the service on the
background executor; the service publishes an event and `Mailbox` reloads
itself. That covers account tags (`service.update_account` with `alias`,
`color`, `notify` → `AccountsChanged`), labels (`create_label`,
`rename_label`, `set_label_color(.., ColorTarget::Local | Gmail)`,
`set_label_prefs`, `delete_label` → `LabelsChanged`) and shared labels
(`create_shared_label`, `promote_label_to_shared`, `link_shared_label`,
`unlink_shared_label`, `update_shared_label`, `reorder_shared_labels`,
`delete_shared_label`, `shared_label_suggestions`,
`accept_shared_label_suggestion` → `SharedLabelsChanged`). Apply or remove a
shared label on threads with
`mailbox.dispatch(MailAction::ModifySharedLabels { threads, add, remove }, cx)`.
`ServiceEvent::LabelIdAssigned` is handled in `Mailbox` (the current view
follows the new id); a view holding label ids of its own must follow it too.

Do not keep a second copy of this state in a view. View-local state (scroll
position, which page is loaded, the text in a field) stays in the view.

`persist::get(cx)` / `persist::update(cx, |s| ..)` is for small UI state that
should survive a restart; writes are coalesced and happen off the UI thread.

## 5. Adding a view

A view is an entity with a `Render` impl. If it takes keyboard input it also
owns a `FocusHandle` and implements `Focusable`.

```rust
pub struct LabelPicker {
    focus_handle: FocusHandle,
    mailbox: Entity<Mailbox>,
    selected: usize,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for LabelPicker {}
impl Focusable for LabelPicker {
    fn focus_handle(&self, _: &App) -> FocusHandle { self.focus_handle.clone() }
}

impl Render for LabelPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| { this.selected += 1; cx.notify(); }))
            .on_action(cx.listener(|this, _: &Confirm, _, cx| { this.apply(cx); cx.emit(DismissEvent); }))
            .child(ModalFrame::new().title("Label as…").width(px(420.)).child(/* rows */))
    }
}
```

**As an overlay** (palette, pickers, dialogs): add a variant to
`shell::OverlayKind`, then open it from a shell action handler:

```rust
.on_action(cx.listener(|this, _: &km::ApplyLabel, window, cx| {
    let view = cx.new(|cx| LabelPicker::new(window, cx));
    this.open_overlay(OverlayKind::LabelPicker, ModalPlacement::Top, view, window, cx);
}))
```

The shell focuses the view, draws the scrim, closes it on `escape`, on a
click outside, or when the view emits `DismissEvent`, and puts focus back
where it was. `ModalFrame` sets the `Modal` key context, where `up`/`down`
are `SelectNext`/`SelectPrev` and `enter` is `Confirm`. If the view contains
a `TextInput`, return the input's focus handle from `Focusable` and react to
`TextInputEvent::Submitted` for `enter`. To run an action after closing, emit
`DismissEvent` and then `window.defer(cx, |window, cx|
window.dispatch_action(action, cx))` (see `command_palette.rs`). A view may
intercept `Cancel` itself (the composer saves the draft first); call
`cx.propagate()` to let the shell handle it after all.

These actions currently show a "not available yet" toast from the shell
(`Shell::render`, "Entry points the feature owners still have to provide");
each handler is where the owner's view plugs in: `ApplyLabel` (`l`), `MoveTo`
(`v`), `GoToLabel` (`g l`), `AiSearch` (`cmd-shift-k`), `ManageLabels`
(`cmd-shift-l`), `NewLabel` (`cmd-shift-n`), `ManageSharedLabels`,
`NewSharedLabel`, `EditAccountTag`, `OpenMcpSettings`, `CopyMcpToken`,
`CopyMcpConfig`, `OpenNotificationSettings`, `ToggleQuietHours`,
`CopyLastCode` (`cmd-shift-v`). `ExpandItem` / `CollapseItem` (`→` / `←` in
the `Sidebar` context) are bound and have no handler yet: the sidebar owner
handles them in `Sidebar::render`.

**As a pane**: panes are created in `Shell::new` and laid out in
`Shell::render_panes`. Give the pane root `.key_context("MailNav YourPane")`
if single-letter shortcuts should work in it, add it to `shell::Pane` and to
`focused_pane` / `focus_pane`.

**Popovers** (menus anchored to a button): render
`popover(Anchor::TopLeft, popover_panel(cx).child(..))` as a child of the
trigger; close it from `.on_mouse_down_out(..)` and on `Cancel`.

## 6. Actions and keys

`keymap.rs` is the contract. An action is a unit struct; a shortcut is a row
in `default_shortcuts()`; a handler is `.on_action(cx.listener(..))` on an
element that is on the focus path.

Add an action:

```rust
// keymap.rs, inside actions!(rumomail, [ .. ])
SnoozeThread,
// keymap.rs, inside default_shortcuts()
shortcut!("h", LIST_OR_READER, SnoozeThread, "Snooze", Actions),
```

That one row binds the key, lists it in the `?` overlay and in the command
palette (with its shortcut hint). A command without a default key goes in
`keymap::palette_commands()` with `""` as its keys: it is listed in the
palette only (`keymap::all_commands()` is what the palette shows). Sections:
`Navigation`, `Actions`, `Compose`, `Labels`, `Ai`, `Integrations`,
`Application`. Use `shortcut!(alias ..)` for extra keys
that should not be listed twice. A test in `keymap.rs` fails on a duplicate
key in the same context.

Dispatch goes from the focused element up to the shell root, so:

* handle a pane-specific action in the pane (`ThreadList` handles
  `SelectNext`, `ToggleSelect`, …);
* handle an action that must work from several panes in the shell
  (`Archive`, `GoToInbox`, `Compose`, …); the shell's handlers are listed
  in `Shell::render`.

Key contexts (set with `.key_context("A B")` on the element that tracks
focus):

| Context | Where | Notes |
|---------|-------|-------|
| `RumoMail` | shell root | always on the path; `escape`, `cmd-z`, AI shortcuts |
| `MailNav` | sidebar, thread list, reader | all single-letter keys |
| `Sidebar`, `ThreadList`, `Reader` | the panes | `"ThreadList \|\| Reader"` for thread actions |
| `Modal` | `ModalFrame` | `up`/`down`/`enter` |
| `McpConfirm` | the MCP confirmation dialog (set it on the dialog root) | `cmd-enter` is `ApproveConfirmation`; do not make plain `enter` approve; `escape` (`Cancel`) denies |
| `Composer`, `AiPanel` | those views | |
| `TextInput`, `multiline` | every text field | editing keys; `enter` submits unless `multiline` |

Unmodified keys bound anywhere else would fire while typing; modified keys
(`cmd-k`) are bound with no context and work everywhere. Deeper contexts win,
so `cmd-z` is text undo inside a field and mail undo outside.

Multi-key sequences are plain bindings with a space: `"g i"`. GPUI holds the
first key for about a second; the shell shows it in the status bar
(`Shell::pending_keys`).

Trigger an action from a click with `.action(Box::new(Archive))` on `Button`
/ `IconButton`, or `window.dispatch_action(Box::new(Archive), cx)`. Show the
key next to a control with `keymap::display_keys("cmd-enter")` (`⌘↵`) or
`keymap::display_keys_for("rumomail::Archive")`.

## 7. Focus

* `Shell::focus_pane(Pane, window, cx)` / `Shell::focused_pane(window, cx)`.
* `tab` / `shift-tab` cycle Sidebar → ThreadList → Reader. The AI panel is
  outside the cycle (`tab` belongs to its text field): `cmd-j` enters and
  leaves it, `escape` returns to the list.
* `escape` in order: close the overlay, clear the selection, go back to the
  list, leave a search.
* Draw selection with `theme.selection` when the pane has focus and
  `theme.selection_inactive` when it does not (`ListRow::pane_focused`).
* Inside a form, `tab` / `shift-tab` move between text fields
  (`TextInput` is a tab stop).
* The keyboard always ends up in a pane. GPUI focuses the innermost
  focusable element under a mouse-down; outside the panes that would be the
  shell root, where no single-letter shortcut applies, so the root cancels
  its own focus-on-click (chrome clicks leave focus where it was). When
  focus is on nothing, on the root, or on an element that is no longer
  drawn (a closed picker, the inline reply), `Shell::restore_pane_focus`
  hands it back to the last pane: after such a frame, on window
  activation, and on GPUI's focus-lost event. A new view that closes
  itself needs no focus code of its own for this, but should still give
  focus back to where it came from.

## 8. Theme

Never hard-code a colour, a font size or a gap.

```rust
use crate::theme::{Theme, radius, space, text};
let theme = Theme::get(cx).clone();       // clone when you also need `cx` mutably
div().p(space::S3).gap(space::S2).rounded(radius::MD)
     .text_size(text::BASE).text_color(theme.text_muted).bg(theme.surface)
```

* Surfaces: `background` (reader), `surface` (list, cards), `sidebar`
  (chrome), `elevated` (modals, popovers), `surface_hover`, `surface_active`.
* Text: `text`, `text_muted`, `text_faint`, `text_on_accent`.
* Lines: `border`, `border_strong`, `border_focused`.
* Meaning: `accent`, `accent_subtle`, `danger`, `warning`, `success`, `star`.
* Accounts and labels: `theme.account_tag(&account)` is **the** account
  colour (the user's choice, else the palette slot) and must be used
  everywhere an account is identified by colour; show `account.tag()` where
  space is tight and `account.label()` where the address would otherwise
  go. `theme.label_color(&label)` is a label's colour (local override, else
  Gmail's; `None` = no colour). `theme::hex_color("#rrggbb")` converts any
  stored colour. `theme.account_color(index)` is only a decorative palette
  (correspondent avatars).
* Type scale `text::{XS 11, SM 12, BASE 13, BODY 14, LG 15, XL 19}`; spacing
  on a 4px grid `space::{S0_5 .. S8}`; radii `radius::{SM, MD, LG, XL, FULL}`.
* Metrics: `row_height` (54), `compact_row_height` (28), `control_height`
  (28), `titlebar_height`, `statusbar_height`.

The theme follows the system unless forced (`--dark`, Settings, `cmd-alt-t`);
`settings::set_theme_mode` changes and persists it. Check both modes.

## 9. Components

All in `crate::ui::components` (re-exported from the module root).

| Component | Use |
|-----------|-----|
| `Button::new(id, "Label")` | `.primary()` `.ghost()` `.danger()` `.small()` `.icon(IconName::X)` `.key("⌘↵")` `.tooltip(label, key)` `.selected(b)` `.disabled(b)` `.full_width()` `.on_click(..)` `.action(Box::new(A))` |
| `IconButton::new(id, IconName::X)` | `.tooltip(label, Some(key))` `.selected(b)` `.small()` `.color(c)` `.on_click(..)` `.action(..)` |
| `Icon::new(IconName::X)` | `.size(px)` `.color(c)`; 47 icons, one meaning each (A24: `Download` save attachment, `Printer`, `Folder`, `MoveTo` move to…, `PopOut`, `Filter` rules, `Bell`, `Canvas` briefing, `Link`, `AllMail`, `SharedLabel`, `Copy`; `Layers` is no longer reused for those), see `icon.rs` |
| `ListRow::new(id)` | `.selected(b)` `.pane_focused(b)` `.leading(el)` `.trailing(el)` `.height(px)` `.indent(px)` `.flush()` `.on_click(..)` + children |
| `Avatar::new(name)` | initials on a stable colour; `.size(px)` `.color(c)` |
| `Badge::new(text)` / `Badge::count(n)` | `.tone(BadgeTone::Accent)` |
| `Chip::new(text)` | label chip; `.color(c)` `.on_remove(..)` |
| `KeyHint::keys("cmd-k")` / `KeyHint::new("⌘K")` | key cap; `.subtle()` for inline hints |
| `tooltip::text(label, key)` | pass to any element's `.tooltip(..)` |
| `ModalFrame::new()` | `.title()` `.width()` `.max_height()` `.flush()` `.header(el)` `.footer(el)` + children |
| `popover(anchor, popover_panel(cx).child(..))` | floating menu |
| `toast::show(Toast::new("Archived").action("Undo", "z", Box::new(Undo)), cx)` | also `Toast::success/warning/error`, `.duration(..)`. Confirmations, notices and warnings are **one line on the left of the status bar** (icon, message, "Undo z"; a newer one replaces it; it clears on timeout or the next keystroke that runs an action). Only `Toast::error` floats (bottom left of the content, with a close button); the line floats too while a dialog's scrim covers the bar |
| `ScrollArea::new(id, &scroll_handle)` | vertical scrolling with an overlay scrollbar that is **hidden when idle** (fades in on any scroll or track hover, out ~1 s later; no layout space; no frames while idle); parent needs a definite height (`flex_1().min_h_0()`); `scroll::scroll_by(&handle, px)` for keys. Next to a `uniform_list`/`list`: `scroll::scrollbar(&handle, cx)` / `scroll::list_scrollbar(&state, cx)` (one call site per surface: the fade state is keyed by it) |
| `ListRow::selection_fill(false)` | the list draws one gliding highlight instead of per-row fills (palette) |
| `SplitPane::new(id, &split_state, FixedSide::Start, a, b)` | draggable divider; `SplitState::new(size, min, max)` lives in an entity |
| `PerfMonitor` | the `cmd-alt-p` overlay; owned by the shell |
| `ContextMenu::build(pos, window, cx, \|m\| m.item(MenuItem::new("Archive").icon(..).keys("e").action(..)))` | **(Round 4, A6)** right-click menu at the pointer: keyboard (`up`/`down`/`enter`/`escape`), shortcuts shown, read as a menu; choosing closes it, gives focus back and dispatches from there. Keep the entity while open, drop it on `DismissEvent` |
| `motion::Animated::new(v, SpringConfig::SNAPPY)` | **(Round 4)** a spring with its own clock: `.set_target(t, now)`, `if .advance(now, prefs.reduce_motion) { window.request_animation_frame() }`, `.value()`. See section 12 |
| `motion::Presence`, `motion::Pulse`, `motion::effects::{Sweep, GlassOverlay, StreamGlow}`, `motion::{Flourish, FlourishIcon}` | **(Round 4)** appear/disappear springs, one-shot timelines, the glass light, the AI-stream wash, action flourishes. See section 12 |
| `motion::IdleFade::SCROLLBAR` | **(Round 4)** the hidden-when-idle rule (what `ScrollArea` and `scroll::scrollbar` use; nothing else needs it) |
| `Icon::new(..).transformation(Transformation)` | scale/rotate/nudge/fade a glyph inside its box without layout change |
| `Toast::for_action(&action, text)`, `.flourish(Flourish::Copied)`, `.icon(IconName::X)` | **(Round 4, A14)** the action's own glyph and its tint (nothing plays) |

Long lists use `gpui::uniform_list` with fixed-height rows (see
`thread_list.rs`); the row builder must return `AnyElement` (edition 2024
lifetime capture). The scrollbar is an indicator: it cannot be dragged yet.

**Alignment (standing rule).** `Button`, `IconButton`, `ListRow`,
`KeyHint` and the context menu put every icon in a square box of its own
and centre icon, label and hint on the control's one centre line with flex
centring; feature code never nudges a glyph with margins. A layout test in
`components/button.rs` measures it (icon, label and hint centres within
0.5 px, light and dark; icon buttons as tall as text buttons). A new row
type gets the same: put `debug_selector`s on its parts and assert centres.

### Text input

```rust
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};

let input = cx.new(|cx| TextInput::single_line(window, cx).placeholder("Search mail"));
let body  = cx.new(|cx| TextInput::multi_line(window, cx).min_rows(8).max_height(px(320.)));
cx.subscribe_in(&input, window, |this, input, event: &TextInputEvent, window, cx| match event {
    TextInputEvent::Changed   => this.filter(input.read(cx).text(), cx),
    TextInputEvent::Submitted => this.confirm(window, cx),
    _ => {}
}).detach();

// render: the entity itself draws only text; TextField adds the chrome.
TextField::new(&self.input).label("To").icon(IconName::Search)
```

It handles the caret, mouse and keyboard selection (by grapheme and word),
IME composition, copy/cut/paste, undo/redo with word-level coalescing,
horizontal scrolling (single line) and wrapping with vertical scrolling
(multi line). `.masked()` hides the text and refuses copy. API: `text()`,
`set_text()`, `clear()`, `insert()`, `replace_range()`, `selection()`,
`set_selection()`, `select_all_text()`, `set_placeholder()`,
`set_disabled()`, `focus(window, cx)`. There is no rich text and no
per-range styling.

## 10. Performance

* `render` must be cheap: read state, build elements. No store calls, no
  sorting of large collections, no allocation proportional to the mailbox.
* Virtualise anything that can grow (`uniform_list`), page data by offset or
  cursor, keep stale data on screen while fresh data loads.
* Guard async results with a generation counter.
* Watch `cmd-alt-p` (or `--perf`): it shows the time to build and paint a
  frame (last / average / p95 / max) and frames per second, with a red bar
  for frames over the 8.3 ms budget. Debug builds are several times slower
  than release; judge budgets with `--release`.

## 11. Testing a view

Window-level tests use GPUI's test harness and the demo provider; see
`tests/shell.rs` for the full pattern.

```rust
#[gpui::test]
fn archive_from_the_list(cx: &mut TestAppContext) {
    let provider = DemoProvider::with_size(60);       // small and deterministic
    cx.update(|cx| {
        AppState::install(Services::from_demo(&provider, DemoAi::instant()), cx);
        app::init(&LaunchOptions::default(), cx);     // theme, keymaps, toasts
    });
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();                            // let background loads land

    cx.simulate_keystrokes("j e");
    cx.run_until_parked();
    // assert on the provider (what the service did) and on the views
}
```

* Install `AppState` **before** `app::init` to choose the data; `init` keeps
  it. `DemoProvider::empty()` gives the no-account state;
  `provider.publish(ServiceEvent::..)` simulates the service.
* `DemoAi::instant()` delivers its stream synchronously.
* Type text one key at a time (`cx.simulate_keystrokes("a")`); that goes
  through the keymap and the input handler like a real keyboard.
* Assert on behaviour, not on pixels; use `--screenshot` to look at pixels.
* Test-only state should not leak: nothing is written to disk unless
  `persist::install` was given a path (tests never do).

## 12. Motion

Owner: motion. Code: `ui/components/motion` (`mod.rs` springs and
timelines, `effects.rs` painters, `flourish.rs`, `palette.rs`). Contract:
ARCHITECTURE.md 21.5. The user asked for playful, glass-like GPU motion on
the command surface (section 0); these are the rules that keep it cheap.

**Rules.**
* *Decoration, never a gate.* State changes on the key press (the palette
  selection, the archived row); motion only draws the way there. Nothing
  waits for an animation, and a new target interrupts the old one
  mid-flight (springs keep their velocity).
* *Frames only while moving.* Call `window.request_animation_frame()` from
  `render` only while `Animated::advance`, `Pulse::active` or
  `IdleFade::animating` say so. A held state (the scrollbar's second of
  visibility) is one timer, never a frame loop. An idle window renders
  nothing; `--perf` must show no frames when nothing moves.
* *Reduce Motion* (`motion::prefs(cx).reduce_motion`): springs snap,
  `Pulse`s do not play (no sweeps, shimmers, flourishes), fades are
  instant. *Reduce Transparency* (`.reduce_transparency`): no sheen, rim
  light, sweep or shimmer; materials are flat and opaque.
* *Time* is `motion::now(cx)` (the executor clock: tests advance it with
  `cx.executor().advance_clock`). `RUMOMAIL_MOTION_SCALE=10` plays every
  animation ten times slower, for screen captures and judging feel.
* Per frame: a few float operations and a handful of quads. Animate
  opacity, `.relative().top(..)` offsets, widths and heights of small
  overlays, and icon `Transformation`s; never relayout a big pane per frame.

**Patterns.**

```rust
// A value that springs (a field of the view):
self.height.set_target(new_height, motion::now(cx));       // on change
// in render:
let prefs = motion::prefs(cx);
if self.height.advance(motion::now(cx), prefs.reduce_motion) {
    window.request_animation_frame();
}
div().h(px(self.height.value()))

// A one-shot decoration (a block arriving, a briefing refreshed):
self.sweep.play(motion::now(cx), prefs);                   // motion::effects::Sweep
div().relative().child(..).child(
    GlassOverlay::new(&theme, prefs, radius::PANEL).sweep(self.sweep.progress(now)))
// or on any surface: motion::effects::sweep(progress, Light::of(&theme).specular, radius, 0.18)

// Streamed AI text (AI panel, canvas agent blocks):
self.glow.note_len(text.len(), now, prefs);                // StreamGlow
block.when_some(self.glow.wash(&theme, now), |el, bg| el.bg(bg))

// Action feedback:
toast::show(Toast::for_action(&action, text), cx);         // glyph + tint, no motion
toast::show(Toast::success("Code copied").flourish(Flourish::Copied), cx);
FlourishIcon::new(Flourish::Star, self.star_pulse.progress(now))  // in place
```

A `RenderOnce` component keeps its motion in keyed element state
(`window.use_keyed_state(id, cx, ..)`, see `ModalFrame`): state lives while
the element is drawn in consecutive frames, so every opening animates.

**What uses it.** `ModalFrame` springs open (fade, rise, 97% → 100% width)
with the glass light and one specular sweep; the command palette drives
its frame from `motion::palette::PaletteMotion`: liquid open, a selection
highlight that glides between rows and shimmers where it lands, a height
that morphs to the results and a fresh sweep when the mode (`>`, `#`, `@`)
changes. Toasts only fade (110 ms, `theme::motion::FAST`; instant under
Reduce Motion): the status bar's line in and out, a floating error the
same; no slide, spring, sweep or flourish (action feedback must not pull
the eye off the mail). Context menus drop open from the pointer. Scrollbars follow the
idle rule. **Hooks for other owners:** canvas blocks and briefings
(`Sweep` + `GlassOverlay`, `StreamGlow` for agent output, `Presence` for
blocks appearing), the reader (a `Sweep` on a newly arrived message card,
`FlourishIcon` on its toolbar buttons), the AI panel (`StreamGlow`).

**Sliding panes.** The sidebar column and the assistant slide in and out
(`motion::slide`, drawn by `SplitPane::reveal`): the column's width rides
`SpringConfig::PANE` (k 640, c 46, ζ ≈ 0.91: 99% in ~225 ms, no visible
overshoot) while the pane's content stays laid out at full width, moves
with the edge 24 pt less than it (parallax), fades slightly and is
clipped, so its text never re-wraps; only the flexible pane beside it
(the reader, or the canvas) reflows. The edge carries the light: a
Gaussian drop shadow clipped to the content side and a rim with a soft
inner glow, both scaled by the edge's speed, plus one faint sweep across
the arriving pane driven by its progress. The sidebar button never
moves: it is pinned to the window just right of the traffic lights
(`chrome::sidebar_toggle`, drawn by the shell over the panes; at the panes'
12 pt inset in full screen and on Windows), so two clicks in one spot hide
and show the sidebar. The leading pane's room for the lights and that
button, and its Compose, narrow and fade as the column widens while the
strip's Compose fades in (`chrome::leading_controls`, `handover_opacity`),
unseen while it passes under the pinned button; only the Compose that stays
takes clicks, and a pane on its way out takes none. `PaneSlide::follow` slides only a change made while
nothing else about the layout changed (the user's toggle, from any button,
key or menu): the window opening, a restored layout, a live resize and a
narrow window re-arranging itself snap. Reduce Motion: instant, with a
140 ms fade-in of an arriving pane. To look at a slide frame by frame,
`RUMOMAIL_PANE_FREEZE=0.3` (screenshot builds only) holds every slide 30%
of the way along its course, at the spring's real speed there:
`--keys "cmd-ctrl-s cmd-ctrl-s"` shows the sidebar 30% open, `--keys
"cmd-j"` the assistant. `RUMOMAIL_PERF_SCENARIO=panes --perf-report 16`
toggles both (release, 1440x900: median 1.4 ms, p95 2.6, p99 4.2, none
over 16.7 ms).

**The Metal decision (A7).** The pinned GPUI exposes no custom shader or
backdrop hook: its scene is shadows (blurred, inset), quads with two-stop
linear gradients, paths, underlines, sprites, `surface`s (a
`CVPixelBuffer`) and native views, all rendered into one `CAMetalLayer`.
Everything above is built from those. True refraction or blur of the mail
*behind* a panel is out of reach: an AppKit view or layer is composited
either beneath GPUI's content (GPUI's `NativeView` is opaque and painted
under it) or above all of it (covering the panel's own text), and nothing
outside GPUI can read its drawable. A Metal pass presented through
`surface` composites correctly but could only draw procedural content the
gradient quads already draw, at the cost of a second command buffer and
an `IOSurface` per frame and new failure modes on resize, fullscreen,
Spaces and display changes. So no Metal layer was kept (none was built:
the z-order argument settles it before robustness does), and
`rumomail_platform::effects::available` stays `false`; see that module.
Floating glass stays opaque (`Theme::glass_panel`) and gets its glass
character from sheen, rim light, sweep and shadow.

**Measuring.** `--perf` (or `cmd-alt-p`) shows frame build times; judge
budgets with `--release`. `--perf-report <secs>` prints the distribution.
For idle cost, open the overlay, let everything settle, close it and watch
that the window stops drawing (Activity Monitor: ~0% CPU), or sample a
`--demo` instance with `top -l 4 -s 3 -pid <pid> -stats pid,cpu,idlew`:
the idle-wake-up count must stop growing once nothing moves. A focused
text field's caret blinks (about two redraws a second); that is the text
field's, not motion's.

To look at motion frame by frame without screen recording, stretch time
and take GPUI's own frame: `RUMOMAIL_MOTION_SCALE=3 rumomail --demo --data-dir
<scratch> --keys "cmd-k # i n" --screenshot out.png` captures the frame
about 720 ms after the last key, i.e. 240 ms into the animation at scale 3
(scale 1, 2, 6, 12 give 720, 360, 120, 60 ms). Use a build with
`--features screenshot`.

*Measured (round 4, release build, `--demo`, 1320x820, Apple silicon):*
`--perf-report 20` twice: median 1.5 / 2.3 ms, p99 3.2 / 5.6 ms, 2 and 3
frames over 8.3 ms of about 2,450 (the first frames of the window), none
over 16.7 ms. With the overlay on while the palette opens, glides, changes
mode (`#`) and closes: avg 3.5 ms, p95 5.5, max 5.7. Idle with nothing
open: no wake-ups after start-up (`idlew` flat); with the palette open
and settled: only the caret's. The sweep, glide, morph and toast motion
were checked from stretched-time frames in light and dark.

**The sweep's shape.** A sweep is a wide, soft halo with a narrow core
riding in its middle (`effects::paint_sweep`: four gradient quads; the
core is `SWEEP_CORE` of the halo's half-width and `SWEEP_CORE_GAIN`
brighter). The core is what makes it read as a glint on glass rather than
a fog passing over; peak light stays between 10% and 25% (tested) so text
under it stays readable while it passes.

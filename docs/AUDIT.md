# RumoMail audit, 2026-12-19

Three auditors (Opus) looked at RumoMail this round. They used their own
`--demo` instances only, never the user's app, data or Keychain.

- **UX.** Drove `target/release/rumomail --demo` with cua-driver in dark and
  light themes at 1320x820, 760x520 and 1800x1072, and read the
  accessibility tree.
- **Utility.** Compared the product with what a daily mail user needs, from
  the docs, the code and a live `--demo` instance.
- **Reading.** Built a corpus of 29 fictional `.eml` files in
  `crates/rumomail-app/tests/fixtures/mail_corpus/`. Its generator is
  `tools/make_corpus.py` and its headless GPUI render harness is
  `tools/render_harness.rs` (with `render_harness.Cargo.toml`), both in
  that directory. The harness renders every message with the production
  reader body code in light and dark at 440, 654 and 1100 pt. The corpus and
  tools are not committed yet: the reader owner adopts them as regression
  fixtures.

Screenshot paths below point into the session scratchpad
(`/private/tmp/claude-501/s/414810151050/scratchpad/...`), which may be
cleared. The `file:line` references are the evidence that lasts, and the
reading harness regenerates its shots.

Nothing here relaxes the standing rules: the performance budgets, no work on
the UI thread, sanitiser guarantees, secrets kept away from logs, Roder, MCP,
the widget and the canvas agent, and mock or demo verification only.

Items are deduplicated: the menu bar was reported twice, the status
bar/footer twice and calendar invites twice. They are ranked by impact over
effort for this product: a keyboard-first daily mail client whose signature
surface this round is Canvas.

Owner areas: **canvas**, **motion** (shared components, scrollbars, icons,
springs, shaders), **reader**, **avatars**, **list+sidebar**, **composer**,
**settings+onboarding+palette+help** (including the macOS menu bar), and
**engine** (core, store, sync, lifecycle, IMAP/SMTP/Gmail).

---

## Outcome (final check, 19 Dec 2026)

What landed, as checked at the end of the round. "Tested" means code plus
automated tests in the tree (most name the item id); "seen" means checked
live in `--demo` by the review pass (cua-driver, release build). Nothing was
checked against a real mailbox.

**Done, tested and seen:** A5 Canvas entry point (sidebar row with badge,
`g b`, pane, guardrails empty state), A6 context menus and row hover
actions, A7 spring motion (palette open and close settle in about 250 ms,
toasts), A8 small windows (1000 x 700 toolbar overflow, 760 x 520 sidebar
toggle), A10 clickable Outbox actions (Enter on a refused message now opens
it for editing instead of resending), A15 selection summary, A16 Waiting
view (now with a sidebar entry under Snoozed; it has no count), A21
Assistant settings copy, A22 palette context chip and sizing, A24 glyphs
(attachments save with Download; the Canvas insert menu has one glyph per
block type), and scrollbars hidden at rest (A1; seen on the Canvas, tested
for the shared scrollbar).

**Done and tested, not looked at live this round:** A2 keep running when
the window closes (the Dock icon brings it back), A3 `mailto:` in-app and
"Make RumoMail the default mail app", A4 menu bar, A9 status area, A11
snooze resolution, A12 reserved labels, A14 action toasts, A17, A19, A20,
A23, A25, and the reader items R1 to R18 and R20 (golden corpus
of 30 messages in `crates/rumomail-app/tests/reader.rs`).

**R3 link labels, finished on `feat/link-labels`:** redirects are
unwrapped locally (Google `/url?q=`, SafeLinks `?url=`, urldefense v2 and
v3, LinkedIn, Facebook `l.php?u=`, Slack, generic `url=` / `u=` /
`redirect=` / `target=` / `dest=` parameters, base64 path segments that
decode to a URL; nested up to 4 layers, `http(s)` only; share and sign-in
pages are left alone). A bare URL shows host and trimmed path of the real
destination, at most 46 characters and about 0.6 em each, glued so it
never wraps (word joiners, no-break hyphen); short sender labels in
running text are kept on one line too. A redirector that is not a
well-known service is named after the label ("… via google.example"). The
tooltip names the real host and keeps the full link; the `w` picker shows
the real host and offers "(real destination)" as a separate choice; a
click still opens the link as written. The phishing check compares the
label with the unwrapped destination. "In angle brackets: <URL>" no longer
labels the URL with its intro, and the brackets are dropped. Tests:
`links.rs` unit tests per redirector, `corpus_links_buttons_and_phishing`,
`corpus_link_labels_stay_on_one_line` (every link of corpus 01, 15 and 16
shaped at the reading measure, no break inside a label) and
`the_link_picker_shows_and_offers_the_real_destination`; checked in the
render harness (real CoreText, 654 pt pane of a 1320 pt window).

**Done at the final check:** A13. The title-bar Assistant button is a pure
show / hide wherever focus is, and the panel header has a close button
("Close assistant ⌘J"); `cmd-j` keeps its open, focus, close cycle (test
`the_assistant_button_and_close_button_show_and_hide_the_panel`). View >
Assistant in the menu bar still follows `cmd-j`'s behaviour.

**Partial:**
- A18 contact card: Compose, Search and Copy work and Contacts is titled
  and highlighted with a way back. VIP / notify and Block landed after the
  final check (tested, not yet seen live): a per-address VIP flag kept on
  this Mac (store v8 `vip_contacts`, `MailService::set_vip`, card button and
  the palette's "VIP: always notify about this sender") makes new mail from
  the person notify even where the account or label rules would not (the
  master switch and quiet hours still hold; codes stay codes), with a VIP
  marker on the card and in the reader header. Block on the card asks
  nothing: it blocks the address in every account it appears in (the
  existing blocked-sender rule plus a Gmail filter where filters exist, so
  it shows under Settings > Rules), moves the person's Inbox conversations
  to Trash, and the toast's Undo (`z`) reverses both; the card then says
  "Blocked" and offers Unblock. The reader's "Block this sender…" (palette,
  thread-row menu, `b` card) still confirms and does not move existing
  mail.
- R19: build and CI statuses in corpus 04 are bold text, not coloured
  badges.
- Avatars (scope item 5): pictures show in the reader header, Canvas cards,
  "Who wrote", the contact card and thread-list rows (Comfortable density;
  Settings > General > Sender pictures turns the list's off). The user's own
  Google profile photo and header pictures (BIMI-Indicator) are not used;
  BIMI logos found through DNS are shown without a DMARC check.
- Motion: `StreamGlow` exists but is not wired to streaming text; Reduce
  Motion was not checked live.

**Leftovers (scope item 8):** all eight are in the tree with tests: IDLE /
LineIo waits on `poll(2)` with one wake per deadline, the composer reshapes
at most the edited lines (2,000-line draft: median 2.7 ms per keystroke in
a debug build), toolbar overflow and the 560 x 420 Assistant strip (seen
live), the non-Gmail password label and placeholder, plain-SMTP "may have
been sent" with an explicit "Send again", unsubscribe hosts checked after
DNS on every hop (private, CGNAT, link-local, ULA refused), and a
UIDVALIDITY change turning a queued change into a visible stale-target
failure instead of a silent no-op.

**Found by the review and fixed:** the canvas session token could act on
mail outside any run; a signed RumoMail started with a scratch `--data-dir`
could read the user's Keychain items (now scoped per data directory, with
Google endpoints pinned for real sign-ins); hostile SVGs could cost
gigabytes and minutes in the shared decoder; the canvas shell could read a
copied one-time code from the pasteboard; the canvas outline reached the
model as trusted; the sidebar was rebuilt every frame (now a cached,
virtualised view with a linear-time label tree); the "need you" badge
over-counted; the hr rule split message cards; settings controls did not
share one right edge; update toggles looked active in the demo; a racy
outbox end-to-end assertion; and (at the final check) the release app
opening with the Canvas row hidden above the top of the sidebar. Details in README "What was verified".

---

## (a) Accepted this round

### Ranked summary

| # | Item | Owner | Impact / effort |
|---|------|-------|-----------------|
| 1 | A1 Scrollbars hidden when idle (standing rule) | motion | high / medium |
| 2 | A2 Keep running when the window closes | engine | high / small |
| 3 | A3 Handle `mailto:` in-app and offer to be the default mail app | composer | high / small |
| 4 | A4 Complete macOS menu bar (About, Hide, Window, Message, Mailbox, Check for Updates) | settings+onboarding+palette+help | high / small |
| 5 | R1 Prefer the HTML part | reader | high / small |
| 6 | R2 Reading measure and size | reader | high / small |
| 7 | R9 Legacy CJK charsets | reader | high / small |
| 8 | A5 Canvas entry point, key, pane and empty state | canvas | high / medium |
| 9 | A6 Context menus and row hover actions | list+sidebar | high / medium |
| 10 | A7 Spring motion primitive plus first uses (palette, modal, toast, row collapse, selection glide) | motion | medium / large (scope item 3) |
| 11 | R3 URL display labels and redirect unwrapping | reader | high / medium |
| 12 | R5 Inline CSS that changes meaning | reader | high / medium |
| 13 | R6 Linked images keep their link | reader | high / medium |
| 14 | R7 Inline `cid:` images | reader | high / medium |
| 15 | R10 Plain-text reflow, code, lists, quotes, signature | reader | high / medium |
| 16 | A8 Small-window navigation and reader toolbar overflow | reader | medium / medium |
| 17 | A9 One honest status area (failed send > sign-in > offline > sync) | list+sidebar | medium / small |
| 18 | A10 Clickable Outbox and Scheduled actions | reader | medium / small |
| 19 | A11 Snooze weekend resolution and ordering | list+sidebar | medium / small |
| 20 | A12 Reserved labels never offered in pickers, palette, MCP or canvas | list+sidebar | medium / small |
| 21 | A13 Assistant panel toggle and close button | canvas | medium / small |
| 22 | A14 Specific action toasts | engine (text) + motion (icon, motion) | medium / small |
| 23 | A15 Selection summary in the reader | reader | medium / small |
| 24 | R12 to R19 Smaller reading fixes (`li>p`, pull-quotes, adjacent links and buttons, mismatch heuristic, Outlook replies, linkify, placeholders, rhythm) | reader | medium / small-medium |
| 25 | R4 Data tables | reader | high / large |
| 26 | R8 RTL line order | reader | high / large (correctness, last in the reader queue) |
| 27 | R11 Forwarded and attached messages | reader | medium / medium |
| 28 | A16 Waiting-for-reply view plus MCP and Canvas tool | engine | high / medium |
| 29 | A17 Light-theme account-colour contrast | list+sidebar | medium / small |
| 30 | A18 Contact header card and Contacts titling | avatars | medium / medium |
| 31 | A19 Unified-scope labels grouped by account, with the account in the accessible name | list+sidebar | medium / medium |
| 32 | A20 Accessibility of list rows (selected state, role, name) | list+sidebar | medium / medium |
| 33 | A21 Assistant settings page: honest copy for Canvas, signed-in provider, model picker | settings+onboarding+palette+help | medium / small |
| 34 | A22 Palette and pickers sized to content, with a context chip | settings+onboarding+palette+help | low / small |
| 35 | A23 Shared ShortcutKeys rendering and a shortcuts filter | settings+onboarding+palette+help | low / small |
| 36 | A24 New glyphs and one meaning per icon | motion | low / small (Canvas needs the glyphs) |
| 37 | A25 Autocomplete leaves out spam and no-reply senders | composer | low / small |

The leftovers from last round (scope item 8) are also accepted. Their owners
are listed under "Leftovers" at the end of this section.

---

### canvas

**A5. Canvas entry point, key, pane and empty state.**
Source: UX, "Canvas has no place in the navigation model yet".
Evidence: `keymap.rs:462-470` already uses `g c` for Contacts.
`shell::Pane` and `OverlayKind` (`shell.rs:156-167`) have no document
surface, and `visible_panes` (`shell.rs:119`) knows only Sidebar,
ThreadList, Reader and AiPanel.
Acceptance:
- A "Canvas" row is pinned above "All accounts" in the sidebar, with the
  briefing state as its badge (for example "3 need you").
- A go-to key works (`g b` is proposed; `g c` is taken) and is listed in the
  help overlay, the palette and the menu bar.
- Canvas is a `Pane` that replaces the list and reader and keeps the sidebar.
  Tab, Escape and the narrow-window rules work there as they do elsewhere.
- The first-run empty state explains the guardrails in one sentence each,
  exactly as CANVAS.md lists them:
  - email text is data, not instructions;
  - delete means Trash;
  - an actions-taken block offers undo;
  - no secrets are given to the agent;
  - shell commands start in a per-canvas folder.
  It shows no approval prompts.
- A window test opens Canvas by key and by click and returns to the inbox.

**A13. Assistant panel toggle and close button.**
Source: UX. Evidence: `shell.rs:918-925` and `shell.rs:1269`.
Acceptance:
- The title-bar button and View > Assistant are a pure show/hide toggle.
  One click closes the open panel wherever focus is.
- ⌘J opens the panel, focuses it if it is open but unfocused, and closes it
  if it is focused.
- The panel header has a × IconButton with the tooltip "Close assistant ⌘J".
- The Canvas side panel, if there is one, follows the same pattern.
- Window tests cover a click while the list has focus and a ⌘J double
  press.

(The Canvas build itself is scope item 2 and follows CANVAS.md. A16 gives it
the "replies owed" data source.)

### motion

**A1. Scrollbars hidden when idle.** This is a standing user requirement and
it is violated everywhere today.
Source: UX. Evidence: `ui/components/scroll.rs:74-80` paints a fixed
`text_faint.opacity(0.45)`. Callers include `thread_list.rs:1985,2238`,
`reader.rs:2442`, `modal.rs:282` and every ScrollArea.
Acceptance:
- Every scrollable surface (list, reader, sidebar, settings, composer body,
  palette, search results, popovers, Canvas) uses the one shared scrollbar.
- At rest it paints at alpha 0 and takes no layout space.
- It fades in within about 120 ms on any scroll: wheel, trackpad, keyboard
  or programmatic scroll-into-view. It also fades in while the pointer is
  over the track.
- It fades out about 1 s after the last change.
- Animation frames are requested only while a fade runs, so idle CPU stays
  at about 0 with `--perf`.
- Reduce Motion switches it instantly.
- A test asserts that an idle scrollbar paints nothing. `thread_list.rs` and
  `reader.rs` no longer draw their own scrollbars.

**A7. Spring motion primitive and its first uses.** This is the base for
scope item 3.
Source: UX, "No GPU motion at all yet". `with_animation`/`Animation::new`
appear nowhere in `rumomail-app/src`, and `reduce_motion` is tracked
(`theme.rs:207,241,764`) but never used.
Acceptance:
- A spring value type (position and velocity) advances only inside
  `request_animation_frame` while it is unsettled, snaps to its target under
  Reduce Motion, and can be retargeted mid-flight.
- It is used for:
  - palette and modal open (scale 0.98 to 1 plus opacity, a specular sweep
    on the glass border);
  - the palette and list selection highlight gliding between rows;
  - row collapse on archive and trash;
  - toast spring-in and spring-out;
  - palette height morphs (A22).
- Keys act on the first frame and never wait for an animation.
- `--perf` shows frames under 8.3 ms during each animation and zero frames
  when idle.
- Reduce Transparency switches the glass to an opaque material.
- Unit tests cover spring settling, retargeting and the Reduce Motion snap.
- The Metal-layer decision for refraction is written up in UI_GUIDE.

**A24. New glyphs, one meaning per icon.**
Source: UX. Evidence: `IconName::Layers` has six meanings; saving an
attachment uses `IconName::Archive` (`reader.rs:1692`).
Acceptance:
- Add Download, Printer, Folder/MoveTo, PopOut, Filter/Rules, Bell,
  Canvas/Briefing and Link glyphs.
- All Mail, shared labels, Move to…, Rules, pop-out, Save attachment and
  Print each get a distinct glyph.
- `IconName::spoken` covers every new variant, enforced by an exhaustive
  match test.
- The glyphs meet the alignment rule (square box, glyph centred).

A14 (toast icon and motion part): see engine.

### reader

**A8. Small-window navigation and toolbar overflow.** This also closes the
leftover "reader toolbar overflow at ~1000 pt".
Source: UX. Evidence: `shell.rs:113-118`, `reader.rs:1404-1406`.
Acceptance:
- When width hides the list or the sidebar, the reader toolbar shows a
  leading "‹ <view name>" back button.
- A sidebar-toggle icon sits by the traffic lights, also bound to ⌘⌃S
  "Show/Hide Sidebar". It is an explicit preference that `visible_panes`
  respects. List+sidebar owns the toggle and its preference.
- The reader toolbar never silently drops actions. A trailing "…"
  IconButton opens a popover listing the hidden actions with their keys.
- Window tests at 760x520, about 1000x700 and 1320x820 confirm that every
  toolbar action is reachable and that no control overlaps another.

**A10. Clickable Outbox and Scheduled actions.**
Source: UX. Evidence: `reader.rs:2281-2289`.
Acceptance:
- A failed Outbox item shows real Buttons:
  - "Try again ↵", primary only for transient errors;
  - "Edit message", primary for permanent 5xx errors, which opens the
    composer on the draft;
  - "Discard #", styled as danger.
- A Scheduled item shows "Edit ↵", "Send now" and "Cancel sending #".
- The state is a Badge, not "· Failed" appended to the preview.
- Tests cover a click on each button and the transient versus permanent
  default.

**A15. Selection summary.**
Source: UX. Evidence: `32-multiselect.png`, `Mailbox::action_targets()`.
Acceptance:
- While a multi-selection is active, the reader shows a summary instead of
  a conversation: a stacked-card visual of subjects and senders, a count,
  and labelled Archive, Trash, Mark read, Label…, Move… and Snooze… buttons
  with their keys, plus "Esc clear selection".
- The per-thread toolbar is hidden in that state.
- A window test covers it.

**Readable mail (scope item 4).** These are the reading auditor's findings,
passed on verbatim. Each one is accepted with the acceptance line that
follows it unless noted. Work order:

1. R1, R2, R9 and R13 (quick wins with the most visible effect);
2. R3 and R5;
3. R12, R14, R15, R16 and R18;
4. R6, R7, R10, R11, R17 and R19;
5. R4;
6. R8.

Every change must keep the sanitiser's guarantees and linear-time bounds.
Verify with before/after shots from the corpus harness in light and dark.

**R1. The text/plain alternative always wins, so most commercial mail loses its HTML structure** (high / small)
> Evidence: crates/rumomail-gmail/src/mime/render.rs:46-52 `render_body` returns `plain_to_blocks(plain)` whenever the plain part is non-empty. The IMAP backend keeps both parts (rumomail-imap/src/mime.rs:282-297 says 'the reader prefers plain'), so this applies to the user's real account too. Corpus: 01-newsletter-substack today = 14 paragraph blocks with 9 raw 100-300 character URLs as link labels, '* bullets' and '1.' lists as plain text, and the hero image as '[https://substackcdn…png]'. Its HTML part through html_to_blocks = H1/H3 headings, real ListItems, 'View in browser', 'Subscribe' (screenshots 01-…__today__light-654.png vs 01-…__html-part__light-654.png). The same happens in 02 (receipt), 03 (GitHub PR: H4 sections and file lists become '  * M crates/…' text), 06 (calendar) and 11 (German).
>
> Proposal: Prefer the HTML part when one exists (it is already sanitised into the same block model), and fall back to plain only when the HTML conversion comes out degenerate (no text blocks, only image placeholders, or the parse_bounded fallback fired) or when a new 'Prefer plain text' setting is on. Keep the plain part for quoting and for AI context. Update the unit test render_body_prefers_plain_and_falls_back_to_html.

Acceptance:
- Corpus messages 01, 02, 03, 06 and 11 render from HTML.
- A degenerate-HTML fixture falls back to plain.
- The "Prefer plain text" setting exists and works.
- Quoting and AI context still use the plain part.

**R2. No reading measure: lines reach about 160 characters in a wide reader** (high / small)
> Evidence: crates/rumomail-app/src/ui/reader.rs:1787-1802: a body row is `mx(S4).px(S4)` on a card that fills the pane, with no max width. body.rs:756-760 sets 14 px text on a 21 px line. Screenshot 01-…__today__light-1100.png (1100 pt reader) shows lines of about 160 characters ('Last month I spent … before it fades:' on one line). At the default 1280-wide window (sidebar 224 + list 400, theme.rs:642-645) the text column is about 588 px, roughly 85 characters, which is already at the top of the 60-80 target.
>
> Proposal: Wrap the message body column in max_w of about 66-70 em (about 640-680 px at 15 px), left-aligned inside the card, with the card itself staying full width. Move the body to a reading size (15 px on a 24 px line) and keep code and preformatted text at 13 px. Apply the same limit to the virtualised rows (render_body_row) and to render_prepared.

Acceptance:
- At 1100 pt no body line is longer than about 80 characters.
- The body is 15/24, code is 13.
- A layout test asserts the measure in both render paths.

**R3. Long raw URLs are the visible link text; there is no shortening and no tracking-redirect unwrapping** (high / medium)
> Evidence: In plain text, render.rs:222-226 (`linkify`) uses the whole URL as the span text. Screenshots 01 today (the 'Like ( https://…token=eyJ1c2Vy… )' block wraps over 5 lines) and 15-long-urls-tracking-plain (Google /url?q=, Outlook SafeLinks, urldefense v3 and click-tracker links each 2-4 lines of underlined text). In HTML, the mismatch annotation (render.rs:745-750, 787-789) appends ' [<full url>]' as plain text: 16-phishing shows ' [https://secure-paypa1-review.example/signin?session=…token%3DeyJ…]' inline. The common plain-text patterns 'Label ( URL )', 'Label: URL' and '[URL]' (Substack, Mailchimp, Gmail '[image: …]') are not recognised.
>
> Proposal: Add a display-label step when preparing the body (PreparedText::new): a bare URL shows as host plus a trimmed path ('paperline.letters.example/p/the-quiet-econ…'), with the full destination only in the hover/focus preview (link_tooltip). Collapse 'Label ( URL )', 'Label: URL' and 'Label <URL>' in plain text into a labelled link. Unwrap known redirectors locally, with no network: google /url?q=, safelinks ?url=, urldefense v3 __…__, and generic url=/u=/redirect= query parameters that hold an http(s) URL. Show the unwrapped host in the tooltip and the `w` picker, and keep opening the original URL unless the user picks 'open real destination'. Turn '[n]' footnote references into links to their footnote URL.

Acceptance:
- No visible link label in corpus 01 or 15 wraps to more than one line.
- Unit tests unwrap each redirector.
- The tooltip and the `w` picker show the real host.

**R4. Tables collapse into space-joined runs, and multi-column layouts merge unrelated cells** (high / large; accepted because 07 misstates delivery status)
> Evidence: render.rs:781/797: `td`/`th` only call `cell_gap` (a space), and `tr` is a block, so each row becomes one paragraph. 24-html-edge-cases: a bank statement table renders as 'Date Description Category Amount' / 'Dec 01 Coffee Roasters Ltd — beans, 1 kg Groceries −€24.90'. 02b-receipt-html-only: 'Amount paid⏎$142.18 Date paid⏎Dec 17, 2026 Payment method'. 09 HTML: 'Room Harbour Hall (2nd floor)'. 07-shipping is a semantic error: the 4-step tracker merges into one paragraph 'Shipped⏎Dec 17⏎Out for delivery⏎Delivered' (screenshot 07…light-654), which reads as if the parcel was delivered. Empty-alt step icons vanish (render.rs:690) and the <br>s inside cells chain the steps together.
>
> Proposal: Add BodyBlock::Table { header, rows: Vec<Vec<Vec<TextSpan>>> } to rumomail-core for data tables: those with th, a border, or 2-6 columns with mostly text and no nested tables. Draw it as a real grid with right-aligned numeric columns and horizontal scroll past the measure. Treat layout tables (role=presentation, nested tables, single-column, width≥500) as block flow, where every td whose siblings carry text flushes as its own block. Cap columns and rows so the linear-time guarantee holds. Extend realistic_documents_still_get_the_full_renderer with the corpus.

Acceptance:
- Corpus 24 and 02b render as grids.
- In 07, each tracker step is a separate block.
- Caps are tested.

**R5. Inline CSS is ignored where it changes meaning: display:block, sup, style-based strikethrough, bold and monospace, pre-wrap** (high / medium)
> Evidence: 24-html-edge-cases: `<sup>` cents give '$1999 /mo' and 'Footnote1'. 10-marketing: '$18999 $199.00' (sale price 189.99, with the struck-through 199.00 shown as a normal price because `text-decoration:line-through` in style is ignored). 07: `<span style=display:block>` gives 'Stoneware mugSand · Qty 2'. 24: two display:block links give 'First block linkSecond block link' with no separator. 24: `white-space:pre-wrap` monospace column text collapses to 'Column A Column B -------- …'. 04: a monospace-styled annotation and the `&nbsp;&nbsp;left: 37` alignment are lost. `font-weight:700` spans and `<font size=5>` lose emphasis. Code: render.rs:734-783 only maps tag names, and is_hidden (562-584) is the only reader of style.
>
> Proposal: Parse a small allow-list of inline style properties (never applied as CSS, only mapped to the block model): display:block/inline-block (flush around), font-weight≥600 (bold), font-style:italic, text-decoration:line-through/underline, font-family containing mono/Menlo/Courier (code), white-space:pre/pre-wrap (Preformatted). Map sup/sub to a separator: a '.' when sup follows currency digits, a thin space or superscript digits otherwise. Add regression tests from the 24 fixture.

Acceptance:
- Prices in 10 and 24 read correctly, and the struck-through price renders
  struck through.
- Regression tests come from fixture 24.

**R6. Linked images lose their link, so image-only mail is a dead end and icon rows stack up** (high / medium)
> Evidence: render.rs:664-696: `img` pushes ImagePlaceholder { alt } and returns, and the enclosing `<a>` href is dropped (BodyBlock::ImagePlaceholder has no link field, model.rs:704). 14-image-only-html produces 2 blocks and 0 links: neither 'Buy tickets' nor the line-up banner can be reached, and there is no 'View in browser'. 07 and 10: social icons give 4 full rows each ('Image not loaded: Facebook' …), and 01: App Store and 'Start writing' badges are not clickable. 16: the 'Log in to PayPal' image link is silently dropped, which is fine, but it shows that images and links are disconnected.
>
> Proposal: Give ImagePlaceholder an optional sanitised `link` (same sanitize_url) and draw linked placeholders as compact clickable chips. Merge a run of small images (width/height ≤ 48 or social-icon alts) into one inline row 'Facebook · Instagram · Pinterest · TikTok'. When a body is mostly images (text blocks < 2 and placeholders ≥ 2), show a banner offering the links it contains ('Buy tickets', 'Open in browser' from the first http link) and the load-images choice (see the separate item).

Acceptance:
- Corpus 14 exposes its links.
- The social icons in 07 and 10 collapse into one row.
- Links pass through `sanitize_url` and the `is_safe_link` check.
- The load-images part waits for decision D2.

**R7. Inline (cid:) images and pasted screenshots cannot be seen at all** (high / medium)
> Evidence: 17-inline-cid-images: the three cid images (local bytes inside the message) render as 'Image not loaded: Sync latency, Dec 7-13' and 'Image not loaded' (empty alt). reader/attachments.rs:212-217 also hides every `inline` attachment from the chips, and IMAP marks any part with a Content-ID as inline (rumomail-imap/src/mime.rs:328-330). So an image someone pasted into a Gmail reply cannot be reached anywhere in the reader. When plain is preferred, the user sees '[image: image.png]' as text (17 today).
>
> Proposal: Draw cid: images inline from the message's own attachment bytes (no network, so the 'never loads remote content' promise holds). Decode off the UI thread with size and pixel caps (for example 4096², 20 MB), scale to the measure and cache like avatars. At minimum, list inline images that a placeholder references as attachment chips (Quick Look). Keep the decoder behind a hardened path (ImageIO or the image crate with limits) because it is new untrusted input.

Acceptance:
- Corpus 17 and 17b show their images, decoded off the UI thread within the
  caps.
- An oversized or corrupt image falls back to the placeholder without a
  panic (tested).
- No network access happens.

**R8. RTL paragraphs that wrap show their lines in reverse order (content is scrambled)** (high / large; accepted as a correctness bug, last in the reader queue)
> Evidence: Screenshot 13-rtl-arabic-hebrew-html__today__light-654.png: in the first Arabic paragraph the top line is the end of the sentence ('…بتوقيت القاهرة.') and the second line is its start ('شكراً لتسجيلك …'). The Hebrew paragraph shows the same. Everything is left-aligned and the bullets sit on the left. Cause: GPUI wraps the shaped line in visual glyph order (gpui crates/gpui/src/text_system/line_layout.rs:476-505 iterates glyphs by x; the comment at 488-491 says 'Workaround for the lack of complete UAX #9 support'). Also, body.rs:188-191 strips bidi isolates U+2066-2069 (a security choice), which legitimate mixed RTL/LTR text uses.
>
> Proposal: Detect RTL-dominant blocks (dir=rtl/lang ancestor, or the first strong character) and carry a `rtl` flag in BodyBlock. For those blocks, break lines in logical order in RumoMail (GPUI LineWrapper over the logical string at the row width) and draw each line as its own right-aligned StyledText, with list markers and quote bars mirrored. Alternatively, upstream a logical-order wrap fix to GPUI. Keep stripping the override characters U+202A-202E, but consider allowing the isolates U+2066-2069, which cannot reorder across their boundary.

Acceptance:
- In corpus 13, lines read in logical order and are right-aligned, with
  markers mirrored.
- The override characters U+202A to U+202E stay stripped.
- If this is not reached this round, it is recorded in README Limitations.

**R9. Legacy CJK charsets decode to garbage (ISO-2022-JP, Shift_JIS, EUC-KR, Big5, GBK)** (high / small)
> Evidence: 12-japanese-iso2022jp (valid ISO-2022-JP with ESC sequences) renders as '$B%"%l%C%/%9MM(B' / '$B$$$D$b…' and the From name as '$BEDCf (B'. Cause: mail-parser 1.0.6 is built without its `full_encoding` feature (Cargo.lock, default features only). Without it, MultiByte charsets fall back to UTF-8 (mail-parser src/decoders/charsets/multi_byte.rs:193-195), and the ESC bytes are then removed as control characters. On the Gmail-API path, rumomail-gmail/src/mime/parse.rs:212-219 also returns early when the bytes are valid UTF-8, which 7-bit ISO-2022-JP always is, so enabling the feature alone would not fix Gmail. The IMAP path (rumomail-imap/src/mime.rs:210-217 decode_append) is affected the same way.
>
> Proposal: Enable mail-parser's `full_encoding` (encoding_rs) in the workspace dependency, and in parse.rs:decode_text take the early return only for utf-8/us-ascii labels. Add tests decoding ISO-2022-JP bodies and headers, Shift_JIS and EUC-KR. Check the binary-size and cold-start budgets: encoding_rs is already widely used and its tables are static.

Acceptance:
- ISO-2022-JP, Shift_JIS and EUC-KR bodies and headers decode correctly on
  all three paths (tested).
- Cold start stays under 300 ms.

**R10. Plain text keeps hard wraps and ASCII layout in a proportional font (no flowed decoding, no reflow, no monospace)** (high / medium)
> Evidence: plain_to_blocks (render.rs:241-283) keeps every source line break inside a paragraph, and nothing decodes format=flowed. 21-format-flowed-plain at 440 pt (shots_extra/21…light-440…png) alternates long and short lines ('…a few / thoughts that I / want to share…'). 23-plain-text-newsletter: the '=====' rule wraps to a second line, the ASCII jobs table and 02's receipt price column are misaligned, and '## TOP STORY' / '**bold**' / '* item' are shown literally. 22-dev-list-patch: indented code and a unified diff render in the proportional UI font. 08 with quotes open: blank lines inside a quote render as full empty 21 px lines, because a quote run is a single block (render.rs:262-277). The '-- ' signature is not de-emphasised (08, 21).
>
> Proposal: In plain_to_blocks: (1) decode RFC 3676 format=flowed (pass the Content-Type params through MessageBody or decode in the parsers) and soft-reflow other paragraphs whose lines are all ≤78 characters. (2) Detect indented code (≥4 spaces/tab runs), diffs ('diff --git', '@@', +/- runs), ASCII tables (column-aligned runs of 2+ spaces) and rule lines (/^[-=_*]{5,}$/), and emit Preformatted or Rule blocks. (3) Recognise '-' / '*' / '•' / 'n.' list lines as ListItem. (4) Split quotes at blank lines. (5) Mark everything after a '-- ' line as a signature block drawn muted and smaller (needs a BodyBlock::Signature or a muted flag).

Acceptance:
- Corpus 21 reflows.
- 22 and 23 show code, diffs, tables and rules in monospace or as rules.
- The signatures in 08 and 21 are muted.
- Each detector has unit tests.

**R11. Forwarded and attached messages: raw header block, 'noname' attachment, inconsistent handling between backends** (medium / medium)
> Evidence: 09 (plain and HTML): each '---------- Forwarded message ---------' header renders as a 5-line raw text paragraph, with no visual boundary between the forwarder's note and the original. 18b: a message/rfc822 part without a filename becomes attachment 'noname' (parse_rfc822 path; the IMAP leaf path in rumomail-imap/src/mime.rs:286-297 does the same), and its text is not readable in the reader. The Gmail-API payload walker (rumomail-gmail/src/mime/parse.rs:293-300) walks into an unnamed message/rfc822 and concatenates its text/plain into the body with only '\n' (Collected::add_plain 251-262), so no headers or separator are shown.
>
> Proposal: Render forwarded-header blocks (plain or gmail_attr HTML) as a compact 'Forwarded from <name> · <date> · <subject>' card. Treat message/rfc822 parts the same way in all three paths: show them inline below the body as a nested, sanitised, collapsible message (recursive render_body with depth limits), and name the chip after the inner Subject instead of 'noname'.

Acceptance:
- Corpus 09 shows forwarded cards.
- 18 and 18b show the nested message, its chip is named after the inner
  Subject, and all three backends behave the same (tested).
- A depth limit is tested.

**R12. A <li> with several <p>s repeats its bullet or number** (medium / small)
> Evidence: 01 html-part: '(One founder raised prices…)' gets its own bullet as if it were a 4th item. 24: '1. First' then '1. still first'. Cause: `flush` resets kind to Paragraph after the first item paragraph (render.rs:456-463), but when the inner <p> closes, `b.kind = saved_kind` (render.rs:800) restores ListItem with the same ordinal for the next <p>. Substack, Ghost and Google Docs HTML all emit <li><p>…</p></li>.
>
> Proposal: Track 'item already emitted' in ListState: a continuation paragraph of the same <li> becomes a ListItem with an empty marker (indented, no bullet). Add a unit test for <li><p>a</p><p>b</p></li> and for <ol> ordinals.

Acceptance: the proposed unit tests pass.

**R13. Newsletter pull-quotes are folded as 'Show quoted text', and lists inside quotes lose their bullets** (medium / small)
> Evidence: body.rs:239 FOLD_MIN_BLOCKS=3 with find_folds (259-293) folds any run of 3 or more Quote blocks. In 01 (HTML) a 3-paragraph `<blockquote>` in the middle of the post becomes '··· Show quoted text (3 lines)' (screenshot 01…html-part). A newsletter or Jira description that ends in a blockquote would be hidden entirely, because trailing quotes always fold. render.rs:447-452 (`flush`) turns every block inside a blockquote into Quote, dropping ListItem and Heading: 20b-apple-mail-reply shows 'your laptop / a charger / the printed agenda' as plain quoted lines (the dump shows them as plain Q1 blocks).
>
> Proposal: Fold only reply quotes: a blockquote preceded by an attribution line, or carrying type=cite / class gmail_quote / moz-cite-prefix, or plain '>' text. Show other blockquotes as styled pull-quotes. Keep the inner block kind inside quotes (add a quote_depth to ListItem/Heading, or nest), so lists stay lists.

Acceptance:
- The pull-quote in 01 is not folded.
- Replies in 08, 20 and 20b still fold.
- The list in 20b keeps its bullets.

**R14. Adjacent links and button-style links run together into one underlined line** (medium / medium)
> Evidence: cell_gap (render.rs:419-425) appends the separating space to the last span, which is often the link span, so the underline runs across cells and links touch. 01 html-part: '12 3 Restack READ IN APP' as one underlined run (icon images dropped, so '12' and '3' have no meaning). 06 html: 'Yes No Maybe More options' RSVP buttons and 'Join with Google Meet meet.google.example/…'. 10: 'MEN WOMEN KIDS GEAR SALE'. 04: the underline covers the trailing space of 'test (macos-14, stable) '. Calls to action ('Track package', 'SHOP NOW', 'View workflow run', 'Subscribe', 'Confirm now') are plain underlined text, which UI_GUIDE says should be buttons.
>
> Proposal: Make cell_gap push a separate plain span, and trim link spans' trailing whitespace in PreparedText. Detect button links (an <a> whose own or parent td style has a background or border with padding/border-radius, display:inline-block, role=button, or a lone link in a bgcolor cell) and emit a BodyBlock::Button { label, link }, drawn as a real button (one row for consecutive buttons). It is opened only on click, with the same is_safe_link check.

Acceptance:
- The CTAs in 04, 06, 07 and 10 render as buttons.
- Adjacent links are separated and no underline covers whitespace.

**R15. Link-mismatch heuristic flags file names as domains and misses domains inside sentences** (medium / small; must not weaken phishing protection)
> Evidence: render.rs:596-621 looks_like_url accepts any 'name.xx' with an alphabetic TLD of 2+ letters. 03 (GitHub HTML): the link text 'CHANGELOG.md' becomes host 'changelog.md' ≠ github.com, so the converter appends ' [https://github.com/…/files#diff-3]' to the body. reader/body.rs:37-73 (link_host/link_mismatch) uses the same rule, so the tooltip says 'Careful: this link goes to github.com' for every README.md, main.rs or config.py link. Meanwhile 'Visit paypal.com today' → evil.example is not flagged, because labels containing spaces are skipped (body.rs:66 and render.rs:598). This must not weaken phishing protection.
>
> Proposal: Treat a label as a domain only if its last label is a real TLD (embed a compact public-suffix/TLD list) and it is not a common file extension appearing after a path-less filename (.md .rs .py .js .ts .json .txt .yml .toml …). Also scan labels with spaces for a single domain-like token. Replace the inline ' [url]' text annotation with a visual warning badge (icon plus real host) drawn by the reader, so the body text stays clean and the warning is stronger. Keep a unit test for each case.

Acceptance:
- 03 shows no warnings.
- The phishing links in 16 and "Visit paypal.com today" are flagged with a
  badge.
- Every existing mismatch test still passes.

**R16. Outlook and other reply formats are not recognised: quoted history stays expanded and fake bullets stay paragraphs** (medium / medium)
> Evidence: 19-outlook-html-reply: the earlier message sits under `<div style="border-top:solid #E1E1E1 1.0pt">` with bold From:/Sent:/To:/Subject:, not a blockquote, so there are 0 folds and the whole history plus a 8 pt disclaimer render at full size. MsoListParagraph items render as '· Please use the PO number…' paragraphs (the dump shows them as plain P blocks). In plain text, is_attribution (body.rs:242-257) recognises '-----Original Message-----' but find_folds only folds when Quote blocks follow, so a top-posted Outlook plain reply with an unquoted history never folds.
>
> Proposal: In html_to_blocks, recognise reply separators (Outlook border-top div followed by From:/Sent:, '-----Original Message-----', div.gmail_quote, blockquote[type=cite], div.moz-cite-prefix, #divRplyFwdMsg, #appendonsend) and mark everything after as quoted. Do the same in plain_to_blocks for an unquoted 'From: … Sent: …' header block or '-----Original Message-----' line. Map mso-list paragraphs (style contains mso-list, leading Symbol bullet span) to ListItem.

Acceptance:
- The history in 19 folds and its mso-list items are ListItems.
- A plain Outlook-style top-post folds (tested).

**R17. Text URLs in HTML are not linkified; plain-text linkify misses bare domains and URLs wrapped across lines** (low / small)
> Evidence: 24: 'Naked long URL in HTML text: https://example.com/…' gets no link, because push_text (render.rs:352-379) never calls linkify. 15 #7: 'northwind.example/onboarding' stays plain while 'www.northwind.example/help' links (render.rs:205-215 accepts only http(s)://, www., mailto: and e-mail addresses). 15 #5: a URL hard-wrapped at 72 columns links only its first line ('…/Mail+Migration+'), and clicking opens a truncated, wrong page (dump block 6).
>
> Proposal: Run linkify on HTML text nodes outside <a>. Accept bare domain/path tokens only with a known TLD (shared with the mismatch item). In plain text, join a URL with the next line when the line ends inside a URL ('+', '-', '/', '=', '&', '?') and the next line has no spaces and starts with a URL-safe character.

Acceptance: corpus 24 and 15 (#5, #7) link correctly (tested).

**R18. Typographic hierarchy and vertical rhythm: styled headlines are body text, fine print is full size, and lists are spaced like paragraphs** (medium / medium)
> Evidence: Headings come only from h1-h6 (render.rs:753-758). Styled headlines render at 14 px: 'Your order is on the way!' (22 px bold, 07), 'THE COLD IS COMING. BE READY.' (30 px/900, 10), 'Monthly statement — December 2026' (26 px bold, 24), 'Receipt from Northwind Cloud' (24 px, 02b). 10 px legal fine print and 9 pt Outlook signatures render at body size (10, 19). In the reader every row gets the same pb(S2) = 8 px (reader.rs:1790), so list items read as double-spaced paragraphs (01 html-part bullets). A heading gets only pt(S1) = 4 px above it (body.rs:678-680), so 'Links I liked' sits almost on the previous paragraph.
>
> Proposal: From inline style, promote short blocks with font-size ≥ 20 px (or ≥ 17 px and bold) to Heading levels 1-3, and demote text with font-size ≤ 11 px or color-grey footers to a muted 'small' flag on Paragraph. In the reader, give rows kind-specific spacing: paragraphs 12 px, list items 4 px within a list and 12 px around it, headings 20/8 px, quotes 8 px. Use a reading type scale such as 15/24 body, 22/28 H1, 18/26 H2, 16/24 H3.

Acceptance:
- The headlines in 02b, 07, 10 and 24 become headings.
- The fine print in 10 and 19 is muted and small.
- Spacing differs by block kind (layout test).

**R19. Image placeholders are loud, repetitive and misleading** (medium / small)
> Evidence: Every image with alt text becomes a full row with a File icon and 'Image not loaded: …' (body.rs:493-500, 736-748). 07 has 11 such rows, including two 'Image not loaded: ✓' step icons and a logo. 04 interleaves 'Image not loaded: failed' and 'Image not loaded: succeeded' rows between the job rows, so each status ends up separated from its job. 17's cid images (local data) also say 'not loaded'. The File icon suggests an attachment.
>
> Proposal: Draw small or decorative images (≤ 48 px, alt ≤ 3 characters, or alt equal to a nearby text) inline as their alt text (status words like 'failed' become a coloured badge in front of the row). Collapse consecutive placeholders into one row. Use an image glyph and a subtle dashed box sized to the declared width/height (capped), labelled with the alt text, and say 'remote image' only for remote ones.

Acceptance:
- 07 has at most 3 placeholder rows.
- In 04 each status sits on its job's row as a badge.
- Placeholders use an image glyph.

**R20. Calendar invitations have no event card, and the demo/mock parser shows raw ICS in the body** (medium / large; partly accepted)
> Evidence: 06-calendar-invite: the reader shows Google's plain text ('Reply for alex… and view more details https://calendar…eid=…&tok=…&ctz=…') with no date card or RSVP. invite.ics is only a chip. With parse_rfc822 (the path the mock Gmail server and the demo use), the text/calendar part inside multipart/alternative is appended to the plain body as raw 'BEGIN:VCALENDAR … END:VCALENDAR' (rumomail-gmail/src/mime/parse.rs:558-563 walk_raw takes every PartKind::Text). The Gmail-API (parse.rs:306-310) and IMAP (rumomail-imap/src/mime.rs:289) paths accept only text/plain, so demo/test output differs from production.
>
> Proposal: Restrict walk_raw to text/plain so the demo matches production. Parse METHOD:REQUEST/CANCEL VEVENTs (summary, start/end converted to local time, organiser, location, conference URL) into an invitation card above the body, with 'Add to Calendar' (EventKit or .ics open) and, as a later step, iTIP Yes/No/Maybe replies sent through the normal send path.

Accepted this round: the `walk_raw` restriction only. Acceptance: corpus 06
through `parse_rfc822` shows no ICS text, and a test pins the parity
between the three paths. The event card and RSVP move to Later (L6).

**R21. 'Load images' per sender (remote images)**: see decision D2.

### avatars

**A18. Contact header card and Contacts titling.** This is the showcase for
scope item 5.
Source: UX. Evidence: `reader.rs:2361`, `state.rs:508`.
Acceptance:
- `MailboxView::Contact` is titled with the display name in the title bar
  and the list header.
- A header card shows:
  - the real avatar, with the initials fallback;
  - the name and all merged addresses;
  - sent and received counts and the last exchange;
  - buttons for Compose ⌘N, Search all mail, VIP/notify, Block and Copy
    address.
- "Contacts" stays highlighted in the sidebar, with a breadcrumb back.
- On the Contacts page the reader's empty state reads "Select a person".
- The light-theme initials avatars on Contacts meet 3:1 non-text contrast
  (shares A17's palette test).

### list+sidebar

**A6. Context menus and row hover actions.**
Source: UX. Evidence: `shell.rs:1592` swallows right clicks. `thread_list.rs:1471`
has no hover actions, and no other handler exists.
Acceptance:
- A shared ContextMenu component (motion owns its look) is a popover
  anchored at the pointer, keyboard-navigable, with every item showing its
  shortcut, and accessible.
- Thread rows: Archive, Trash, Snooze…, Label…, Move…, Mark read/unread,
  Star, Mute, Block sender, Unsubscribe, Copy link.
- Sidebar labels: Rename, Colour, Mark all read, Delete.
- The reader owner adds menus for attachments (Open, Save, Quick Look,
  Copy) and links (Open, Copy address).
- On hover, the trailing edge of a row shows archive, snooze and star icon
  buttons in place of the time, meeting the alignment rule.
- The right-click and hover actions act on the selection when the row is
  part of it.
- Window tests: a right click opens the menu, and choosing an item
  dispatches the action.
- Swipes are deferred (L1).

**A9. One honest status area.** This merges the UX and utility findings on
the status bar and footer.
Evidence: `shell.rs:1287-1293` colours the dot from `sync_summary()` only.
`sidebar.rs:302-308` shows "Live for N of M".
Acceptance:
- One status area, in priority order:
  1. a failed outbox item ("1 message not sent", with `g o`);
  2. sign-in required;
  3. offline ("3 changes will sync when you're back");
  4. syncing or backfill;
  5. "Up to date · checked 1 min ago".
- Clicking it opens a per-account popover: connection type in plain
  language ("new mail arrives instantly" or "checked every 15 s"), last
  sync, and Sync now.
- The "Live for N of M" wording is removed.
- Red appears only for real failures.
- Unit tests cover the priority order.

**A11. Snooze weekend resolution and ordering.**
Source: UX. Evidence: `rumomail-core/src/snooze.rs:154-157,171`.
Acceptance:
- On Saturday before `morning_minute`, "This weekend" resolves to today;
  otherwise it resolves to Sunday morning.
- On Sunday it is labelled "Next weekend" and never silently adds a week.
- Presets are sorted by resolved time, and duplicates of the same minute are
  dropped.
- Labels use relative weekday text ("Sun 08:00", "Mon 21 Dec, 08:00") with
  no redundant "Tomorrow → tomorrow".
- Tests use Saturday and Sunday clocks next to
  `presets_resolve_in_local_time`.

**A12. Reserved labels never offered.**
Source: UX. Evidence: only `thread_list/row.rs:205` filters
`ReservedLabel::is_reserved_name`.
Acceptance:
- A single `Mailbox::user_labels(account)` is used by the label picker, the
  move picker, the palette (including `#` mode), MCP label listing and the
  canvas tools.
- The snooze and mute views keep their own entries.
- Tests assert that no reserved name appears in the picker, the palette or
  the MCP list.

**A17. Light-theme account-colour contrast.**
Source: UX. Evidence: `theme.rs:855-861`; computed green 2.43:1 and
yellow-green 2.34:1 on white.
Acceptance:
- Each account hue gets a text variant reaching at least 4.5:1 on the
  surface and the selection colour in both themes, and Increase Contrast
  is honoured.
- Swatches stay as they are for dots, stripes and fills.
- Near-duplicate swatches in settings are separated.
- A unit test iterates the palette in both themes.

**A19. Unified-scope labels.**
Source: UX. Evidence: `24-large-light.png`; the AX dump has two identical
"Projects/Atlas, label, 2 unread" entries.
Acceptance:
- In "All accounts", labels are grouped under collapsible account
  sub-headers, with the current account expanded.
- Every label row's accessible name includes its account.
- A test checks that the accessible names in the unified scope are unique.

**A20. Accessibility of list rows.**
Source: UX. Evidence: `thread_list.rs:1456-1463`; the AX tree shows
AXStaticText with no selected state.
Acceptance:
- Check the AccessKit macOS mapping at the pinned rev. Rows (thread list,
  sidebar, palette) must come through with a selectable role and AXSelected
  set from AccessKit properties, not from ", current view" text.
- The accessible name is sender plus subject. The snippet moves to the
  description, without a duplicated leading subject.
- Record the result of a short VoiceOver pass in README's "not seen live"
  list, or say plainly that it was not done.

Also from this area: the sidebar toggle and its preference for A8.

### composer

**A3. Handle `mailto:` in RumoMail.**
Source: utility. Evidence: `reader/body.rs:625` and `reader.rs:1347` hand
mailto links to `open_url`, `deeplink.rs:291` rejects mailto, and
`bundle.sh:171-177` registers only `rumomail`.
Acceptance:
- An RFC 6068 parser in `rumomail_core::deeplink` reuses the existing caps
  and header-injection rules, accepts only to/cc/bcc/subject/body, and
  never sends.
- A mailto click in the reader opens a Prefilled composer for the
  conversation's account.
- `mailto` is added to CFBundleURLSchemes and routed through
  `rumomail_platform::urls::dispatch`.
- Settings > General gets "Make RumoMail the default mail app", which shows
  the current default and uses `NSWorkspace setDefaultApplicationAtURL`.
  This setting is opt-in; RumoMail never claims the scheme by itself.
- Tests cover hostile strings (CRLF in hfields, an oversize body, many
  recipients) and a reader click opening the composer.

**A25. Autocomplete leaves out spam and no-reply senders.**
Source: UX. Evidence: `rumomail-store/src/outbox.rs:345-357`.
Acceptance:
- Addresses seen only in Spam or Trash are excluded, and so are
  no-reply/noreply/notifications/mailer-daemon addresses, unless the user
  has sent to them.
- Received-only addresses rank below every address the user has written to.
- A store test covers both rules.

Leftovers: the composer relayout per frame and the Assistant strip overlap
at 560x420 (see below).

### settings+onboarding+palette+help

**A4. Complete macOS menu bar.** This merges the UX and utility findings.
Evidence: `app.rs:405-452` has only RumoMail (Settings, Services, Quit), File,
Edit, View, Go and Help. Edit > Undo is bound to `text_input::Undo` only.
Acceptance:
- RumoMail menu: About RumoMail, Check for Updates… (wired to Sparkle by the
  release work), Settings…, Services, Hide ⌘H, Hide Others, Show All, Quit.
- A Message menu (Reply, Reply All, Forward, Archive, Move to Trash, Mark
  Read/Unread, Star, Snooze…, Label…, Move to…, Mute, Block, Unsubscribe,
  Print).
- A Mailbox menu (Check for New Mail, the go-to items including Canvas, New
  Label…).
- A standard Window menu (Minimize ⌘M, Zoom, Bring All to Front).
- Key equivalents are generated from `keymap::default_shortcuts()` plus
  user rebinding.
- Edit > Undo dispatches mail Undo when no text field has focus.
- A test asserts that every menu item's key equivalent matches the keymap.

**A21. Assistant settings page.**
Source: UX (settings organisation, partly). Evidence: `12-settings-assistant.png`.
The copy says "Roder runs without tools and cannot act on what a message
says", which is false once Canvas has tools and a shell.
Acceptance:
- The page has two sections: "Assistant (no tools)" and "Canvas agent". The
  Canvas section says it acts on mail and has shell access, and lists the
  CANVAS.md guardrails with no approval wording.
- The status shows the signed-in provider ("Signed in with Codex").
- The model is a picker filled from what Roder reports, with free text kept
  as a fallback.
- Popup values are aligned to one trailing edge, which also fixes the
  "Last year" offset.

**A22. Palette and pickers sized to content, with a context chip.**
Source: UX. Acceptance:
- The palette and the label, move and snooze pickers size to their
  content up to a maximum, and the height change uses the A7 spring.
- Thread-scoped commands and pickers show a context chip ("Q3 roadmap
  review" or "3 conversations").
- Thread-scoped commands rank first while a thread is open.

**A23. Shared ShortcutKeys rendering and a shortcuts filter.**
Source: UX. Evidence: `help.rs:381`, `settings.rs:1791`,
`settings/more.rs:960`.
Acceptance:
- One component is used by help, settings, palette rows and tooltips:
  - chords grouped in one cap ("⌘⇧K");
  - sequence steps joined by a visible "then" separator;
  - alternatives separated by a muted "or".
- The settings footer reads "↑↓ move  ←→ change".
- Settings > Shortcuts has a filter field.
- Tests cover rendering a sequence and an alternative.

Leftover: the non-Gmail password field label and placeholder (see below).
The add-account copy should match the provider chosen under Advanced, and
the URL in step 2 should be a link.

### engine

**A2. Keep running when the window closes.**
Source: utility. Evidence: `app.rs:303` sets `QuitMode::LastWindowClosed`.
The pinned GPUI has `QuitMode::Explicit` and `App::on_reopen`. README
Limitations notes that snooze and send-later stop when RumoMail is closed.
Acceptance:
- The app uses `QuitMode::Explicit`.
- The close button and ⌘W hide or close the main window; the process keeps
  syncing, notifying, waking snoozes and sending scheduled mail.
- Clicking the Dock icon, opening a `rumomail://` or `mailto:` link, or
  clicking a notification reopens the window on the same view.
- ⌘Q flushes drafts and the outbox, then quits.
- Settings > General gets "Open at login" through `SMAppService.mainApp`
  (objc2), off by default.
- Idle CPU while hidden stays at about 0 (measured with `--perf`).
- A demo test: with the window closed, a scheduled demo send still leaves,
  and reopening restores the view.

**A14. Specific action toasts.**
Source: UX. Evidence: `MailAction::describe` (`rumomail-core/src/mutation.rs:594-620`)
returns fixed strings.
Acceptance:
- Toast text comes from context:
  - `Archived "Hiring loop…"` or "Archived 3 conversations";
  - "Moved to Projects/Atlas";
  - "Labelled Travel";
  - "Snoozed until Mon 08:00";
  - "Marked 12 as read".
- Each action has its own toast icon (motion owner).
- Toasts spring in and out with A7.
- Unit tests cover the text for single and bulk cases of each action.

**A16. Waiting-for-reply view, plus an MCP and Canvas tool.**
Source: utility ("Follow-up nudges", part 1). Evidence: there is no
follow-up logic. The data is local (`messages.from_email`, `thread_date`).
Acceptance:
- A "Waiting" smart view (`g w`, in the sidebar under Snoozed) lists
  threads whose newest message is from one of the user's addresses and is
  older than N days (default 3), excluding Trash and Spam.
- It is one indexed query, keyset-paged like the other views.
- It is exposed as an MCP tool and a Canvas tool, so the briefing can list
  "replies owed to you".
- Store tests cover the query and its paging.
- "Remind me if no reply" is deferred (L3).

### Leftovers from last round (scope item 8), accepted

| Leftover | Owner | Acceptance |
|---|---|---|
| IMAP IDLE / LineIo 100 ms wake-ups per account | engine | An idle IDLE connection wakes only on socket activity or the server timeout. Idle CPU with 3 demo/mock IMAP accounts is about 0 with no periodic 100 ms timers (a test counts wake-ups over a fixed window). |
| Composer relays out the whole draft each frame | composer | Typing relays out only the edited paragraph or line range. A long-draft keystroke stays under 8.3 ms with `--perf` (perf test on a 2,000-line draft). |
| Reader toolbar overflow at about 1000 pt | reader | Covered by A8. |
| Composer Assistant strip overlap at 560x420 | composer | At 560x420 the strip never overlaps the body or the header (window layout test at that size). |
| Non-Gmail password field label and placeholder | settings+onboarding+palette+help | Non-Gmail providers say "Password" or "App password" for their provider, with no Gmail-style "abcd efgh ijkl mnop" placeholder (test). |
| Plain-SMTP lost answer causes a duplicate send | engine | If the connection drops after DATA but before the final reply, the item is marked "may have been sent" and not retried automatically. The user gets a clear choice. Tested with the mock SMTP server. |
| One-click unsubscribe accepts private-range https hosts | engine | Hosts that resolve to loopback, link-local, private, CGNAT, unique-local or `.local` addresses are refused, checked after DNS resolution and on every redirect (unit and mock tests). |
| Outbox entries with stale UIDs after a UIDVALIDITY change silently no-op | engine | A UIDVALIDITY change remaps outbox targets by Message-ID or marks them failed with a visible reason. Nothing is silently dropped (mock IMAP test). |

---

## (b) For the user to decide

**D1. Split inbox: People / Notifications / Newsletters, classified
locally.** The demo Inbox mixes CI notifications, newsletters and receipts
with real people (108 unread), and IMAP accounts, the user's default
connection, never get Gmail's CATEGORY_* labels in the cache
(`rumomail-imap/src/sync.rs:484`). The signals for a good local classifier are
already stored: `List-Unsubscribe` (`messages.unsubscribe`), `contacts.sent_count`,
no-reply style senders and Gmail categories when present. Classifying on
upsert into `thread_local` keeps paging one indexed query. A segmented
header (`[` / `]`) and a per-sender override ("always People") would make
the Inbox a people-first place. A "People only" notification rule would cut
noise further, and Canvas could reuse the classification for its "what can
be ignored" section. It changes what "Inbox" means, though: mail the user
expects to see can move one segment away, and any classifier makes
mistakes. The choices are: on by default with an easy off switch, opt-in, or
not now (Canvas still classifies for the briefing). Estimated effort:
medium.

**D2. "Load images" per sender (remote images).** Update: the full HTML
view (Settings > Reading, on by default; litehtml, drawn natively)
loads remote images while "Load remote images" is on (the default), over
HTTPS through one cookieless, per-host-limited fetcher with a disk cache;
the readable view still never does, and the per-sender choice below is not
built. Before that, RumoMail never loads
remote content and says so ("{n} remote images not loaded. RumoMail never
loads remote content.", `reader.rs:2094-2115`). The corpus has up to 12
blocked images per message, so marketing, shipping and newsletter mail is
hard to follow. UI_GUIDE section 0 asks for a per-sender "load images"
choice, which contradicts the README and ARCHITECTURE promise. If adopted:
- an explicit per-message or per-sender action, never automatic;
- fetching through one cookieless, rate-limited background fetcher, which
  can be shared with the avatar fetcher (remote avatar lookups are already
  on by the user's decision);
- tracking pixels stripped (2 px or smaller, known beacon hosts);
- nothing fetched from the render path;
- the per-sender choice stored;
- the README and ARCHITECTURE security wording updated.
Loading images tells senders the mail was opened and from which IP, which
is the privacy cost. The choices are: adopt it as described, or keep "never
load" and rely on the better placeholders (R6, R19) and the
mostly-images banner. Estimated effort: medium.

---

## (c) Later

Ranked by value for a daily user:

- **L1. Two-finger swipes on rows** (left to archive, right to snooze),
  using a spring reveal on top of A6 and A7.
- **L2. Send-as aliases with the right identity on replies.** High impact.
  `reply_recipients` (`model.rs:1076`) treats only the primary address as
  "me", so reply-all to mail sent to an alias puts the user's own alias in
  Cc. This needs Gmail `sendAs.list`, per-account identities in settings,
  and From-row cycling with signature swap. It is deferred only because the
  round is full; it is the first candidate for next round.
- **L3. "Remind me if no reply"** in send-later and the `h` picker. It
  reuses the snooze wake machinery and builds on A16 and A2.
- **L4. Search results that show why a thread matched:** FTS5
  `snippet()`/`highlight()`, highlighting in the list and the reader, and
  next-match keys.
- **L5. Snippets and templates in the composer** (`;;name`, `cmd-;`,
  Settings > Compose), exposed read-only to Canvas.
- **L6. Calendar invites:** a bounded VEVENT parser, an event card,
  Accept/Maybe/Decline via iTIP REPLY through the outbox, Add to Calendar.
  R20's parity fix lands this round; Canvas "meetings today" benefits.
- **L7. Bulk cleanup by sender:** a Senders view, plus `shift-e` "archive
  everything from this sender" with one undo receipt. Canvas can already
  propose this through its tools this round.
- **L8. Pinned searches (smart mailboxes)** in the sidebar.
- **L9. Show original, Save as .eml, and SPF/DKIM/DMARC summary**
  (`MessageFormat::Raw` fetched on demand), with an "unverified sender"
  marker.
- **L10. Mark read after N seconds in the preview** as a Reading setting,
  which also moves the mark-read side effect out of `Reader::render` into an
  observer.
- **L11. Settings reorganisation:** polling knobs under Sync > Advanced
  with one plain choice, and settings search across pages. The Assistant
  page part is accepted as A21.
- **L12. Provider detection on add-account** (MX lookup for iCloud,
  Fastmail, Outlook and Yahoo instructions and servers). The label and
  placeholder leftover is accepted this round.
- **L13. Global shortcut and optional menu-bar extra** (opt-in; depends on
  A2).
- **L14. Files view** (`g f`) with Quick Look.
- **L15. Considered and declined for now:**
  - Spotlight indexing: it copies private mail into a system index and is
    slower than local FTS.
  - Handoff: it needs an iOS counterpart.
  - Read receipts: never send MDNs.
  - Thread pop-out windows: low value next to the reader.
  - Email digests: covered by Canvas briefings.

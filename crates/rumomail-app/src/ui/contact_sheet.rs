//! The contact sheet: one person's CRM record, opened from anywhere a
//! person is shown (the composer's To field and its chips, a conversation
//! row, the Contacts list, the contact card above a person's mail, the
//! reader's sender card) with **Contact Details…** (`cmd-shift-i`).
//!
//! ```text
//! ┌ Ada Lovelace ─────────────────────────────── VIP · Copy ┐
//! │ (avatar) ada@x.example · ada@old.example ×              │
//! │ 12 sent · 30 received · 8 conversations                 │
//! │ First mail 3 Mar 2024 · Replies in about 2 h            │
//! │ Name / Company / Title / Phone / Website / Tags         │
//! │ Notes (multi-line) · Add a note… (dated, saved at once) │
//! │ Fields: label = value rows, + Add field                 │
//! │ Merge another address into this contact  [   ] Merge    │
//! │ [x] Hide this address from suggestions                  │
//! ├─────────────────────────────────────────────────────────┤
//! │ Show Conversations            Cancel   Save ⌘↵          │
//! └─────────────────────────────────────────────────────────┘
//! ```
//!
//! It floats above everything, the composer included (it is not one of the
//! shell's overlays, which replace each other): [`open`] shows it, the
//! shell draws it with [`layer`], and closing gives the keyboard back to
//! where it was. Reads and writes run on the background executor; every
//! write goes through `MailService` (which announces `ContactsChanged`, so
//! the lists and cards refresh). Everything here is the user's own data,
//! local to this Mac: nothing is sent to a mail server, and the name typed
//! here never goes into a message's headers.

use crate::format;
use crate::keymap::{Cancel, context};
use crate::state::AppState;
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::modal::modal_layer;
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Avatar, Badge, Button, IconName, ModalFrame, ModalPlacement};
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use gpui::{
    App, AppContext as _, ClipboardItem, Context, Deferred, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, FontWeight, Global, KeyDownEvent, ScrollHandle, SharedString,
    Subscription, Window, div, prelude::*, px,
};
use rumomail_avatars::AvatarSlot;
use rumomail_core::Timestamp;
use rumomail_core::contacts::{Contact, ContactField, ContactMeta, ContactStats, normalize_email};
use rumomail_core::query::AccountScope;

/// Which part of the sheet takes the keyboard when it opens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Start {
    /// The name field ("Contact Details…", "Edit Details…").
    #[default]
    Details,
    /// The quick note ("Add Note…").
    Note,
    /// The merge field ("Merge with…").
    Merge,
}

// ---------------------------------------------------------------------------
// The host: which sheet is open, drawn by the shell
// ---------------------------------------------------------------------------

struct Open {
    sheet: Entity<ContactSheet>,
    previous: Option<FocusHandle>,
    _dismiss: Subscription,
}

/// Holds the open sheet (one at a time). A global entity: the shell
/// observes it to redraw.
#[derive(Default)]
pub struct SheetHost {
    open: Option<Open>,
}

struct GlobalHost(Entity<SheetHost>);
impl Global for GlobalHost {}

impl SheetHost {
    /// The app's host, created on first use.
    pub fn global(cx: &mut App) -> Entity<SheetHost> {
        if let Some(host) = cx.try_global::<GlobalHost>() {
            return host.0.clone();
        }
        let host = cx.new(|_| SheetHost::default());
        cx.set_global(GlobalHost(host.clone()));
        host
    }

    fn try_global(cx: &App) -> Option<Entity<SheetHost>> {
        cx.try_global::<GlobalHost>().map(|host| host.0.clone())
    }

    /// The open sheet, if any (tests, the shell).
    pub fn sheet(&self) -> Option<&Entity<ContactSheet>> {
        self.open.as_ref().map(|open| &open.sheet)
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = self.open.take() {
            if let Some(previous) = open.previous {
                window.focus(&previous, cx);
            }
            cx.notify();
        }
    }
}

/// Show the sheet of `email` (replacing an open one). `name` is the name
/// the caller shows for the person, used until the record has loaded.
pub fn open(email: &str, name: Option<&str>, start: Start, window: &mut Window, cx: &mut App) {
    let email = normalize_email(email);
    if email.is_empty() {
        return;
    }
    let host = SheetHost::global(cx);
    let previous = host
        .read(cx)
        .open
        .as_ref()
        .and_then(|open| open.previous.clone())
        .or_else(|| window.focused(cx));
    let name = name.map(str::to_owned);
    let sheet = cx.new(|cx| ContactSheet::new(email, name, start, window, cx));
    let dismiss = window.subscribe(&sheet, cx, {
        let host = host.clone();
        move |_, _: &DismissEvent, window, cx| {
            host.update(cx, |host, cx| host.close(window, cx));
        }
    });
    let focus = sheet.read(cx).first_focus(cx);
    window.focus(&focus, cx);
    host.update(cx, |host, cx| {
        host.open = Some(Open {
            sheet,
            previous,
            _dismiss: dismiss,
        });
        cx.notify();
    });
}

/// Whether a sheet is open.
pub fn is_open(cx: &App) -> bool {
    SheetHost::try_global(cx).is_some_and(|host| host.read(cx).open.is_some())
}

/// The sheet's layer, for the shell to draw above its overlays (below the
/// toasts). A click on the scrim closes it, like `escape`.
pub fn layer(window: &Window, cx: &App) -> Option<Deferred> {
    let host = SheetHost::try_global(cx)?;
    let sheet = host.read(cx).open.as_ref()?.sheet.clone();
    let dismiss = sheet.clone();
    Some(modal_layer(
        ModalPlacement::Center,
        move |_, cx| dismiss.update(cx, |_, cx| cx.emit(DismissEvent)),
        sheet,
        window,
        cx,
    ))
}

// ---------------------------------------------------------------------------
// The sheet
// ---------------------------------------------------------------------------

/// What the sheet reads when it opens.
struct Loaded {
    /// Primary first, then the merged addresses.
    emails: Vec<String>,
    meta: Option<ContactMeta>,
    contact: Option<Contact>,
    stats: Option<ContactStats>,
    vip: bool,
}

fn load(email: &str, cx: &App) -> impl FnOnce() -> Loaded + Send + 'static {
    let store = AppState::store(cx);
    let email = email.to_owned();
    move || {
        let emails = store
            .contact_emails(&email)
            .unwrap_or_else(|_| vec![email.clone()]);
        let primary = emails.first().cloned().unwrap_or(email);
        Loaded {
            meta: store.get_contact_meta(&primary).ok().flatten(),
            contact: store
                .get_contact(AccountScope::All, &primary)
                .ok()
                .flatten(),
            stats: store.contact_stats(AccountScope::All, &primary).ok(),
            vip: store.is_vip(&primary).unwrap_or(false),
            emails,
        }
    }
}

/// A custom field's two inputs.
struct FieldRow {
    key: Entity<TextInput>,
    value: Entity<TextInput>,
}

pub struct ContactSheet {
    focus_handle: FocusHandle,
    /// The address asked for (normalised); the record is its primary's.
    email: String,
    primary: String,
    aliases: Vec<String>,
    name_hint: Option<String>,
    start: Start,
    loaded: bool,
    /// The stored record (an empty one until loaded or when there is none).
    meta: ContactMeta,
    contact: Option<Contact>,
    stats: Option<ContactStats>,
    vip: bool,
    hide: bool,
    busy: bool,
    error: Option<SharedString>,
    name: Entity<TextInput>,
    company: Entity<TextInput>,
    title: Entity<TextInput>,
    phone: Entity<TextInput>,
    website: Entity<TextInput>,
    tags: Entity<TextInput>,
    notes: Entity<TextInput>,
    note: Entity<TextInput>,
    merge: Entity<TextInput>,
    fields: Vec<FieldRow>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for ContactSheet {}

impl Focusable for ContactSheet {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// `"a, b ,c"` -> `["a", "b", "c"]`.
fn split_tags(text: &str) -> Vec<String> {
    text.split([',', '\n'])
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

fn opt(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// "about 2 h", "about 3 days".
pub fn duration_text(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 90 * 60 {
        format!("about {} min", (secs / 60).max(1))
    } else if secs < 36 * 3_600 {
        format!("about {} h", (secs + 1_800) / 3_600)
    } else {
        let days = (secs + 43_200) / 86_400;
        format!("about {}", format::count_noun(days as u64, "day", "days"))
    }
}

/// The lines describing the correspondence, e.g. `["12 sent · 30
/// received · 8 conversations", "First mail 3 Mar 2024 · Last mail 2 Dec",
/// "They reply in about 2 h · you in about 5 h", "Files: 4 received
/// (3.2 MB) · 2 sent (120 KB)"]`. Empty when there was no mail.
pub fn stats_lines(stats: &ContactStats, now: Timestamp) -> Vec<String> {
    let mut lines = Vec::new();
    let mut counts = Vec::new();
    if stats.sent_messages > 0 {
        counts.push(format!("{} sent", stats.sent_messages));
    }
    if stats.received_messages > 0 {
        counts.push(format!("{} received", stats.received_messages));
    }
    if stats.threads > 0 {
        counts.push(format::count_noun(
            u64::from(stats.threads),
            "conversation",
            "conversations",
        ));
    }
    if !counts.is_empty() {
        lines.push(counts.join(" · "));
    }
    let mut dates = Vec::new();
    if let Some(first) = stats.first_contact {
        dates.push(format!("First mail {}", format::list_date(first, now)));
    }
    let last = stats.last_received.max(stats.last_sent);
    if let Some(last) = last {
        dates.push(format!("Last mail {}", format::list_date(last, now)));
    }
    if !dates.is_empty() {
        lines.push(dates.join(" · "));
    }
    let mut replies = Vec::new();
    if let Some(secs) = stats.their_reply_secs {
        replies.push(format!("They reply in {}", duration_text(secs)));
    }
    if let Some(secs) = stats.my_reply_secs {
        replies.push(if replies.is_empty() {
            format!("You reply in {}", duration_text(secs))
        } else {
            format!("you in {}", duration_text(secs))
        });
    }
    if !replies.is_empty() {
        lines.push(replies.join(" · "));
    }
    let mut files = Vec::new();
    if stats.attachments_received > 0 {
        files.push(format!(
            "{} received ({})",
            stats.attachments_received,
            format::file_size(stats.attachments_received_bytes)
        ));
    }
    if stats.attachments_sent > 0 {
        files.push(format!(
            "{} sent ({})",
            stats.attachments_sent,
            format::file_size(stats.attachments_sent_bytes)
        ));
    }
    if !files.is_empty() {
        lines.push(format!("Files: {}", files.join(" · ")));
    }
    lines
}

impl ContactSheet {
    fn new(
        email: String,
        name_hint: Option<String>,
        start: Start,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input =
            |placeholder: &str, label: &str, window: &mut Window, cx: &mut Context<Self>| {
                let (placeholder, label) = (placeholder.to_owned(), label.to_owned());
                cx.new(|cx| {
                    TextInput::single_line(window, cx)
                        .placeholder(placeholder)
                        .labelled(label)
                })
            };
        let name = input("Name you use for them", "Name", window, cx);
        let company = input("Company", "Company", window, cx);
        let title = input("Job title", "Title", window, cx);
        let phone = input("Phone", "Phone", window, cx);
        let website = input("Website", "Website", window, cx);
        let tags = input("investor, friend, …", "Tags (comma separated)", window, cx);
        let note = input(
            "Add a note: saved at once, with today's date",
            "Add a note",
            window,
            cx,
        );
        let merge = input("another@address.example", "Merge address", window, cx);
        let notes = cx.new(|cx| {
            TextInput::multi_line(window, cx)
                .placeholder("Notes: anything you want to remember")
                .labelled("Notes")
                .min_rows(4)
                .max_height(px(180.))
        });
        let subscriptions = vec![
            cx.subscribe_in(&note, window, |this, _, event, window, cx| {
                if *event == TextInputEvent::Submitted {
                    this.add_note(window, cx);
                }
            }),
            cx.subscribe_in(&merge, window, |this, _, event, window, cx| {
                if *event == TextInputEvent::Submitted {
                    this.merge(window, cx);
                }
            }),
        ];
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            primary: email.clone(),
            meta: ContactMeta::new(&email, Timestamp::ZERO),
            email,
            aliases: Vec::new(),
            name_hint,
            start,
            loaded: false,
            contact: None,
            stats: None,
            vip: false,
            hide: false,
            busy: false,
            error: None,
            name,
            company,
            title,
            phone,
            website,
            tags,
            notes,
            note,
            merge,
            fields: Vec::new(),
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        this.reload(window, cx);
        this
    }

    /// Where the keyboard goes when the sheet opens.
    fn first_focus(&self, cx: &App) -> FocusHandle {
        match self.start {
            Start::Details => self.name.focus_handle(cx),
            Start::Note => self.note.focus_handle(cx),
            Start::Merge => self.merge.focus_handle(cx),
        }
    }

    /// The address asked for.
    pub fn email(&self) -> &str {
        &self.email
    }

    /// The primary address (the record's key), once loaded.
    pub fn primary(&self) -> &str {
        &self.primary
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// What was stored (tests).
    pub fn meta(&self) -> &ContactMeta {
        &self.meta
    }

    /// The name shown in the title.
    fn display_name(&self) -> String {
        self.meta
            .display_name
            .clone()
            .or_else(|| self.contact.as_ref().and_then(|c| c.name.clone()))
            .or_else(|| self.name_hint.clone())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| self.primary.clone())
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let read = load(&self.email, cx);
        cx.spawn_in(window, async move |this, cx| {
            let loaded = cx.background_spawn(async move { read() }).await;
            this.update_in(cx, |this, window, cx| this.apply(loaded, window, cx))
                .ok();
        })
        .detach();
    }

    fn apply(&mut self, loaded: Loaded, window: &mut Window, cx: &mut Context<Self>) {
        let mut emails = loaded.emails.into_iter();
        self.primary = emails.next().unwrap_or_else(|| self.email.clone());
        self.aliases = emails.collect();
        self.meta = loaded
            .meta
            .unwrap_or_else(|| ContactMeta::new(&self.primary, Timestamp::ZERO));
        self.contact = loaded.contact;
        self.stats = loaded.stats;
        self.vip = loaded.vip;
        self.hide = self.meta.hide_from_suggestions;
        self.fill_inputs(window, cx);
        self.loaded = true;
        cx.notify();
    }

    /// Put the stored record into the form.
    fn fill_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let meta = self.meta.clone();
        let set = |input: &Entity<TextInput>, text: &str, cx: &mut Context<Self>| {
            input.update(cx, |input, cx| input.set_text(text, cx));
        };
        set(&self.name, meta.display_name.as_deref().unwrap_or(""), cx);
        set(&self.company, meta.company.as_deref().unwrap_or(""), cx);
        set(&self.title, meta.title.as_deref().unwrap_or(""), cx);
        set(&self.phone, meta.phone.as_deref().unwrap_or(""), cx);
        set(&self.website, meta.website.as_deref().unwrap_or(""), cx);
        set(&self.tags, &meta.tags.join(", "), cx);
        set(&self.notes, &meta.notes, cx);
        self.fields.clear();
        for field in &meta.fields {
            self.push_field(&field.key, &field.value, window, cx);
        }
    }

    fn push_field(&mut self, key: &str, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (key, value) = (key.to_owned(), value.to_owned());
        let key = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .placeholder("Label")
                .labelled("Field label")
                .with_text(key)
        });
        let value = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .placeholder("Value")
                .labelled("Field value")
                .with_text(value)
        });
        self.fields.push(FieldRow { key, value });
    }

    /// The record the form describes.
    pub fn form_meta(&self, cx: &App) -> ContactMeta {
        let text = |input: &Entity<TextInput>| input.read(cx).text().to_owned();
        ContactMeta {
            email: self.primary.clone(),
            display_name: opt(&text(&self.name)),
            company: opt(&text(&self.company)),
            title: opt(&text(&self.title)),
            phone: opt(&text(&self.phone)),
            website: opt(&text(&self.website)),
            notes: text(&self.notes),
            fields: self
                .fields
                .iter()
                .map(|row| ContactField {
                    key: text(&row.key),
                    value: text(&row.value),
                })
                .collect(),
            tags: split_tags(&text(&self.tags)),
            hide_from_suggestions: self.hide,
            created_at: self.meta.created_at,
            updated_at: self.meta.updated_at,
        }
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    /// Save the form (`cmd-enter`, Save) and close.
    pub fn save(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || !self.loaded {
            return;
        }
        let meta = self.form_meta(cx);
        if meta.exceeds_caps() {
            self.error = Some(
                format!(
                    "Too much to keep: notes up to {} characters, {} tags and {} fields.",
                    ContactMeta::MAX_NOTES,
                    ContactMeta::MAX_TAGS,
                    ContactMeta::MAX_FIELDS
                )
                .into(),
            );
            cx.notify();
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let service = AppState::service(cx);
        let who = self.display_name();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { service.update_contact_meta(&meta) })
                .await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(_) => {
                        toast::show(Toast::success(format!("Saved {who}")), cx);
                        this.close(cx);
                    }
                    Err(error) => {
                        this.error = Some(format!("Could not save: {error}").into());
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// `enter` in "Add a note": append a dated paragraph. Saved at once
    /// (`MailService::add_contact_note`) unless the notes above have
    /// unsaved edits, which the note joins (saved with the form).
    fn add_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.note.read(cx).text().trim().to_owned();
        if text.is_empty() || self.busy || !self.loaded {
            return;
        }
        self.note.update(cx, |input, cx| input.clear(cx));
        let notes_now = self.notes.read(cx).text().to_owned();
        if notes_now.trim() != self.meta.notes.trim() {
            let mut local = ContactMeta {
                notes: notes_now,
                ..ContactMeta::default()
            };
            local.append_note(&text, Timestamp::now());
            self.notes
                .update(cx, |input, cx| input.set_text(local.notes, cx));
            return;
        }
        self.busy = true;
        let service = AppState::service(cx);
        let email = self.primary.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { service.add_contact_note(&email, &text) })
                .await;
            this.update_in(cx, |this, _, cx| {
                this.busy = false;
                match result {
                    Ok(stored) => {
                        this.meta.notes = stored.notes.clone();
                        this.meta.created_at = stored.created_at;
                        this.notes
                            .update(cx, |input, cx| input.set_text(stored.notes, cx));
                        toast::show(Toast::success("Note added"), cx);
                    }
                    Err(error) => {
                        this.error = Some(format!("Could not add the note: {error}").into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Merge the typed address into this person.
    fn merge(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let alias = normalize_email(self.merge.read(cx).text());
        if alias.is_empty() || self.busy || !self.loaded {
            return;
        }
        if rumomail_core::Address::parse(&alias).is_none() {
            self.error = Some(format!("\"{alias}\" is not an e-mail address.").into());
            cx.notify();
            return;
        }
        self.busy = true;
        self.error = None;
        let service = AppState::service(cx);
        let primary = self.primary.clone();
        cx.spawn_in(window, async move |this, cx| {
            let target = alias.clone();
            let result = cx
                .background_spawn(async move { service.merge_contacts(&primary, &target) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(()) => {
                        this.merge.update(cx, |input, cx| input.clear(cx));
                        toast::show(
                            Toast::success(format!("{alias} is now an address of this contact")),
                            cx,
                        );
                        this.reload(window, cx);
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn unmerge(&mut self, alias: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        let service = AppState::service(cx);
        cx.spawn_in(window, async move |this, cx| {
            let target = alias.clone();
            let result = cx
                .background_spawn(async move { service.unmerge_contact(&target) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(_) => {
                        toast::show(
                            Toast::new(format!("{alias} is a contact of its own again")),
                            cx,
                        );
                        this.reload(window, cx);
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn toggle_vip(&mut self, cx: &mut Context<Self>) {
        let vip = !self.vip;
        self.vip = vip;
        let (email, name) = (self.primary.clone(), self.display_name());
        let views = crate::ui::thread_list::views::MailViews::global(cx);
        views.update(cx, |views, cx| views.set_vip(&email, &name, vip, cx));
        cx.notify();
    }

    fn show_conversations(&mut self, cx: &mut Context<Self>) {
        let (email, name) = (self.primary.clone(), self.display_name());
        crate::ui::thread_list::views::MailViews::leave(cx);
        crate::ui::thread_list::views::open_contact(
            &AppState::mailbox(cx),
            &email,
            Some(&name),
            cx,
        );
        self.close(cx);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keys = &event.keystroke;
        if keys.key == "enter" && keys.modifiers.platform {
            cx.stop_propagation();
            self.save(window, cx);
        }
    }
}

/// A labelled form row: the label in a fixed column, the field after it.
fn form_row(label: &'static str, field: impl IntoElement, theme: &Theme) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap(space::S3)
        .child(
            div()
                .flex_none()
                .w(px(76.))
                .text_size(text::SM)
                .text_color(theme.text_faint)
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(field))
}

fn section_title(title: &'static str, theme: &Theme) -> gpui::Div {
    div()
        .pt(space::S1)
        .text_size(text::XS)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.text_faint)
        .child(title.to_uppercase())
}

impl Render for ContactSheet {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let now = Timestamp::now();
        let name = self.display_name();
        let entity = cx.entity();
        // Behind the composer (or another overlay) the list is not visible:
        // the sheet does not offer to show it.
        let covered = window
            .root::<crate::ui::shell::Shell>()
            .flatten()
            .is_some_and(|shell| shell.read(cx).overlay().is_some());

        let addresses = std::iter::once((self.primary.clone(), false))
            .chain(self.aliases.iter().map(|a| (a.clone(), true)))
            .enumerate()
            .map(|(ix, (address, alias))| {
                let entity = entity.clone();
                let target = address.clone();
                div()
                    .flex()
                    .items_center()
                    .gap(space::S1)
                    .text_size(if alias { text::SM } else { text::BASE })
                    .text_color(if alias {
                        theme.text_faint
                    } else {
                        theme.text_muted
                    })
                    .child(div().min_w_0().truncate().child(address))
                    .when(alias, |el| {
                        el.child(
                            Button::new(("contact-sheet-unmerge", ix), "Unmerge")
                                .small()
                                .ghost()
                                .tooltip("Make this address a contact of its own again", None)
                                .on_click(move |_, window, cx| {
                                    let target = target.clone();
                                    entity.update(cx, |this, cx| this.unmerge(target, window, cx));
                                }),
                        )
                    })
            })
            .collect::<Vec<_>>();

        let stats = self
            .stats
            .as_ref()
            .map(|stats| stats_lines(stats, now))
            .unwrap_or_default();
        let empty_record = self.loaded && self.meta.is_empty();

        let header = div()
            .flex()
            .items_start()
            .gap(space::S3)
            .child(
                Avatar::new(name.clone())
                    .email(self.primary.clone())
                    .size(px(AvatarSlot::Contact.points() as f32))
                    .slot(AvatarSlot::Contact),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S2)
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(text::LG)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(name.clone()),
                            )
                            .when(self.vip, |el| {
                                el.child(crate::ui::components::avatar::VipMarker::new(
                                    "contact-sheet-vip-marker",
                                    "contact-sheet-vip-marker",
                                ))
                            }),
                    )
                    .children(addresses)
                    .children(stats.into_iter().enumerate().map(|(ix, line)| {
                        div()
                            .id(("contact-sheet-stat", ix))
                            .text_size(text::SM)
                            .text_color(theme.text_muted)
                            .child(line)
                    }))
                    .when(
                        self.loaded && self.stats.as_ref().is_some_and(|s| s.threads == 0),
                        |el| {
                            el.child(
                                div()
                                    .text_size(text::SM)
                                    .text_color(theme.text_faint)
                                    .child("No mail with them in the cache yet."),
                            )
                        },
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .gap(space::S1)
                    .child({
                        let entity = entity.clone();
                        Button::new(
                            "contact-sheet-vip",
                            if self.vip { "VIP" } else { "Make VIP" },
                        )
                        .small()
                        .icon(if self.vip {
                            IconName::StarFilled
                        } else {
                            IconName::Star
                        })
                        .selected(self.vip)
                        .tooltip("A VIP's new mail always notifies", None)
                        .on_click(move |_, _, cx| {
                            entity.update(cx, |this, cx| this.toggle_vip(cx));
                        })
                    })
                    .child({
                        let email = self.primary.clone();
                        Button::new("contact-sheet-copy", "Copy")
                            .small()
                            .icon(IconName::Copy)
                            .tooltip("Copy the address", None)
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(email.clone()));
                                toast::show(Toast::copied("Address copied"), cx);
                            })
                    }),
            );

        let fields = self.fields.iter().enumerate().map(|(ix, row)| {
            let entity = entity.clone();
            div()
                .flex()
                .items_center()
                .gap(space::S2)
                .child(
                    div()
                        .w(px(140.))
                        .flex_none()
                        .child(TextField::new(&row.key)),
                )
                .child(div().flex_1().min_w_0().child(TextField::new(&row.value)))
                .child(
                    crate::ui::components::IconButton::new(
                        ("contact-sheet-field-remove", ix),
                        IconName::Close,
                    )
                    .small()
                    .tooltip("Remove this field", None)
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |this, cx| {
                            if ix < this.fields.len() {
                                this.fields.remove(ix);
                                cx.notify();
                            }
                        });
                    }),
                )
        });

        let tags_now = split_tags(self.tags.read(cx).text());
        let body = div()
            .flex()
            .flex_col()
            .gap(space::S3)
            .child(header)
            .when(empty_record, |el| {
                el.child(
                    div()
                        .px(space::S3)
                        .py(space::S2)
                        .rounded(radius::MD)
                        .bg(theme.surface_hover)
                        .text_size(text::SM)
                        .text_color(theme.text_muted)
                        .child(
                            "No details yet: add a company, tags or a note. They stay on this Mac.",
                        ),
                )
            })
            .child(section_title("Details", &theme))
            .child(form_row("Name", TextField::new(&self.name), &theme))
            .child(form_row("Company", TextField::new(&self.company), &theme))
            .child(form_row("Title", TextField::new(&self.title), &theme))
            .child(form_row("Phone", TextField::new(&self.phone), &theme))
            .child(form_row("Website", TextField::new(&self.website), &theme))
            .child(form_row("Tags", TextField::new(&self.tags), &theme))
            .when(!tags_now.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(space::S1)
                        .pl(px(88.))
                        .children(tags_now.into_iter().map(Badge::new)),
                )
            })
            .child(section_title("Notes", &theme))
            .child(TextField::new(&self.notes))
            .child(TextField::new(&self.note).icon(IconName::Plus))
            .child(section_title("Fields", &theme))
            .children(fields)
            .child({
                let entity = entity.clone();
                div().flex().child(
                    Button::new("contact-sheet-add-field", "Add Field")
                        .small()
                        .ghost()
                        .icon(IconName::Plus)
                        .on_click(move |_, window, cx| {
                            entity.update(cx, |this, cx| {
                                if this.fields.len() < ContactMeta::MAX_FIELDS {
                                    this.push_field("", "", window, cx);
                                    let focus = this.fields.last().map(|r| r.key.focus_handle(cx));
                                    if let Some(focus) = focus {
                                        window.focus(&focus, cx);
                                    }
                                    cx.notify();
                                }
                            });
                        }),
                )
            })
            .child(section_title("Addresses", &theme))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(TextField::new(&self.merge).label("Merge")),
                    )
                    .child({
                        let entity = entity.clone();
                        Button::new("contact-sheet-merge", "Merge")
                            .small()
                            .tooltip(
                                "Make another address of the same person part of this contact",
                                None,
                            )
                            .on_click(move |_, window, cx| {
                                entity.update(cx, |this, cx| this.merge(window, cx));
                            })
                    }),
            )
            .child({
                let entity = entity.clone();
                let label = if self.aliases.is_empty() {
                    "Hide this address from suggestions"
                } else {
                    "Hide the main address from suggestions"
                };
                div().flex().child(
                    Button::new("contact-sheet-hide", label)
                        .small()
                        .ghost()
                        .icon(if self.hide {
                            IconName::Check
                        } else {
                            IconName::Dot
                        })
                        .selected(self.hide)
                        .tooltip(
                            "Not offered when you type in To, Cc or Bcc (saved with the form)",
                            None,
                        )
                        .on_click(move |_, _, cx| {
                            entity.update(cx, |this, cx| {
                                this.hide = !this.hide;
                                cx.notify();
                            });
                        }),
                )
            })
            .child(
                div()
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child(
                        "Counts leave out Trash, Spam and drafts. What you write here stays on \
                         this Mac and is never sent with your mail.",
                    ),
            )
            .when_some(self.error.clone(), |el, error| {
                el.child(
                    div()
                        .text_size(text::SM)
                        .text_color(theme.danger)
                        .child(error),
                )
            });

        let footer = div()
            .flex()
            .w_full()
            .items_center()
            .justify_between()
            .child(div().when(!covered, |el| {
                let entity = entity.clone();
                el.child(
                    Button::new("contact-sheet-conversations", "Show Conversations")
                        .small()
                        .icon(IconName::Mail)
                        .tooltip("List every conversation with them", None)
                        .on_click(move |_, _, cx| {
                            entity.update(cx, |this, cx| this.show_conversations(cx));
                        }),
                )
            }))
            .child(
                div()
                    .flex()
                    .gap(space::S2)
                    .child({
                        let entity = entity.clone();
                        Button::new("contact-sheet-cancel", "Cancel")
                            .small()
                            .key("esc")
                            .on_click(move |_, _, cx| entity.update(cx, |this, cx| this.close(cx)))
                    })
                    .child({
                        let entity = entity.clone();
                        Button::new("contact-sheet-save", "Save")
                            .small()
                            .primary()
                            .key("⌘↵")
                            .disabled(self.busy || !self.loaded)
                            .on_click(move |_, window, cx| {
                                entity.update(cx, |this, cx| this.save(window, cx));
                            })
                    }),
            );

        div()
            .id("contact-sheet")
            .key_context(context::MODAL)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Cancel, _, cx| this.close(cx)))
            .on_key_down(cx.listener(Self::on_key_down))
            .child(
                ModalFrame::new()
                    .label(format!("Contact details: {name}"))
                    .width(px(600.))
                    .scroll(&self.scroll)
                    .footer(footer)
                    .child(body),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_split_on_commas_and_lines() {
        assert_eq!(
            split_tags(" investor, friend ,,\nboard "),
            ["investor", "friend", "board"]
        );
        assert!(split_tags(" , ").is_empty());
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration_text(30), "about 1 min");
        assert_eq!(duration_text(45 * 60), "about 45 min");
        assert_eq!(duration_text(2 * 3_600), "about 2 h");
        assert_eq!(duration_text(3 * 86_400), "about 3 days");
    }

    #[test]
    fn stats_lines_say_what_there_is() {
        let now = Timestamp::from_secs(1_800_000_000);
        assert!(stats_lines(&ContactStats::default(), now).is_empty());
        let stats = ContactStats {
            sent_messages: 12,
            received_messages: 30,
            threads: 8,
            their_reply_secs: Some(2 * 3_600),
            attachments_received: 4,
            attachments_received_bytes: 2_000_000,
            ..Default::default()
        };
        let lines = stats_lines(&stats, now);
        assert_eq!(lines[0], "12 sent · 30 received · 8 conversations");
        assert_eq!(lines[1], "They reply in about 2 h");
        assert!(lines[2].starts_with("Files: 4 received ("), "{lines:?}");
    }
}

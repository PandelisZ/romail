//! Command palette (`cmd-k`). Owner: palette agent.
//!
//! One field, one list, everything reachable from the keyboard:
//!
//! * **Commands**: every action registered in [`keymap::all_commands`] with
//!   its key hint, plus the AI commands that have no default key.
//! * **Go to label**: every label of every account (with the account tag)
//!   and every shared label.
//! * **Accounts**: switch to one account or to the unified view.
//! * **Recent threads**: the conversations opened most recently (falling
//!   back to the newest mail in the inbox), searchable by subject and sender.
//!
//! Matching is fuzzy ([`fuzzy`]): the characters typed must occur in order,
//! and prefixes, word starts and unbroken runs rank first; the matched
//! characters are highlighted. A leading `>` limits the list to commands,
//! `#` to labels, `@` to accounts. With an empty query the commands run most
//! recently and the recent threads come first.
//!
//! `up`/`down` move, `enter` runs, `escape` closes. A command is dispatched
//! after the palette has closed, from wherever focus returns to, so
//! "Archive" acts on the list the palette was opened from.
//!
//! Entry points: [`CommandPalette::new`] (`cmd-k`), [`CommandPalette::labels`]
//! (`g l`, see [`open_label_picker`]), [`recent::init`].

pub mod fuzzy;
pub mod recent;

use crate::format;
use crate::keymap::{self, AiAsk, AiTriage, Confirm, EffectiveShortcut, SelectNext, SelectPrev};
use crate::state::{AppState, Mailbox};
use crate::theme::{Theme, space, text};
use crate::ui::components::motion::{
    self as motion,
    palette::{PaletteInput, PaletteMotion},
};
use crate::ui::components::{
    Icon, IconName, KeyHint, ListRow, ModalFrame, ModalPlacement, ScrollArea,
};
use crate::ui::help::local::with_shell;
use crate::ui::search::SearchBar;
use crate::ui::search::highlight::{MatchStyle, styled};
use crate::ui::shell::{OverlayKind, Pane, Shell};
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use crate::ui::thread_list::reveal::RevealIn;
use gpui::{
    Action, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Hsla,
    ScrollHandle, SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use rumomail_core::mutation::MailAction;
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};
use rumomail_core::{
    AccountId, LabelId, SharedLabelId, ThreadKey, ThreadSummary, Timestamp, system_labels,
};
use std::ops::Range;

/// Rows drawn at most; the list is not virtualised, and nobody scrolls past
/// a few hundred matches instead of typing another letter. Large enough for
/// every command plus a mailbox's labels when nothing is typed.
pub const MAX_ROWS: usize = 240;
/// Recent threads offered.
pub const MAX_RECENT_THREADS: usize = 6;
const ROW_HEIGHT: f32 = 32.;

/// What the palette lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteScope {
    Everything,
    Commands,
    Labels,
    Accounts,
}

/// What running a row does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteTarget {
    /// Index into the registered commands.
    Command(usize),
    /// Index into [`EXTRA_COMMANDS`].
    Extra(usize),
    /// A label; `account: None` keeps the current scope (system labels).
    Label {
        account: Option<AccountId>,
        id: LabelId,
    },
    SharedLabel(SharedLabelId),
    Channel(rumomail_core::ChannelId),
    /// `None` is the unified view.
    Account(Option<AccountId>),
    Thread(ThreadKey),
    /// Switch to a colour theme by id.
    Theme(String),
    /// Jump into Settings > General on a specific appearance row (e.g. create
    /// a custom theme or pick a font) and activate it immediately.
    SettingsStart(crate::ui::settings::rows::RowId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Command,
    Label,
    Account,
    Thread,
}

/// One thing that can be listed.
#[derive(Clone, Debug)]
pub struct PaletteItem {
    pub target: PaletteTarget,
    pub title: String,
    /// Shown faint after the title, and searchable.
    pub detail: String,
    /// Display form of the shortcut, empty when there is none.
    pub keys: String,
    kind: Kind,
    icon: IconName,
    /// Account or label colour.
    color: Option<Hsla>,
    /// Shown first while the query is empty.
    recent: bool,
    /// A command that acts on the open conversation, while one is open:
    /// ranked first (A22).
    thread_scoped: bool,
}

/// A listed row: an item plus where the query matched its title.
#[derive(Clone, Debug)]
struct Row {
    item: usize,
    ranges: Vec<Range<usize>>,
}

type BuildAction = fn() -> Box<dyn Action>;

/// AI commands that are actions in the keymap but have no row there.
const EXTRA_COMMANDS: [(&str, BuildAction); 2] = [
    ("Triage the inbox with AI", || Box::new(AiTriage)),
    ("Ask AI about this thread", || Box::new(AiAsk)),
];

/// How much a thread-scoped command gains while a conversation is open
/// (A22): it wins ties and near-ties, never over a clearly better match.
const THREAD_SCOPED_BONUS: i32 = 8;

/// Split a leading scope character off the query.
pub fn split_scope(query: &str) -> (Option<PaletteScope>, &str) {
    let trimmed = query.trim_start();
    let scope = match trimmed.chars().next() {
        Some('>') => PaletteScope::Commands,
        Some('#') => PaletteScope::Labels,
        Some('@') => PaletteScope::Accounts,
        _ => return (None, query),
    };
    (Some(scope), &trimmed[1..])
}

/// The rows for `query`: best match first, ties in item order.
fn rank(items: &[PaletteItem], scope: PaletteScope, query: &str) -> Vec<Row> {
    let (prefix_scope, needle) = split_scope(query);
    let scope = prefix_scope.unwrap_or(scope);
    let allowed = |item: &PaletteItem| match scope {
        PaletteScope::Everything => true,
        PaletteScope::Commands => item.kind == Kind::Command,
        PaletteScope::Labels => item.kind == Kind::Label,
        PaletteScope::Accounts => item.kind == Kind::Account,
    };
    if needle.trim().is_empty() {
        // Recently used first (so `cmd-k enter` opens the last
        // conversation and never runs a command by surprise: with a
        // conversation open, the first row archiving it on `enter` would
        // be exactly that), then (A22) the commands for the open
        // conversation, ahead of every other command, then everything in
        // its natural order.
        let group = |item: &PaletteItem| match (item.recent, item.thread_scoped) {
            (true, _) => 0,
            (false, true) => 1,
            _ => 2,
        };
        let mut listed: Vec<usize> = (0..items.len()).filter(|ix| allowed(&items[*ix])).collect();
        listed.sort_by_key(|ix| group(&items[*ix]));
        return listed
            .into_iter()
            .take(MAX_ROWS)
            .map(|item| Row {
                item,
                ranges: Vec::new(),
            })
            .collect();
    }
    let mut scored: Vec<(i32, Row)> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| allowed(item))
        .filter_map(|(ix, item)| {
            let found = fuzzy::match_query(needle, &item.title, &item.detail)?;
            Some((
                found.score
                    + if item.thread_scoped {
                        THREAD_SCOPED_BONUS
                    } else {
                        0
                    },
                Row {
                    item: ix,
                    ranges: found.ranges,
                },
            ))
        })
        .collect();
    // Stable: equal scores keep item order (commands before labels, ...).
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    scored
        .into_iter()
        .take(MAX_ROWS)
        .map(|(_, row)| row)
        .collect()
}

fn label_icon(id: &str) -> IconName {
    match id {
        system_labels::INBOX => IconName::Inbox,
        system_labels::STARRED => IconName::Star,
        system_labels::SENT => IconName::Send,
        system_labels::DRAFT => IconName::File,
        system_labels::TRASH => IconName::Trash,
        system_labels::SPAM => IconName::Spam,
        system_labels::ALL_MAIL => IconName::Mail,
        _ => IconName::Tag,
    }
}

/// System labels that are not mailboxes one goes to.
fn is_hidden_system_label(id: &str) -> bool {
    matches!(id, system_labels::UNREAD | system_labels::CHAT)
}

/// System labels that already have a `Go to …` command.
fn has_go_to_command(id: &str) -> bool {
    matches!(
        id,
        system_labels::INBOX
            | system_labels::STARRED
            | system_labels::DRAFT
            | system_labels::SENT
            | system_labels::ALL_MAIL
    )
}

fn thread_item(
    summary: &ThreadSummary,
    mailbox: &Mailbox,
    theme: &Theme,
    now: Timestamp,
) -> PaletteItem {
    let account = mailbox.account(summary.key.account_id);
    let people = format::participants(
        &summary.participants,
        summary.message_count,
        Some(mailbox.me()),
    );
    let mut detail = format!("{people} · {}", format::list_date(summary.last_date, now));
    if mailbox.accounts().len() > 1
        && let Some(account) = account
    {
        detail = format!("{} · {detail}", account.tag());
    }
    PaletteItem {
        target: PaletteTarget::Thread(summary.key.clone()),
        title: if summary.subject.trim().is_empty() {
            "(no subject)".to_owned()
        } else {
            summary.subject.clone()
        },
        detail,
        keys: String::new(),
        kind: Kind::Thread,
        icon: if summary.unread {
            IconName::Mail
        } else {
            IconName::MailOpen
        },
        color: account.map(|account| theme.account_tag(account)),
        recent: true,
        thread_scoped: false,
    }
}

pub struct CommandPalette {
    input: Entity<TextInput>,
    mailbox: Entity<Mailbox>,
    scope: PaletteScope,
    commands: Vec<EffectiveShortcut>,
    items: Vec<PaletteItem>,
    rows: Vec<Row>,
    selected: usize,
    /// The user moved the highlight (arrow keys). Until then it stays on the
    /// first row, also when rows arrive late: `cmd-k enter` must never run
    /// whatever happened to be first before the recent conversations loaded.
    moved: bool,
    scroll: ScrollHandle,
    /// Visuals only (owner motion): the liquid-glass open, the gliding
    /// selection highlight, the height morph.
    motion: PaletteMotion,
    /// What thread-scoped commands act on (A22): the open conversation's
    /// subject or "3 conversations".
    context: Option<SharedString>,
    _load_context: Task<()>,
    _load_threads: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for CommandPalette {}

impl Focusable for CommandPalette {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl CommandPalette {
    /// The full palette (`cmd-k`).
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_scope(PaletteScope::Everything, window, cx)
    }

    /// Labels and shared labels only (`g l`).
    pub fn labels(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_scope(PaletteScope::Labels, window, cx)
    }

    pub fn with_scope(scope: PaletteScope, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let recents = recent::init(cx);
        let mailbox = AppState::mailbox(cx);
        let placeholder = match scope {
            PaletteScope::Everything => "Type a command, a label or a subject…",
            PaletteScope::Commands => "Type a command…",
            PaletteScope::Labels => "Go to label…",
            PaletteScope::Accounts => "Switch account…",
        };
        let input = cx.new(|cx| TextInput::single_line(window, cx).placeholder(placeholder));
        let subscriptions = vec![cx.subscribe_in(&input, window, Self::on_input_event)];

        // The palette toggles itself; listing it would reopen it on enter.
        let own = keymap::ToggleCommandPalette.name();
        let mut commands: Vec<EffectiveShortcut> = Vec::new();
        // The keymap in effect, so the hints show the user's own keys.
        for command in keymap::effective_commands() {
            let name = command.action().name();
            let duplicate = commands
                .iter()
                .any(|seen| seen.title == command.title && seen.action().name() == name);
            if name != own && !duplicate {
                commands.push(command);
            }
        }
        // Quitting is one keystroke away from the top of the list otherwise;
        // it is found by typing, or at the very end of the commands.
        let quit = keymap::Quit.name();
        commands.sort_by_key(|command| command.action().name() == quit);

        let recent_commands: Vec<&'static str> = recents.read(cx).commands().collect();
        let recent_threads: Vec<ThreadKey> = recents
            .read(cx)
            .threads()
            .take(MAX_RECENT_THREADS)
            .cloned()
            .collect();

        let mut this = Self {
            input,
            mailbox,
            scope,
            commands,
            items: Vec::new(),
            rows: Vec::new(),
            selected: 0,
            moved: false,
            scroll: ScrollHandle::new(),
            motion: PaletteMotion::new(),
            context: None,
            _load_context: Task::ready(()),
            _load_threads: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.items = this.build_items(&recent_commands, cx);
        this.rows = rank(&this.items, scope, "");
        if matches!(scope, PaletteScope::Everything) {
            this.load_recent_threads(recent_threads, cx);
            this.load_context(cx);
        }
        this
    }

    /// Read the subject of what the thread commands act on, off the UI
    /// thread (A22).
    fn load_context(&mut self, cx: &mut Context<Self>) {
        let targets = self.mailbox.read(cx).action_targets();
        if targets.is_empty() {
            return;
        }
        if targets.len() > 1 {
            self.context = crate::ui::thread_list::picker::context_chip(&[], targets.len());
            return;
        }
        let store = AppState::store(cx);
        self._load_context = cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async move { store.get_thread_summaries(&targets) })
                .await
                .unwrap_or_default();
            let subjects: Vec<String> = found.into_iter().map(|t| t.subject).collect();
            this.update(cx, |this, cx| {
                this.context = crate::ui::thread_list::picker::context_chip(&subjects, 1);
                cx.notify();
            })
            .ok();
        });
    }

    /// The context chip's text (tests).
    pub fn context_chip(&self) -> Option<&SharedString> {
        self.context.as_ref()
    }

    /// Everything except threads, which arrive from the store afterwards.
    fn build_items(&self, recent_commands: &[&'static str], cx: &App) -> Vec<PaletteItem> {
        let theme = Theme::get(cx);
        let mailbox = self.mailbox.read(cx);
        let mut items: Vec<PaletteItem> = Vec::new();
        // A22: while a conversation is open, its commands come first.
        let thread_open = mailbox.open_thread().is_some();

        for (ix, command) in self.commands.iter().enumerate() {
            let name = command.action().name();
            items.push(PaletteItem {
                target: PaletteTarget::Command(ix),
                title: command.title.to_owned(),
                detail: command.section.title().to_owned(),
                keys: command.display_keys(),
                kind: Kind::Command,
                icon: IconName::Command,
                color: None,
                // Quit never leads the list as "recently used".
                recent: recent_commands.contains(&name) && name != keymap::Quit.name(),
                // Acts on the open conversation: a thread action bound in
                // the list and the reader (not Undo, not Select all).
                thread_scoped: thread_open
                    && command.section == keymap::Section::Actions
                    && command.context.is_some_and(|c| c.contains("Reader")),
            });
        }
        for (ix, (title, make)) in EXTRA_COMMANDS.iter().enumerate() {
            items.push(PaletteItem {
                target: PaletteTarget::Extra(ix),
                title: (*title).to_owned(),
                detail: keymap::Section::Ai.title().to_owned(),
                keys: String::new(),
                kind: Kind::Command,
                icon: IconName::Sparkles,
                color: None,
                recent: recent_commands.contains(&make().name()),
                thread_scoped: thread_open && *title == "Ask AI about this thread",
            });
        }
        // Recently used commands lead in the order they were used.
        let order = |item: &PaletteItem| match &item.target {
            PaletteTarget::Command(ix) => {
                let name = self.commands[*ix].action().name();
                recent_commands
                    .iter()
                    .position(|recent| *recent == name)
                    .filter(|_| name != keymap::Quit.name())
            }
            PaletteTarget::Extra(ix) => {
                let name = EXTRA_COMMANDS[*ix].1().name();
                recent_commands.iter().position(|recent| *recent == name)
            }
            _ => None,
        };
        items.sort_by_key(|item| order(item).unwrap_or(usize::MAX));

        // Colour themes (5 built-in + custom themes from `<data_dir>/themes/`).
        let themes_dir = crate::ui::settings::themes_dir(cx);
        for spec in crate::theme::discover_themes(themes_dir.as_deref()) {
            let active = spec.id == theme.id.as_ref();
            let preview = spec.preview(theme.dark, theme.env.accent);
            items.push(PaletteItem {
                target: PaletteTarget::Theme(spec.id),
                title: format!("Theme: {}", spec.name),
                detail: if active {
                    format!("Active · {}", spec.description)
                } else {
                    spec.description
                },
                keys: String::new(),
                kind: Kind::Command,
                icon: IconName::Dot,
                color: Some(preview.accent),
                recent: false,
                thread_scoped: false,
            });
        }
        items.push(PaletteItem {
            target: PaletteTarget::SettingsStart(
                crate::ui::settings::rows::RowId::CreateCustomTheme,
            ),
            title: "Theme: Create custom theme…".to_owned(),
            detail: "Appearance · build your own theme with live preview".to_owned(),
            keys: String::new(),
            kind: Kind::Command,
            icon: IconName::Plus,
            color: None,
            recent: false,
            thread_scoped: false,
        });
        items.push(PaletteItem {
            target: PaletteTarget::SettingsStart(crate::ui::settings::rows::RowId::FontUi),
            title: "Font: Change interface font…".to_owned(),
            detail: "Appearance · pick any font installed on this Mac".to_owned(),
            keys: String::new(),
            kind: Kind::Command,
            icon: IconName::Text,
            color: None,
            recent: false,
            thread_scoped: false,
        });
        items.push(PaletteItem {
            target: PaletteTarget::SettingsStart(crate::ui::settings::rows::RowId::FontMono),
            title: "Font: Change monospace font…".to_owned(),
            detail: "Appearance · code blocks and preformatted mail".to_owned(),
            keys: String::new(),
            kind: Kind::Command,
            icon: IconName::Code,
            color: None,
            recent: false,
            thread_scoped: false,
        });

        if AppState::get(cx).config.channels.enabled {
            for channel in mailbox.channels() {
                items.push(PaletteItem {
                    target: PaletteTarget::Channel(channel.id),
                    // The icon is the `#`; without it here, `#news` ranks
                    // a channel level with a label of the same name.
                    title: channel.name.clone(),
                    detail: "Channel".to_owned(),
                    keys: String::new(),
                    kind: Kind::Label,
                    icon: IconName::Hash,
                    color: None,
                    recent: false,
                    thread_scoped: false,
                });
            }
        }
        // Shared labels, then labels per account.
        for shared in mailbox.shared_labels() {
            items.push(PaletteItem {
                target: PaletteTarget::SharedLabel(shared.id),
                title: shared.name.clone(),
                detail: format!(
                    "Shared label · {}",
                    format::count_noun(shared.links.len() as u64, "account", "accounts")
                ),
                keys: String::new(),
                kind: Kind::Label,
                icon: IconName::Layers,
                color: shared
                    .color
                    .as_ref()
                    .and_then(|color| crate::theme::hex_color(&color.background)),
                recent: false,
                thread_scoped: false,
            });
        }
        let several_accounts = mailbox.accounts().len() > 1;
        let mut system_seen: Vec<&str> = Vec::new();
        for account in mailbox.accounts() {
            for label in mailbox.labels(account.id) {
                let id = label.id.as_str();
                if label.is_system() {
                    let covered = self.scope != PaletteScope::Labels && has_go_to_command(id);
                    if is_hidden_system_label(id) || covered || system_seen.contains(&id) {
                        continue;
                    }
                    system_seen.push(id);
                    items.push(PaletteItem {
                        target: PaletteTarget::Label {
                            account: None,
                            id: label.id.clone(),
                        },
                        title: label.display_name().to_owned(),
                        detail: "Mailbox".to_owned(),
                        keys: String::new(),
                        kind: Kind::Label,
                        icon: label_icon(id),
                        color: None,
                        recent: false,
                        thread_scoped: false,
                    });
                } else if rumomail_core::labels::is_user_label(label) {
                    // A12: `Romail/Snoozed` and `Romail/Muted` are never
                    // offered (the Snoozed view has its own command).
                    items.push(PaletteItem {
                        target: PaletteTarget::Label {
                            account: Some(account.id),
                            id: label.id.clone(),
                        },
                        title: label.display_name().to_owned(),
                        detail: if several_accounts {
                            format!("Label · {}", account.tag())
                        } else {
                            "Label".to_owned()
                        },
                        keys: String::new(),
                        kind: Kind::Label,
                        icon: IconName::Tag,
                        color: theme
                            .label_color(label)
                            .or_else(|| several_accounts.then(|| theme.account_tag(account))),
                        recent: false,
                        thread_scoped: false,
                    });
                }
            }
        }

        if several_accounts {
            for (index, account) in mailbox.accounts().iter().enumerate() {
                items.push(PaletteItem {
                    target: PaletteTarget::Account(Some(account.id)),
                    title: format!("Switch to {}", account.tag()),
                    detail: format!("Account · {}", account.email),
                    keys: keymap::switch_account_keys(index).unwrap_or_default(),
                    kind: Kind::Account,
                    icon: IconName::User,
                    color: Some(theme.account_tag(account)),
                    recent: false,
                    thread_scoped: false,
                });
            }
        }
        items
    }

    /// Recently opened threads, topped up with the newest inbox mail. The
    /// store is read on the background executor.
    fn load_recent_threads(&mut self, keys: Vec<ThreadKey>, cx: &mut Context<Self>) {
        let store = AppState::store(cx);
        self._load_threads = cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    let mut threads = if keys.is_empty() {
                        Vec::new()
                    } else {
                        let found = store.get_thread_summaries(&keys).unwrap_or_default();
                        // Keep the order they were opened in.
                        keys.iter()
                            .filter_map(|key| found.iter().find(|t| &t.key == key).cloned())
                            .collect::<Vec<ThreadSummary>>()
                    };
                    if threads.len() < MAX_RECENT_THREADS {
                        let inbox = ThreadQuery::inbox(AccountScope::All);
                        let page = PageRequest::top(MAX_RECENT_THREADS as u32);
                        if let Ok(page) = store.list_threads(&inbox, &page) {
                            for thread in page.threads {
                                if threads.len() >= MAX_RECENT_THREADS {
                                    break;
                                }
                                if !threads.iter().any(|t| t.key == thread.key) {
                                    threads.push(thread);
                                }
                            }
                        }
                    }
                    threads
                })
                .await;
            this.update(cx, |this, cx| this.add_threads(&loaded, cx))
                .ok();
        });
    }

    fn add_threads(&mut self, threads: &[ThreadSummary], cx: &mut Context<Self>) {
        if threads.is_empty() {
            return;
        }
        let now = Timestamp::now();
        let new_items: Vec<PaletteItem> = {
            let theme = Theme::get(cx);
            let mailbox = self.mailbox.read(cx);
            threads
                .iter()
                .map(|thread| thread_item(thread, mailbox, theme, now))
                .collect()
        };
        // After the commands, before labels and accounts.
        let at = self
            .items
            .iter()
            .position(|item| item.kind != Kind::Command)
            .unwrap_or(self.items.len());
        self.items.splice(at..at, new_items);
        // Keep the row the user moved to; an untouched highlight stays on
        // the first row, which is now a recent conversation.
        let selected = self.selected_target().cloned().filter(|_| self.moved);
        self.refilter(cx);
        if let Some(target) = selected
            && let Some(row) = self
                .rows
                .iter()
                .position(|row| self.items[row.item].target == target)
        {
            self.selected = row;
        }
        cx.notify();
    }

    fn refilter(&mut self, cx: &App) {
        self.rows = rank(&self.items, self.scope, self.input.read(cx).text());
        self.selected = 0;
        self.moved = false;
    }

    // ---- reading (tests, shell) ----

    /// Titles of the rows currently listed, in order.
    pub fn visible_titles(&self) -> Vec<String> {
        self.rows
            .iter()
            .map(|row| self.items[row.item].title.clone())
            .collect()
    }

    pub fn selected_title(&self) -> Option<String> {
        self.rows
            .get(self.selected)
            .map(|row| self.items[row.item].title.clone())
    }

    pub fn selected_target(&self) -> Option<&PaletteTarget> {
        self.rows
            .get(self.selected)
            .map(|row| &self.items[row.item].target)
    }

    /// The listed rows as `(title, detail, keys)`.
    pub fn visible_rows(&self) -> Vec<(String, String, String)> {
        self.rows
            .iter()
            .map(|row| {
                let item = &self.items[row.item];
                (item.title.clone(), item.detail.clone(), item.keys.clone())
            })
            .collect()
    }

    pub fn scope(&self) -> PaletteScope {
        self.scope
    }

    pub fn input(&self) -> &Entity<TextInput> {
        &self.input
    }

    // ---- behaviour ----

    fn on_input_event(
        &mut self,
        _input: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed => {
                self.refilter(cx);
                self.reveal_selected();
                cx.notify();
            }
            TextInputEvent::Submitted => self.run_selected(window, cx),
            _ => {}
        }
    }

    /// Scroll just enough to show the selected row.
    fn reveal_selected(&self) {
        let top = ROW_HEIGHT * self.selected as f32;
        let viewport = f32::from(self.scroll.bounds().size.height);
        let mut offset = self.scroll.offset();
        let scrolled = -f32::from(offset.y);
        if top < scrolled {
            offset.y = px(-top);
        } else if viewport > 0. && top + ROW_HEIGHT > scrolled + viewport {
            offset.y = px(-(top + ROW_HEIGHT - viewport));
        } else {
            return;
        }
        self.scroll.set_offset(offset);
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        let count = self.rows.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(count) as usize;
        self.moved = true;
        self.reveal_selected();
        // Keyboard focus stays in the text field; say where the cursor is.
        crate::ui::a11y::announce(self.spoken_row(self.selected), cx);
        cx.notify();
    }

    /// A result row as a screen reader says it.
    fn spoken_row(&self, row_ix: usize) -> gpui::SharedString {
        let Some(item) = self.rows.get(row_ix).map(|row| &self.items[row.item]) else {
            return gpui::SharedString::default();
        };
        let mut text = item.title.to_string();
        if !item.detail.is_empty() {
            text.push_str(&format!(", {}", item.detail));
        }
        if !item.keys.is_empty() {
            text.push_str(&format!(", shortcut {}", item.keys));
        }
        text.into()
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(1, cx);
    }
    fn select_prev(&mut self, _: &SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(-1, cx);
    }
    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.run_selected(window, cx);
    }

    /// Close, then do what the selected row stands for.
    fn run_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.selected_target().cloned() else {
            return;
        };
        match target {
            PaletteTarget::Command(ix) => {
                let action = self.commands[ix].action();
                self.run_action(action, window, cx);
            }
            PaletteTarget::Extra(ix) => {
                let action = EXTRA_COMMANDS[ix].1();
                self.run_action(action, window, cx);
            }
            PaletteTarget::Label { account, id } => {
                cx.emit(DismissEvent);
                self.mailbox.update(cx, |mailbox, cx| match account {
                    Some(account) => mailbox.set_query(
                        ThreadQuery::new(AccountScope::One(account), MailboxView::Label(id)),
                        cx,
                    ),
                    None => mailbox.go_to_label(id.as_str(), cx),
                });
                focus_list(window, cx);
            }
            PaletteTarget::SharedLabel(id) => {
                cx.emit(DismissEvent);
                self.mailbox
                    .update(cx, |mailbox, cx| mailbox.go_to_shared_label(id, cx));
                focus_list(window, cx);
            }
            PaletteTarget::Channel(id) => {
                cx.emit(DismissEvent);
                self.mailbox
                    .update(cx, |mailbox, cx| mailbox.go_to_channel(id, cx));
                focus_list(window, cx);
            }
            PaletteTarget::Account(account) => {
                cx.emit(DismissEvent);
                let scope = account.map_or(AccountScope::All, AccountScope::One);
                self.mailbox
                    .update(cx, |mailbox, cx| mailbox.set_scope(scope, cx));
            }
            PaletteTarget::Thread(key) => {
                cx.emit(DismissEvent);
                open_thread(&self.mailbox, key, window, cx);
            }
            PaletteTarget::Theme(id) => {
                cx.emit(DismissEvent);
                let spec = crate::ui::settings::set_color_theme(&id, cx);
                crate::ui::components::toast::show(
                    crate::ui::components::toast::Toast::new(format!(
                        "Colour theme: {}",
                        spec.name
                    )),
                    cx,
                );
            }
            PaletteTarget::SettingsStart(row) => {
                cx.emit(DismissEvent);
                let start = crate::ui::settings::StartAt {
                    page: crate::ui::settings::Page::General,
                    expand: None,
                    row,
                    activate: true,
                };
                crate::ui::settings::request_start(start, cx);
                window.defer(cx, |window, cx| {
                    window.dispatch_action(Box::new(keymap::OpenSettings), cx);
                });
            }
        }
    }

    fn run_action(&mut self, action: Box<dyn Action>, window: &mut Window, cx: &mut Context<Self>) {
        let name = action.name();
        recent::init(cx).update(cx, |recents, _| recents.note_command(name));
        cx.emit(DismissEvent);
        // Two commands open another view of these modules; the shell has no
        // handler for them yet, so they are opened from here.
        if name == keymap::AiSearch.name() {
            with_shell(window, cx, crate::ui::search::open_ai_search);
        } else if name == keymap::GoToLabel.name() {
            with_shell(window, cx, open_label_picker);
        } else {
            window.defer(cx, move |window, cx| window.dispatch_action(action, cx));
        }
    }
}

/// Open the palette limited to labels: the `g l` picker. The shell's
/// `GoToLabel` handler should call this.
pub fn open_label_picker(shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>) {
    let view = cx.new(|cx| CommandPalette::labels(window, cx));
    shell.open_overlay(
        OverlayKind::CommandPalette,
        ModalPlacement::Top,
        view,
        window,
        cx,
    );
}

fn focus_list(window: &mut Window, cx: &mut App) {
    with_shell(window, cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx);
    });
}

/// Show a thread in the reader, mark it read (quietly, as opening from the
/// list does) and move focus there. The list selects it and scrolls to it,
/// switching to a view that holds it if need be
/// ([`Shell::reveal_conversation`]).
pub fn open_thread(mailbox: &Entity<Mailbox>, key: ThreadKey, window: &mut Window, cx: &mut App) {
    open_thread_in(mailbox, key, RevealIn::AnyView, window, cx);
}

/// [`open_thread`] for a search result: the list shows the results, so it
/// is not switched to another view.
pub fn open_search_result(
    mailbox: &Entity<Mailbox>,
    key: ThreadKey,
    window: &mut Window,
    cx: &mut App,
) {
    open_thread_in(mailbox, key, RevealIn::CurrentView, window, cx);
}

fn open_thread_in(
    mailbox: &Entity<Mailbox>,
    key: ThreadKey,
    within: RevealIn,
    window: &mut Window,
    cx: &mut App,
) {
    mailbox.update(cx, |mailbox, cx| {
        mailbox.set_open_thread(Some(key.clone()), cx);
        mailbox.dispatch_quiet(
            MailAction::SetRead {
                threads: vec![key.clone()],
                read: true,
            },
            cx,
        );
    });
    with_shell(window, cx, move |shell, window, cx| {
        shell.reveal_conversation(key, within, cx);
        shell.focus_pane(Pane::Reader, window, cx);
    });
}

/// Open the search bar from elsewhere in these modules.
pub(crate) fn open_search_overlay(
    shell: &mut Shell,
    view: Entity<SearchBar>,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    shell.open_overlay(OverlayKind::Search, ModalPlacement::Top, view, window, cx);
}

/// Height of the result list for `rows` rows: sized to content up to the
/// list's maximum (the frame's padding included), or the empty message.
/// Rows `first..last` to build for a list scrolled `scrolled` px into a
/// viewport `viewport` px tall (`fallback` before it was laid out), with a
/// margin either side.
fn visible_rows(scrolled: f32, viewport: f32, fallback: f32, count: usize) -> (usize, usize) {
    const MARGIN: usize = 4;
    let viewport = if viewport > 0. { viewport } else { fallback };
    let top = (scrolled.max(0.) / ROW_HEIGHT).floor() as usize;
    let shown = (viewport / ROW_HEIGHT).ceil() as usize + 1;
    let first = top.saturating_sub(MARGIN).min(count);
    let last = (top + shown + MARGIN).min(count);
    (first, last.max(first))
}

fn list_height(rows: usize) -> f32 {
    if rows == 0 {
        EMPTY_HEIGHT
    } else {
        (rows as f32 * ROW_HEIGHT + LIST_PADDING).min(MAX_LIST_HEIGHT)
    }
}

const MAX_LIST_HEIGHT: f32 = 360.;
const LIST_PADDING: f32 = 8.;
const EMPTY_HEIGHT: f32 = 56.;

impl Render for CommandPalette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let match_style = MatchStyle {
            color: theme.accent,
            background: None,
        };
        // Motion (visual only; the selection above is already current).
        let (prefix_scope, _) = split_scope(self.input.read(cx).text());
        let mode = match prefix_scope.unwrap_or(self.scope) {
            PaletteScope::Everything => 0,
            PaletteScope::Commands => 1,
            PaletteScope::Labels => 2,
            PaletteScope::Accounts => 3,
        };
        let prefs = motion::prefs(cx);
        let frame = self.motion.frame(
            motion::now(cx),
            prefs,
            PaletteInput {
                selected: (!self.rows.is_empty()).then_some(self.selected),
                row_height: ROW_HEIGHT,
                list_height: list_height(self.rows.len()),
                mode,
            },
        );
        if frame.animating {
            window.request_animation_frame();
        }
        let field_icon = match prefix_scope.unwrap_or(self.scope) {
            PaletteScope::Everything | PaletteScope::Commands => IconName::Command,
            PaletteScope::Labels => IconName::Tag,
            PaletteScope::Accounts => IconName::User,
        };
        let light = motion::effects::Light::of(&theme);
        // Only the rows in view (and a few either side) are built: up to
        // MAX_ROWS results would otherwise be rebuilt on every frame of the
        // open and glide animations. Spacers keep the scroll height.
        let (first, last) = visible_rows(
            -f32::from(self.scroll.offset().y),
            f32::from(self.scroll.bounds().size.height),
            frame.list_height,
            self.rows.len(),
        );
        let rows: Vec<_> = self.rows[first..last]
            .iter()
            .enumerate()
            .map(|(n, row)| (first + n, row))
            .map(|(row_ix, row)| {
                let item = &self.items[row.item];
                let selected = row_ix == self.selected;
                let icon_color = item.color.unwrap_or(if selected {
                    theme.text_muted
                } else {
                    theme.text_faint
                });
                ListRow::new(("palette-row", row_ix))
                    .selected(selected)
                    .selection_fill(false)
                    .label(self.spoken_row(row_ix))
                    .position(row_ix + 1, self.rows.len())
                    .height(px(ROW_HEIGHT))
                    .leading(Icon::new(item.icon).size(px(14.)).color(icon_color))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.text)
                            .child(styled(item.title.clone(), &row.ranges, match_style)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(if item.recent && item.kind == Kind::Command {
                                format!("{} · recently used", item.detail)
                            } else {
                                item.detail.clone()
                            }),
                    )
                    // A23: chords as one cap, "then" between steps, "or"
                    // between alternatives.
                    .when(!item.keys.is_empty(), |row| {
                        row.trailing(
                            crate::ui::help::shortcut_keys::ShortcutKeys::display(
                                &item.keys.split("  or  ").collect::<Vec<_>>(),
                            )
                            .subtle(),
                        )
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.selected = row_ix;
                        this.run_selected(window, cx);
                    }))
            })
            .collect();
        let empty = rows.is_empty();
        let hint = |keys: &str, label: &'static str| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(space::S1)
                .child(KeyHint::new(keys.to_owned()).subtle())
                .child(label)
        };
        div()
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::confirm))
            .child(
                ModalFrame::new()
                    .label(if self.scope == PaletteScope::Labels {
                        "Go to label"
                    } else {
                        "Command palette"
                    })
                    .width(px(620.))
                    .max_height(px(470.))
                    .flush()
                    .appear(frame.appear)
                    .sweep(frame.sweep)
                    .header(
                        div()
                            .p(space::S2)
                            .flex()
                            .items_center()
                            .gap(space::S2)
                            .child(
                                div().flex_1().min_w_0().child(
                                    TextField::new(&self.input).icon(field_icon).borderless(),
                                ),
                            )
                            // A22: what the thread commands act on.
                            .when_some(self.context.clone(), |el, context| {
                                el.child(crate::ui::thread_list::picker::context_chip_element(
                                    context, &theme,
                                ))
                            }),
                    )
                    .child(if empty {
                        div()
                            .h(px(frame.list_height))
                            .max_h_full()
                            .overflow_hidden()
                            .px(space::S5)
                            .flex()
                            .items_center()
                            .text_color(theme.text_faint)
                            .child(crate::ui::a11y::text("palette-empty", "Nothing matches"))
                            .into_any_element()
                    } else {
                        // One highlight glides between the rows (they draw no
                        // fill of their own) and shimmers where it lands.
                        let highlight = div()
                            .absolute()
                            .top(px(frame.glide_top))
                            .left(space::S1)
                            .right(space::S3)
                            .h(px(ROW_HEIGHT))
                            .rounded(crate::theme::radius::MD)
                            .bg(theme.selection)
                            .child(motion::effects::sweep(
                                frame.shimmer.filter(|_| !prefs.reduce_transparency),
                                light.shimmer,
                                crate::theme::radius::MD,
                                0.35,
                            ));
                        div()
                            .h(px(frame.list_height))
                            .max_h_full()
                            .overflow_hidden()
                            .py(space::S1)
                            .child(
                                ScrollArea::new("palette-rows", &self.scroll).child(
                                    div()
                                        // A20: the options sit in a list box
                                        // (AXList with selected rows on macOS).
                                        .id("palette-results")
                                        .role(gpui::Role::ListBox)
                                        .aria_label("Results")
                                        .relative()
                                        .flex()
                                        .flex_col()
                                        .flex_none()
                                        .pl(space::S1)
                                        .pr(space::S3)
                                        .child(highlight)
                                        .child(div().flex_none().h(px(ROW_HEIGHT * first as f32)))
                                        .children(rows)
                                        .child(
                                            div().flex_none().h(px(
                                                ROW_HEIGHT * (self.rows.len() - last) as f32
                                            )),
                                        ),
                                ),
                            )
                            .into_any_element()
                    })
                    .footer(
                        div()
                            .flex()
                            .flex_1()
                            .items_center()
                            .justify_between()
                            .gap(space::S3)
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(space::S3)
                                    .child(hint(">", "commands"))
                                    .child(hint("#", "labels"))
                                    .child(hint("@", "accounts")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(space::S3)
                                    .child(hint("↑↓", "move"))
                                    .child(hint("↵", "run"))
                                    .child(hint("esc", "close")),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_rows_in_view_are_built() {
        // Not laid out yet: the expected height decides.
        assert_eq!(visible_rows(0., 0., 320., 240), (0, 15));
        // Scrolled to row 100 of 240 in a 10-row viewport.
        assert_eq!(
            visible_rows(100. * ROW_HEIGHT, 10. * ROW_HEIGHT, 0., 240),
            (96, 115)
        );
        // Near the end, and fewer rows than fit.
        assert_eq!(visible_rows(235. * ROW_HEIGHT, 320., 0., 240), (231, 240));
        assert_eq!(visible_rows(0., 470., 0., 3), (0, 3));
        assert_eq!(visible_rows(0., 470., 0., 0), (0, 0));
    }

    fn item(title: &str, detail: &str, kind: Kind, recent: bool) -> PaletteItem {
        PaletteItem {
            target: PaletteTarget::Account(None),
            title: title.to_owned(),
            detail: detail.to_owned(),
            keys: String::new(),
            kind,
            icon: IconName::Command,
            color: None,
            recent,
            thread_scoped: false,
        }
    }

    fn sample() -> Vec<PaletteItem> {
        vec![
            item("Go to Inbox", "Navigation", Kind::Command, false),
            item("Go to Starred", "Navigation", Kind::Command, false),
            item("Archive", "Threads", Kind::Command, true),
            item("Star / unstar", "Threads", Kind::Command, false),
            item("Quarterly archive review", "Ada · Mon", Kind::Thread, true),
            item("Travel", "Label · Work", Kind::Label, false),
            item("Archive/2025", "Label · Personal", Kind::Label, false),
            item(
                "Switch to Work",
                "Account · ada@northwind.example",
                Kind::Account,
                false,
            ),
        ]
    }

    fn titles(scope: PaletteScope, query: &str) -> Vec<String> {
        let items = sample();
        rank(&items, scope, query)
            .into_iter()
            .map(|row| items[row.item].title.clone())
            .collect()
    }

    #[test]
    fn empty_query_lists_everything_with_recents_first() {
        let all = titles(PaletteScope::Everything, "");
        assert_eq!(all.len(), 8);
        assert_eq!(&all[..2], ["Archive", "Quarterly archive review"]);
        assert_eq!(all[2], "Go to Inbox", "then the natural order");
    }

    #[test]
    fn best_match_first_and_ties_keep_item_order() {
        let found = titles(PaletteScope::Everything, "archive");
        assert_eq!(found[0], "Archive", "the exact command wins");
        assert!(found.contains(&"Archive/2025".to_owned()));
        assert!(found.contains(&"Quarterly archive review".to_owned()));
        assert!(!found.contains(&"Travel".to_owned()));
        // Equal scores: keymap order.
        assert_eq!(
            titles(PaletteScope::Everything, "go to"),
            ["Go to Inbox", "Go to Starred"]
        );
        // Initials.
        assert_eq!(titles(PaletteScope::Everything, "gts")[0], "Go to Starred");
    }

    #[test]
    fn the_detail_text_is_searchable() {
        assert_eq!(
            titles(PaletteScope::Everything, "personal"),
            ["Archive/2025"]
        );
        assert_eq!(
            titles(PaletteScope::Everything, "northwind"),
            ["Switch to Work"]
        );
        assert_eq!(
            titles(PaletteScope::Everything, "star threads"),
            ["Star / unstar"]
        );
    }

    #[test]
    fn scope_prefixes_narrow_the_list() {
        assert_eq!(split_scope(">arch"), (Some(PaletteScope::Commands), "arch"));
        assert_eq!(split_scope("# tr"), (Some(PaletteScope::Labels), " tr"));
        assert_eq!(split_scope("@"), (Some(PaletteScope::Accounts), ""));
        assert_eq!(split_scope("plain"), (None, "plain"));

        assert_eq!(titles(PaletteScope::Everything, ">archive"), ["Archive"]);
        assert_eq!(
            titles(PaletteScope::Everything, "#archive"),
            ["Archive/2025"]
        );
        assert_eq!(
            titles(PaletteScope::Everything, "#"),
            ["Travel", "Archive/2025"]
        );
        assert_eq!(titles(PaletteScope::Everything, "@"), ["Switch to Work"]);
        // A palette opened for labels stays on labels.
        assert_eq!(titles(PaletteScope::Labels, "tr"), ["Travel"]);
        assert_eq!(titles(PaletteScope::Labels, ""), ["Travel", "Archive/2025"]);
    }

    #[test]
    fn matched_characters_are_reported_for_highlighting() {
        let items = sample();
        let rows = rank(&items, PaletteScope::Everything, "inbox");
        assert_eq!(items[rows[0].item].title, "Go to Inbox");
        assert_eq!(rows[0].ranges, vec![6..11]);
    }

    #[test]
    fn extra_commands_build_real_actions() {
        for (title, make) in EXTRA_COMMANDS {
            assert!(!title.is_empty());
            assert!(make().name().starts_with("rumomail::"));
        }
    }
}

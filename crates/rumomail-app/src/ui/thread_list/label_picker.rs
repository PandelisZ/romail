//! The `l` (label as…) and `v` (move to…) pickers.
//!
//! Both list shared labels first, then the user labels of every account the
//! targeted threads live in. Choosing a row turns into ordinary
//! [`MailAction`]s dispatched through [`Mailbox::dispatch`], so the change is
//! optimistic, goes through the outbox and can be undone with `z`.
//!
//! * **Label**: `enter` toggles the label on the targets and closes;
//!   `cmd-enter` toggles and keeps the picker open (the check column follows
//!   the mail as it changes).
//! * **Move**: adds the destination and removes the label being viewed (or
//!   the Inbox when the view is not a label of its own).
//!
//! The planning is pure ([`build_entries`], [`plan`]) and unit-tested; the
//! view only snapshots the mailbox and forwards the chosen row.

use super::picker::{Mark, Picker, PickerEvent, PickerItem};
use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::hex_color;
use crate::ui::components::IconName;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Subscription, Task,
    Window, prelude::*,
};
use rumomail_core::channels::{Channel, normalize_name};
use rumomail_core::ids::ChannelId;
use rumomail_core::mutation::{LabelDelta, MailAction};
use rumomail_core::query::MailboxView;
use rumomail_core::shared::SharedLabel;
use rumomail_core::store::MailStore;
use rumomail_core::{
    Account, AccountId, Label, LabelId, SharedLabelId, ThreadKey, ThreadSummary,
    system_label_display_name, system_labels,
};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerKind {
    /// `l`: add or remove labels.
    Label,
    /// `v`: move to a label, the Inbox, Trash or Spam.
    Move,
    /// `shift-c`: put in a channel, or in a new one named by what is typed.
    Channel,
}

/// What a row stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Shared(SharedLabelId),
    Label(AccountId, LabelId),
    Inbox,
    Trash,
    Spam,
    Channel(ChannelId),
    /// Create a channel of this name.
    NewChannel(String),
    /// Create a label of this name in the account, then use it.
    NewLabel(AccountId, String),
}

/// A snapshot of what the picker needs from the mailbox (taken when it opens
/// and whenever labels change; never per frame).
#[derive(Clone, Debug, Default)]
pub struct LabelData {
    pub accounts: Vec<Account>,
    pub labels: HashMap<AccountId, Vec<Label>>,
    pub shared: Vec<SharedLabel>,
    pub channels: Vec<Channel>,
}

impl LabelData {
    pub fn snapshot(mailbox: &Mailbox) -> Self {
        Self {
            accounts: mailbox.accounts().to_vec(),
            labels: mailbox
                .accounts()
                .iter()
                .map(|account| (account.id, mailbox.labels(account.id).to_vec()))
                .collect(),
            shared: mailbox.shared_labels().to_vec(),
            channels: mailbox.channels().to_vec(),
        }
    }

    fn labels_of(&self, account: AccountId) -> &[Label] {
        self.labels.get(&account).map_or(&[], Vec::as_slice)
    }

    fn account_tag(&self, account: AccountId) -> &str {
        self.accounts
            .iter()
            .find(|a| a.id == account)
            .map_or("", |a| a.tag())
    }
}

/// Accounts of `targets`, in first-appearance order, each with its threads.
fn by_account(targets: &[ThreadKey]) -> Vec<(AccountId, Vec<ThreadKey>)> {
    let mut groups: Vec<(AccountId, Vec<ThreadKey>)> = Vec::new();
    for key in targets {
        match groups.iter_mut().find(|(id, _)| *id == key.account_id) {
            Some((_, threads)) => threads.push(key.clone()),
            None => groups.push((key.account_id, vec![key.clone()])),
        }
    }
    groups
}

fn mark_for(carrying: usize, applicable: usize, known: usize) -> Mark {
    if carrying == 0 || applicable == 0 {
        Mark::None
    } else if carrying == applicable && known == applicable {
        Mark::All
    } else {
        Mark::Some
    }
}

/// The rows of the channel picker: every channel, then "Create #…" when
/// `typed` names no channel yet.
fn channel_entries(channels: &[Channel], typed: &str) -> Vec<(PickerItem, Choice)> {
    let mut entries: Vec<(PickerItem, Choice)> = channels
        .iter()
        .map(|c| {
            (
                PickerItem::new(c.name.clone(), "").icon(IconName::Hash),
                Choice::Channel(c.id),
            )
        })
        .collect();
    if let Some(name) = normalize_name(typed)
        && !channels.iter().any(|c| c.name == name)
    {
        entries.push((
            PickerItem::new(format!("Create #{name}"), "")
                .icon(IconName::Plus)
                .always_listed(),
            Choice::NewChannel(name),
        ));
    }
    entries
}

/// The "Create label" row for a name typed that no label has yet. Only when
/// the targets live in one account: a label belongs to one.
fn new_label_entry(
    data: &LabelData,
    targets: &[ThreadKey],
    typed: &str,
) -> Option<(PickerItem, Choice)> {
    let name = typed.trim();
    let [(account, _)] = by_account(targets)[..] else {
        return None;
    };
    let taken = |other: &str| other.to_lowercase() == name.to_lowercase();
    if name.is_empty()
        || data.labels_of(account).iter().any(|l| taken(&l.name))
        || data.shared.iter().any(|shared| taken(&shared.name))
    {
        return None;
    }
    let detail = if data.accounts.len() > 1 {
        data.account_tag(account).to_owned()
    } else {
        String::new()
    };
    let item = PickerItem::new(format!("Create label “{name}”"), detail)
        .icon(IconName::Plus)
        .always_listed();
    Some((item, Choice::NewLabel(account, name.to_owned())))
}

/// The rows of a picker, in display order, with what each one stands for.
/// `known` are the summaries of the targets that are at hand (the check
/// column is computed from them).
pub fn build_entries(
    kind: PickerKind,
    data: &LabelData,
    targets: &[ThreadKey],
    known: &[ThreadSummary],
) -> Vec<(PickerItem, Choice)> {
    if kind == PickerKind::Channel {
        return channel_entries(&data.channels, "");
    }
    let groups = by_account(targets);
    let summary = |key: &ThreadKey| known.iter().find(|s| &s.key == key);
    let with_mark = |item: PickerItem, mark: Mark| match kind {
        PickerKind::Label => item.mark(mark),
        PickerKind::Move | PickerKind::Channel => item,
    };
    let mut entries = Vec::new();
    if kind == PickerKind::Move {
        entries.push((
            PickerItem::new("Inbox", "").icon(IconName::Inbox),
            Choice::Inbox,
        ));
    }
    for shared in &data.shared {
        let linked: Vec<&str> = shared
            .accounts()
            .map(|id| data.account_tag(id))
            .filter(|tag| !tag.is_empty())
            .collect();
        let detail = if linked.is_empty() {
            "Shared".to_owned()
        } else {
            format!("Shared · {}", linked.join(", "))
        };
        let (mut carrying, mut seen) = (0, 0);
        for key in targets {
            let Some(summary) = summary(key) else {
                continue;
            };
            seen += 1;
            if shared
                .label_in(key.account_id)
                .is_some_and(|label| summary.has_label(label.as_str()))
            {
                carrying += 1;
            }
        }
        let item = PickerItem::new(shared.name.clone(), detail).color(
            shared
                .color
                .as_ref()
                .and_then(|color| hex_color(&color.background)),
        );
        entries.push((
            with_mark(item, mark_for(carrying, targets.len(), seen)),
            Choice::Shared(shared.id),
        ));
    }
    let several_accounts = data.accounts.len() > 1;
    // Accounts in sidebar order, restricted to those the targets live in.
    for account in &data.accounts {
        let Some((_, threads)) = groups.iter().find(|(id, _)| *id == account.id) else {
            continue;
        };
        let mut labels: Vec<&Label> = data
            .labels_of(account.id)
            .iter()
            // A12: never a system or reserved (`Romail/…`) label.
            .filter(|label| rumomail_core::labels::is_user_label(label))
            .filter(|label| {
                // A linked label is offered once, as its shared label.
                !data
                    .shared
                    .iter()
                    .any(|shared| shared.links_label(account.id, &label.id))
            })
            .collect();
        labels.sort_by_key(|label| label.name.to_lowercase());
        for label in labels {
            let (mut carrying, mut seen) = (0, 0);
            for key in threads {
                let Some(summary) = summary(key) else {
                    continue;
                };
                seen += 1;
                if summary.has_label(label.id.as_str()) {
                    carrying += 1;
                }
            }
            let detail = if several_accounts {
                account.tag().to_owned()
            } else {
                String::new()
            };
            let item = PickerItem::new(label.name.clone(), detail).color(
                label
                    .effective_color()
                    .and_then(|color| hex_color(&color.background)),
            );
            entries.push((
                with_mark(item, mark_for(carrying, threads.len(), seen)),
                Choice::Label(account.id, label.id.clone()),
            ));
        }
    }
    if kind == PickerKind::Move {
        entries.push((
            PickerItem::new("Trash", "").icon(IconName::Trash),
            Choice::Trash,
        ));
        entries.push((
            PickerItem::new("Spam", "").icon(IconName::Spam),
            Choice::Spam,
        ));
    }
    entries
}

/// The label a move takes threads of `account` out of: the label being
/// viewed when it is the Inbox or a user label, the linked label in a
/// shared-label view, and the Inbox everywhere else (Starred, All Mail,
/// search results, …).
pub fn move_source(view: &MailboxView, shared: &[SharedLabel], account: AccountId) -> LabelId {
    match view {
        MailboxView::Label(id)
            if id.as_str() == system_labels::INBOX
                || system_label_display_name(id.as_str()).is_none() =>
        {
            id.clone()
        }
        MailboxView::SharedLabel(id) => shared
            .iter()
            .find(|s| s.id == *id)
            .and_then(|s| s.label_in(account).cloned())
            .unwrap_or_else(|| LabelId::new(system_labels::INBOX)),
        _ => LabelId::new(system_labels::INBOX),
    }
}

/// The actions a chosen row turns into, in dispatch order. `mark` is the
/// row's check state (label mode toggles: a fully applied label is removed).
pub fn plan(
    kind: PickerKind,
    choice: &Choice,
    mark: Mark,
    targets: &[ThreadKey],
    data: &LabelData,
    view: &MailboxView,
) -> Vec<MailAction> {
    if targets.is_empty() {
        return Vec::new();
    }
    let groups = by_account(targets);
    match (kind, choice) {
        (PickerKind::Label, Choice::Shared(id)) => {
            let (add, remove) = if mark == Mark::All {
                (Vec::new(), vec![*id])
            } else {
                (vec![*id], Vec::new())
            };
            vec![MailAction::ModifySharedLabels {
                threads: targets.to_vec(),
                add,
                remove,
            }]
        }
        (PickerKind::Label, Choice::Label(account, label)) => groups
            .into_iter()
            .filter(|(id, _)| id == account)
            .map(|(_, threads)| {
                let delta = if mark == Mark::All {
                    LabelDelta {
                        add: Vec::new(),
                        remove: vec![label.clone()],
                    }
                } else {
                    LabelDelta {
                        add: vec![label.clone()],
                        remove: Vec::new(),
                    }
                };
                MailAction::ModifyLabels { threads, delta }
            })
            .collect(),
        // Channels are not labels: see `on_picker_event`.
        // A new label is created first, then planned as `Choice::Label`.
        (PickerKind::Channel, _)
        | (_, Choice::Channel(_) | Choice::NewChannel(_) | Choice::NewLabel(..)) => Vec::new(),
        // The label picker never offers these rows.
        (PickerKind::Label, Choice::Inbox | Choice::Trash | Choice::Spam) => Vec::new(),
        (PickerKind::Move, Choice::Trash) => vec![MailAction::Trash {
            threads: targets.to_vec(),
        }],
        (PickerKind::Move, Choice::Spam) => vec![MailAction::MarkSpam {
            threads: targets.to_vec(),
        }],
        (PickerKind::Move, Choice::Inbox) => groups
            .into_iter()
            .map(|(account, threads)| {
                let source = move_source(view, &data.shared, account);
                if source.as_str() == system_labels::INBOX {
                    MailAction::Unarchive { threads }
                } else {
                    MailAction::Move {
                        threads,
                        from: Some(source),
                        to: LabelId::new(system_labels::INBOX),
                    }
                }
            })
            .collect(),
        (PickerKind::Move, Choice::Label(account, label)) => groups
            .into_iter()
            .filter(|(id, _)| id == account)
            .map(|(account, threads)| {
                let source = move_source(view, &data.shared, account);
                MailAction::Move {
                    threads,
                    from: (source != *label).then_some(source),
                    to: label.clone(),
                }
            })
            .collect(),
        (PickerKind::Move, Choice::Shared(id)) => {
            let shared = data.shared.iter().find(|s| s.id == *id);
            let mut actions = Vec::new();
            for (account, threads) in groups {
                let source = move_source(view, &data.shared, account);
                match shared.and_then(|s| s.label_in(account)) {
                    Some(linked) => actions.push(MailAction::Move {
                        threads,
                        from: (source != *linked).then_some(source),
                        to: linked.clone(),
                    }),
                    None => {
                        // First use in this account: the service finds or
                        // creates the label and links it, so the add has to
                        // be a shared-label action; the removal follows.
                        actions.push(MailAction::ModifySharedLabels {
                            threads: threads.clone(),
                            add: vec![*id],
                            remove: Vec::new(),
                        });
                        actions.push(MailAction::ModifyLabels {
                            threads,
                            delta: LabelDelta {
                                add: Vec::new(),
                                remove: vec![source],
                            },
                        });
                    }
                }
            }
            actions
        }
    }
}

pub struct LabelPicker {
    kind: PickerKind,
    picker: Entity<Picker>,
    mailbox: Entity<Mailbox>,
    store: Arc<dyn MailStore>,
    targets: Vec<ThreadKey>,
    known: Vec<ThreadSummary>,
    choices: Vec<Choice>,
    marks: Vec<Mark>,
    load: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for LabelPicker {}

impl Focusable for LabelPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl LabelPicker {
    /// `known` are the summaries of `targets` the caller already has; the
    /// rest are read from the store in the background.
    pub fn new(
        kind: PickerKind,
        targets: Vec<ThreadKey>,
        known: Vec<ThreadSummary>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mailbox = AppState::mailbox(cx);
        let data = LabelData::snapshot(mailbox.read(cx));
        let entries = build_entries(kind, &data, &targets, &known);
        let (items, choices): (Vec<PickerItem>, Vec<Choice>) = entries.into_iter().unzip();
        let marks = items.iter().map(|item| item.mark).collect();
        let count = targets.len();
        let placeholder = match (kind, count) {
            (PickerKind::Label, 1) => "Label as…".to_owned(),
            (PickerKind::Label, n) => format!("Label {n} conversations as…"),
            (PickerKind::Move, 1) => "Move to…".to_owned(),
            (PickerKind::Move, n) => format!("Move {n} conversations to…"),
            (PickerKind::Channel, 1) => "Move to channel, or type a new one…".to_owned(),
            (PickerKind::Channel, n) => {
                format!("Move {n} to channel, or type a new one…")
            }
        };
        let chip = super::picker::context_chip(
            &known.iter().map(|s| s.subject.clone()).collect::<Vec<_>>(),
            count,
        );
        let picker = cx.new(|cx| {
            let shortcut = crate::keymap::hint::<crate::keymap::NewLabel>();
            let empty_text = if shortcut.is_empty() {
                "No labels match.".to_owned()
            } else {
                format!("No labels match. Create one with {shortcut}.")
            };
            let mut picker = Picker::new(placeholder, items, window, cx).empty_text(empty_text);
            if let Some(chip) = chip {
                picker = picker.context(chip);
            }
            match kind {
                PickerKind::Label => picker
                    .confirm_hint("apply or remove")
                    .stay_hint("apply and keep open"),
                PickerKind::Move | PickerKind::Channel => picker.confirm_hint("move"),
            }
        });
        let subscriptions = vec![
            cx.subscribe(&picker, Self::on_picker_event),
            cx.subscribe(&picker, |_, _, _: &DismissEvent, cx| cx.emit(DismissEvent)),
            cx.subscribe(&mailbox, Self::on_mailbox_event),
        ];
        let mut this = Self {
            kind,
            picker,
            store: AppState::store(cx),
            mailbox,
            targets,
            known,
            choices,
            marks,
            load: Task::ready(()),
            _subscriptions: subscriptions,
        };
        if this.known.len() < this.targets.len() {
            this.reload_summaries(cx);
        }
        this
    }

    pub fn kind(&self) -> PickerKind {
        self.kind
    }

    pub fn picker(&self) -> &Entity<Picker> {
        &self.picker
    }

    pub fn targets(&self) -> &[ThreadKey] {
        &self.targets
    }

    /// Row titles with their check state, in display order (tests).
    pub fn rows(&self, cx: &App) -> Vec<(String, Mark)> {
        self.picker
            .read(cx)
            .items()
            .iter()
            .map(|item| (item.title.to_string(), item.mark))
            .collect()
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let data = LabelData::snapshot(self.mailbox.read(cx));
        let entries = match self.kind {
            PickerKind::Channel => channel_entries(&data.channels, &self.picker.read(cx).query(cx)),
            kind => {
                let mut entries = build_entries(kind, &data, &self.targets, &self.known);
                let typed = self.picker.read(cx).query(cx);
                entries.extend(new_label_entry(&data, &self.targets, &typed));
                entries
            }
        };
        let (items, choices): (Vec<PickerItem>, Vec<Choice>) = entries.into_iter().unzip();
        self.marks = items.iter().map(|item| item.mark).collect();
        self.choices = choices;
        self.picker
            .update(cx, |picker, cx| picker.set_items(items, cx));
    }

    /// Read the targets' current labels off the UI thread, then redraw the
    /// check column.
    fn reload_summaries(&mut self, cx: &mut Context<Self>) {
        let (store, keys) = (self.store.clone(), self.targets.clone());
        self.load = cx.spawn(async move |this, cx| {
            let summaries = cx
                .background_spawn(async move { store.get_thread_summaries(&keys) })
                .await;
            this.update(cx, |this, cx| match summaries {
                Ok(summaries) => {
                    this.known = summaries;
                    let chip = super::picker::context_chip(
                        &this
                            .known
                            .iter()
                            .map(|s| s.subject.clone())
                            .collect::<Vec<_>>(),
                        this.targets.len(),
                    );
                    this.picker
                        .update(cx, |picker, cx| picker.set_context(chip, cx));
                    this.rebuild(cx);
                }
                Err(error) => tracing::warn!(%error, "reading the picker's threads failed"),
            })
            .ok();
        });
    }

    fn on_mailbox_event(
        &mut self,
        _mailbox: Entity<Mailbox>,
        event: &MailboxEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            MailboxEvent::ThreadsChanged(changes)
                if self
                    .targets
                    .iter()
                    .any(|key| key.account_id == changes.account_id) =>
            {
                self.reload_summaries(cx);
            }
            MailboxEvent::LabelsChanged(_)
            | MailboxEvent::SharedLabelsChanged
            | MailboxEvent::ChannelsChanged
            | MailboxEvent::AccountsChanged => self.rebuild(cx),
            _ => {}
        }
    }

    fn on_picker_event(
        &mut self,
        _picker: Entity<Picker>,
        event: &PickerEvent,
        cx: &mut Context<Self>,
    ) {
        let PickerEvent::Chosen { index, .. } = event else {
            self.rebuild(cx);
            return;
        };
        let (Some(choice), Some(mark)) = (self.choices.get(*index), self.marks.get(*index)) else {
            return;
        };
        let channel = match choice {
            Choice::Channel(id) => Some(Ok(*id)),
            Choice::NewChannel(name) => Some(Err(name.clone())),
            _ => None,
        };
        if let Some(channel) = channel {
            let targets = self.targets.clone();
            self.mailbox.update(cx, |mailbox, cx| {
                mailbox.file_in_channel(targets, channel, cx)
            });
            return;
        }
        let data = LabelData::snapshot(self.mailbox.read(cx));
        let view = self.mailbox.read(cx).query().view.clone();
        if let Choice::NewLabel(account, name) = choice.clone() {
            let (kind, targets) = (self.kind, self.targets.clone());
            self.mailbox.update(cx, |mailbox, cx| {
                mailbox.create_label(account, name, cx, move |mailbox, label, cx| {
                    let choice = Choice::Label(account, label);
                    for action in plan(kind, &choice, Mark::None, &targets, &data, &view) {
                        mailbox.dispatch(action, cx);
                    }
                })
            });
            return;
        }
        let actions = plan(self.kind, choice, *mark, &self.targets, &data, &view);
        self.mailbox.update(cx, |mailbox, cx| {
            for action in actions {
                mailbox.dispatch(action, cx);
            }
        });
    }
}

impl Render for LabelPicker {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.picker.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::shared::SharedLabelLink;
    use rumomail_core::{LabelKind, ThreadId, Timestamp};

    fn account(id: i64, email: &str, alias: &str) -> Account {
        let mut account: Account = serde_json::from_value(serde_json::json!({
            "id": id,
            "email": email,
            "display_name": "",
            "position": id,
            "color_index": id,
            "signature": "",
            "authenticated": true,
            "created_at": 0,
        }))
        .expect("account fixture");
        account.alias = Some(alias.to_owned());
        account
    }

    fn label(account: i64, id: &str, name: &str) -> Label {
        Label {
            account_id: AccountId(account),
            id: LabelId::new(id),
            name: name.to_owned(),
            kind: if system_label_display_name(id).is_some() {
                LabelKind::System
            } else {
                LabelKind::User
            },
            color: None,
            show_in_sidebar: true,
            threads_total: 0,
            threads_unread: 0,
            local: Default::default(),
        }
    }

    fn key(account: i64, thread: &str) -> ThreadKey {
        ThreadKey {
            account_id: AccountId(account),
            thread_id: ThreadId::new(thread),
        }
    }

    fn summary(account: i64, thread: &str, labels: &[&str]) -> ThreadSummary {
        ThreadSummary {
            local: Default::default(),
            key: key(account, thread),
            subject: String::new(),
            snippet: String::new(),
            participants: Vec::new(),
            last_date: Timestamp::from_millis(0),
            message_count: 1,
            unread: false,
            starred: false,
            important: false,
            has_attachments: false,
            has_draft: false,
            label_ids: labels.iter().map(|l| LabelId::new(*l)).collect(),
        }
    }

    fn data() -> LabelData {
        let shared = SharedLabel {
            id: SharedLabelId(7),
            name: "Travel".into(),
            color: None,
            position: 0,
            show_in_sidebar: true,
            links: vec![SharedLabelLink {
                account_id: AccountId(1),
                label_id: LabelId::new("L_travel_1"),
            }],
            threads_total: 0,
            threads_unread: 0,
        };
        LabelData {
            accounts: vec![
                account(1, "ada@work.example", "Work"),
                account(2, "ada@home.example", "Home"),
            ],
            labels: HashMap::from([
                (
                    AccountId(1),
                    vec![
                        label(1, "INBOX", "INBOX"),
                        label(1, "L_travel_1", "Travel"),
                        label(1, "L_rec", "receipts"),
                        label(1, "L_cli", "Clients/Acme"),
                    ],
                ),
                (AccountId(2), vec![label(2, "L_fam", "Family")]),
            ]),
            shared: vec![shared],
            channels: Vec::new(),
        }
    }

    fn titles(entries: &[(PickerItem, Choice)]) -> Vec<(String, String, Mark)> {
        entries
            .iter()
            .map(|(item, _)| (item.title.to_string(), item.detail.to_string(), item.mark))
            .collect()
    }

    #[test]
    fn label_rows_list_shared_first_then_each_target_account() {
        let data = data();
        let targets = vec![key(1, "a"), key(1, "b"), key(2, "c")];
        let known = vec![
            summary(1, "a", &["INBOX", "L_travel_1", "L_rec"]),
            summary(1, "b", &["INBOX", "L_rec"]),
            summary(2, "c", &["INBOX"]),
        ];
        let entries = build_entries(PickerKind::Label, &data, &targets, &known);
        let s = |a: &str, b: &str, m: Mark| (a.to_owned(), b.to_owned(), m);
        assert_eq!(
            titles(&entries),
            vec![
                // One of three targets carries the shared label.
                s("Travel", "Shared · Work", Mark::Some),
                // Sorted by name; the linked "Travel" label is not repeated.
                s("Clients/Acme", "Work", Mark::None),
                // Both threads of the Work account carry it.
                s("receipts", "Work", Mark::All),
                s("Family", "Home", Mark::None),
            ]
        );
        assert_eq!(entries[0].1, Choice::Shared(SharedLabelId(7)));
        assert_eq!(
            entries[2].1,
            Choice::Label(AccountId(1), LabelId::new("L_rec"))
        );

        // Only accounts with a target are listed.
        let entries = build_entries(PickerKind::Label, &data, &targets[..2], &known[..2]);
        assert!(!titles(&entries).iter().any(|(title, ..)| title == "Family"));
        // A target whose labels are not known yet can never read as "all".
        let entries = build_entries(PickerKind::Label, &data, &targets[..2], &known[..1]);
        assert_eq!(titles(&entries)[2], s("receipts", "Work", Mark::Some));
    }

    #[test]
    fn move_rows_add_inbox_trash_and_spam_without_a_check_column() {
        let data = data();
        let entries = build_entries(PickerKind::Move, &data, &[key(2, "c")], &[]);
        let rows: Vec<String> = entries.iter().map(|(i, _)| i.title.to_string()).collect();
        assert_eq!(rows, vec!["Inbox", "Travel", "Family", "Trash", "Spam"]);
        assert!(entries.iter().all(|(item, _)| item.mark == Mark::Hidden));
    }

    #[test]
    fn label_plans_toggle_per_account_and_shared() {
        let data = data();
        let targets = vec![key(1, "a"), key(2, "c"), key(1, "b")];
        let inbox = MailboxView::inbox();
        let rec = Choice::Label(AccountId(1), LabelId::new("L_rec"));
        // Adding an account label only touches that account's threads.
        assert_eq!(
            plan(PickerKind::Label, &rec, Mark::Some, &targets, &data, &inbox),
            vec![MailAction::ModifyLabels {
                threads: vec![key(1, "a"), key(1, "b")],
                delta: LabelDelta::new(&["L_rec"], &[]),
            }]
        );
        // Fully applied: the same row removes it.
        assert_eq!(
            plan(PickerKind::Label, &rec, Mark::All, &targets, &data, &inbox),
            vec![MailAction::ModifyLabels {
                threads: vec![key(1, "a"), key(1, "b")],
                delta: LabelDelta::new(&[], &["L_rec"]),
            }]
        );
        // A shared label goes to every target; the service links accounts.
        let travel = Choice::Shared(SharedLabelId(7));
        assert_eq!(
            plan(
                PickerKind::Label,
                &travel,
                Mark::None,
                &targets,
                &data,
                &inbox
            ),
            vec![MailAction::ModifySharedLabels {
                threads: targets.clone(),
                add: vec![SharedLabelId(7)],
                remove: vec![],
            }]
        );
        assert_eq!(
            plan(
                PickerKind::Label,
                &travel,
                Mark::All,
                &targets,
                &data,
                &inbox
            ),
            vec![MailAction::ModifySharedLabels {
                threads: targets.clone(),
                add: vec![],
                remove: vec![SharedLabelId(7)],
            }]
        );
        assert!(plan(PickerKind::Label, &travel, Mark::None, &[], &data, &inbox).is_empty());
    }

    #[test]
    fn move_plans_take_threads_out_of_the_view() {
        let data = data();
        let one = vec![key(1, "a")];
        let inbox = MailboxView::inbox();
        let rec = Choice::Label(AccountId(1), LabelId::new("L_rec"));
        assert_eq!(
            plan(PickerKind::Move, &rec, Mark::Hidden, &one, &data, &inbox),
            vec![MailAction::Move {
                threads: one.clone(),
                from: Some(LabelId::new("INBOX")),
                to: LabelId::new("L_rec"),
            }]
        );
        // From a user label view the source is that label.
        let clients = MailboxView::label("L_cli");
        assert_eq!(
            plan(PickerKind::Move, &rec, Mark::Hidden, &one, &data, &clients),
            vec![MailAction::Move {
                threads: one.clone(),
                from: Some(LabelId::new("L_cli")),
                to: LabelId::new("L_rec"),
            }]
        );
        // Moving to the label already shown just keeps it.
        let rec_view = MailboxView::label("L_rec");
        assert_eq!(
            plan(PickerKind::Move, &rec, Mark::Hidden, &one, &data, &rec_view),
            vec![MailAction::Move {
                threads: one.clone(),
                from: None,
                to: LabelId::new("L_rec"),
            }]
        );
        // Starred is not a place: the thread leaves the Inbox instead.
        let starred = MailboxView::label(system_labels::STARRED);
        assert_eq!(
            move_source(&starred, &data.shared, AccountId(1)).as_str(),
            "INBOX"
        );
        // Back to the Inbox.
        assert_eq!(
            plan(
                PickerKind::Move,
                &Choice::Inbox,
                Mark::Hidden,
                &one,
                &data,
                &clients
            ),
            vec![MailAction::Move {
                threads: one.clone(),
                from: Some(LabelId::new("L_cli")),
                to: LabelId::new("INBOX"),
            }]
        );
        assert_eq!(
            plan(
                PickerKind::Move,
                &Choice::Inbox,
                Mark::Hidden,
                &one,
                &data,
                &starred
            ),
            vec![MailAction::Unarchive {
                threads: one.clone()
            }]
        );
        assert_eq!(
            plan(
                PickerKind::Move,
                &Choice::Trash,
                Mark::Hidden,
                &one,
                &data,
                &inbox
            ),
            vec![MailAction::Trash {
                threads: one.clone()
            }]
        );
    }

    #[test]
    fn moving_to_a_shared_label_uses_the_link_or_creates_it() {
        let data = data();
        let targets = vec![key(1, "a"), key(2, "c")];
        let travel = Choice::Shared(SharedLabelId(7));
        let inbox = MailboxView::inbox();
        assert_eq!(
            plan(
                PickerKind::Move,
                &travel,
                Mark::Hidden,
                &targets,
                &data,
                &inbox
            ),
            vec![
                // Linked in account 1: an ordinary move.
                MailAction::Move {
                    threads: vec![key(1, "a")],
                    from: Some(LabelId::new("INBOX")),
                    to: LabelId::new("L_travel_1"),
                },
                // Not linked in account 2 yet: the service links it first.
                MailAction::ModifySharedLabels {
                    threads: vec![key(2, "c")],
                    add: vec![SharedLabelId(7)],
                    remove: vec![],
                },
                MailAction::ModifyLabels {
                    threads: vec![key(2, "c")],
                    delta: LabelDelta::new(&[], &["INBOX"]),
                },
            ]
        );
        // In the shared label's own view the source is the linked label, so
        // moving to an account label takes the thread out of the shared one.
        let shared_view = MailboxView::SharedLabel(SharedLabelId(7));
        assert_eq!(
            move_source(&shared_view, &data.shared, AccountId(1)).as_str(),
            "L_travel_1"
        );
        assert_eq!(
            move_source(&shared_view, &data.shared, AccountId(2)).as_str(),
            "INBOX"
        );
    }
}

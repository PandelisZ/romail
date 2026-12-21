//! What the reader does to a conversation besides showing it: snooze and
//! mute, unsubscribe, block the sender, print, retry a failed change, and
//! the sender card.
//!
//! | key | what |
//! |---|---|
//! | `h` / `shift-h` | snooze… / bring back now |
//! | `m` | mute / unmute |
//! | `cmd-shift-p` | print or save as PDF |
//! | `b` | the sender of the current message: history, conversations, block |
//! | `alt-r` | retry the change that failed |
//!
//! Unsubscribing and blocking are always asked about first: the dialog
//! names who will be contacted and how, and nothing leaves before `enter`
//! on the row that says so (`escape`, or the Cancel row, does nothing).
//! The dialogs are [`Picker`]s hosted like the label picker.
//!
//! Printing hands a [`PrintDocument`] to the platform's [`Printer`]. The
//! document is rebuilt from the service on the background executor (the
//! reader keeps only the prepared rows of a body, see `load_thread`), with
//! the bodies as the display-safe blocks of `MailService::render_body`:
//! nothing remote is fetched for a print-out either.

use super::{LoadedThread, Reader, address_list, address_text, is_safe_link};
use crate::format;
use crate::keymap::display_keys;
use crate::state::AppState;
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Button, Icon, IconName};
use crate::ui::thread_list::picker::{Picker, PickerEvent, PickerItem};
use crate::ui::thread_list::snooze::{SnoozePicker, format_when};
use crate::ui::thread_list::views::{self, MailViews};
use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, DismissEvent, Entity, Focusable,
    Global, SharedString, Subscription, Window, div, prelude::*, px,
};
use romail_core::contacts::Contact;
use romail_core::platform::{PrintDocument, PrintMessage, Printer};
use romail_core::query::AccountScope;
use romail_core::unsubscribe::{UnsubscribeMethod, UnsubscribeOutcome};
use romail_core::{AccountId, MessageId, RenderedBody, ThreadDetail, ThreadKey, Timestamp};
use std::collections::HashSet;
use std::sync::Arc;

struct GlobalPrinter(Arc<dyn Printer>);
impl Global for GlobalPrinter {}

/// Use `printer` for `cmd-shift-p` (the app registers the AppKit one; tests a
/// recorder). Without a call the AppKit printer is used.
pub fn set_printer(cx: &mut App, printer: Arc<dyn Printer>) {
    cx.set_global(GlobalPrinter(printer));
}

fn printer(cx: &App) -> Arc<dyn Printer> {
    match cx.try_global::<GlobalPrinter>() {
        Some(global) => global.0.clone(),
        None => Arc::new(romail_platform::print::AppKitPrinter::new()),
    }
}

/// A conversation as the printer wants it. `bodies` are the rendered
/// bodies of `detail.messages`, in order.
pub fn build_print_document(
    detail: &ThreadDetail,
    bodies: Vec<RenderedBody>,
    account: &str,
) -> PrintDocument {
    let title = match detail.summary.subject.trim() {
        "" => "(no subject)".to_owned(),
        subject => subject.to_owned(),
    };
    let messages = detail
        .messages
        .iter()
        .zip(bodies)
        .map(|(entry, body)| {
            let message = &entry.message;
            let mut recipients = Vec::new();
            for (label, addresses) in [("To", &message.to), ("Cc", &message.cc)] {
                if !addresses.is_empty() {
                    recipients.push(format!("{label}: {}", address_list(addresses)));
                }
            }
            PrintMessage {
                from: address_text(&message.from),
                recipients,
                date: format::full_date(message.date),
                body,
                attachments: message
                    .attachments
                    .iter()
                    .filter(|attachment| !attachment.inline)
                    .map(|attachment| {
                        format!(
                            "{} ({})",
                            attachment.filename,
                            format::file_size(attachment.size)
                        )
                    })
                    .collect(),
            }
        })
        .collect();
    PrintDocument {
        title,
        account: account.to_owned(),
        messages,
    }
}

/// `cmd-shift-p`: print the conversation `key` (or save it as a PDF from the
/// print panel). Works from the list as well as from the reader.
pub fn print_thread(key: ThreadKey, cx: &mut App) {
    let service = AppState::service(cx);
    let printer = printer(cx);
    let account = AppState::mailbox(cx)
        .read(cx)
        .account(key.account_id)
        .map(|account| account.email.clone())
        .unwrap_or_default();
    cx.spawn(async move |cx| {
        let result = cx
            .background_spawn(async move {
                let detail = service.load_thread(&key)?;
                let bodies = detail
                    .messages
                    .iter()
                    .map(|entry| {
                        entry
                            .body
                            .as_ref()
                            .map(|body| service.render_body(body))
                            .unwrap_or_default()
                    })
                    .collect();
                let document = build_print_document(&detail, bodies, &account);
                printer.print(&document)
            })
            .await;
        if let Err(error) = result {
            tracing::warn!(%error, "printing failed");
            cx.update(|cx| {
                toast::show(Toast::error(format!("Could not print: {error}")), cx);
            });
        }
    })
    .detach();
}

/// What a row of a hosted dialog does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Cancel,
    Unsubscribe {
        message: MessageId,
    },
    /// Ask before blocking.
    AskBlock {
        account: AccountId,
        email: String,
    },
    Block {
        account: AccountId,
        email: String,
    },
    Unblock {
        account: AccountId,
        email: String,
    },
    ShowConversations {
        email: String,
    },
    CopyAddress {
        email: String,
    },
    /// The contact sheet ("Edit contact details…", "Add note…").
    EditContact {
        email: String,
        name: String,
        note: bool,
    },
}

struct HostedChoice {
    view: Entity<Picker>,
    choices: Vec<Choice>,
    _subscriptions: [Subscription; 2],
}

struct HostedSnooze {
    view: Entity<SnoozePicker>,
    _subscription: Subscription,
}

/// The reader's state for this module.
pub struct Extras {
    pub(super) views: Entity<MailViews>,
    snooze: Option<HostedSnooze>,
    choice: Option<HostedChoice>,
    /// Messages an unsubscribe went out for in this session: their banner
    /// says so instead of offering it again.
    unsubscribed: HashSet<MessageId>,
    /// An unsubscribe request is in flight.
    unsubscribing: bool,
}

impl Extras {
    pub(super) fn new(cx: &mut Context<Reader>) -> (Self, Subscription) {
        let views = MailViews::global(cx);
        let subscription = cx.observe(&views, |_, _, cx| cx.notify());
        (
            Self {
                views,
                snooze: None,
                choice: None,
                unsubscribed: HashSet::new(),
                unsubscribing: false,
            },
            subscription,
        )
    }

    /// The dialog on screen, for the reader's overlay layer.
    pub(super) fn overlay(&self) -> Option<gpui::AnyView> {
        if let Some(hosted) = &self.snooze {
            return Some(hosted.view.clone().into());
        }
        self.choice
            .as_ref()
            .map(|hosted| hosted.view.clone().into())
    }

    /// Drop the dialogs; true when one was open.
    pub(super) fn close(&mut self) -> bool {
        self.snooze.take().is_some() | self.choice.take().is_some()
    }
}

/// The newest message that offers a way to unsubscribe, with the way.
pub fn unsubscribe_target(thread: &LoadedThread) -> Option<(usize, UnsubscribeMethod)> {
    thread
        .detail
        .messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, entry)| !entry.message.is_draft())
        .find_map(|(index, entry)| {
            let method = entry.message.unsubscribe.as_ref()?.method()?;
            Some((index, method))
        })
}

/// What confirming will do, in the words of the dialog.
pub fn unsubscribe_explanation(method: &UnsubscribeMethod) -> String {
    let to = method.destination();
    match method {
        UnsubscribeMethod::OneClick { .. } => {
            format!("Sends an unsubscribe request to {to}")
        }
        UnsubscribeMethod::Mail { .. } => format!("Sends an unsubscribe email to {to}"),
        UnsubscribeMethod::OpenPage { .. } => {
            format!("Opens the unsubscribe page of {to} in your browser")
        }
    }
}

impl Reader {
    /// The open snooze dialog, if any.
    pub fn snooze_picker(&self) -> Option<&Entity<SnoozePicker>> {
        self.extras.snooze.as_ref().map(|hosted| &hosted.view)
    }

    /// The open confirmation or sender dialog with what its rows do.
    pub fn choice_picker(&self) -> Option<(&Entity<Picker>, &[Choice])> {
        self.extras
            .choice
            .as_ref()
            .map(|hosted| (&hosted.view, hosted.choices.as_slice()))
    }

    fn open_key(&self) -> Option<ThreadKey> {
        self.thread
            .as_ref()
            .map(|thread| thread.detail.summary.key.clone())
    }

    // ---- snooze and mute ----

    pub(super) fn snooze(
        &mut self,
        _: &crate::keymap::Snooze,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self.open_key() else {
            return;
        };
        self.close_pickers(window, cx);
        let view = cx.new(|cx| SnoozePicker::new(vec![key], window, cx));
        let subscription =
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_pickers(window, cx);
            });
        window.focus(&view.focus_handle(cx), cx);
        self.extras.snooze = Some(HostedSnooze {
            view,
            _subscription: subscription,
        });
        cx.notify();
    }

    pub(super) fn unsnooze(
        &mut self,
        _: &crate::keymap::Unsnooze,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(key) = self.open_key() {
            crate::ui::thread_list::unsnooze_threads(&self.mailbox, vec![key], cx);
        }
    }

    pub(super) fn toggle_mute(
        &mut self,
        _: &crate::keymap::ToggleMute,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(key) = self.open_key() {
            crate::ui::thread_list::toggle_mute(&self.mailbox, vec![key], cx);
        }
    }

    pub(super) fn print(
        &mut self,
        _: &crate::keymap::Print,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(key) = self.open_key() {
            print_thread(key, cx);
        }
    }

    pub(super) fn retry_failed(
        &mut self,
        _: &crate::ui::thread_list::RetryFailed,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self.open_key() else {
            return;
        };
        let retried = self
            .extras
            .views
            .update(cx, |views, cx| views.retry_threads(&[key], cx));
        if retried == 0 {
            toast::show(Toast::new("No change to this conversation has failed"), cx);
        }
    }

    // ---- dialogs ----

    fn open_choice(
        &mut self,
        title: String,
        rows: Vec<(PickerItem, Choice)>,
        confirm: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_pickers(window, cx);
        let (items, choices): (Vec<PickerItem>, Vec<Choice>) = rows.into_iter().unzip();
        // A yes/no question is a question, not a search: it is titled
        // with it and has no filter field.
        let question = confirm == "confirm";
        let view = cx.new(|cx| {
            let picker = Picker::new(title.clone(), items, window, cx)
                .confirm_hint(confirm)
                .empty_text("Nothing matches");
            if question {
                picker.question(title)
            } else {
                picker
            }
        });
        let subscriptions = [
            cx.subscribe_in(&view, window, |this, _, event: &PickerEvent, window, cx| {
                let PickerEvent::Chosen { index, .. } = event else {
                    return;
                };
                let choice = this
                    .extras
                    .choice
                    .as_ref()
                    .and_then(|hosted| hosted.choices.get(*index).cloned());
                if let Some(choice) = choice {
                    this.run_choice(choice, window, cx);
                }
            }),
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_pickers(window, cx);
            }),
        ];
        window.focus(&view.focus_handle(cx), cx);
        self.extras.choice = Some(HostedChoice {
            view,
            choices,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    fn run_choice(&mut self, choice: Choice, window: &mut Window, cx: &mut Context<Self>) {
        match choice {
            Choice::Cancel => {}
            Choice::Unsubscribe { message } => self.unsubscribe_now(message, cx),
            Choice::AskBlock { account, email } => {
                // The dialog that was answered closes first.
                cx.defer_in(window, move |this, window, cx| {
                    this.confirm_block(account, email, window, cx);
                });
            }
            Choice::Block { account, email } => self.block_now(account, email, cx),
            Choice::Unblock { account, email } => self.unblock_now(account, email, cx),
            Choice::ShowConversations { email } => {
                MailViews::leave(cx);
                views::open_contact(&self.mailbox, &email, None, cx);
            }
            Choice::CopyAddress { email } => {
                cx.write_to_clipboard(ClipboardItem::new_string(email));
                toast::show(Toast::copied("Address copied"), cx);
            }
            Choice::EditContact { email, name, note } => {
                let start = if note {
                    crate::ui::contact_sheet::Start::Note
                } else {
                    crate::ui::contact_sheet::Start::Details
                };
                // The picker that was answered closes first.
                cx.defer_in(window, move |_, window, cx| {
                    crate::ui::contact_sheet::open(&email, Some(&name), start, window, cx);
                });
            }
        }
    }

    // ---- unsubscribe ----

    /// Ask whether to unsubscribe from the list of the open conversation.
    /// Public for the shell: the command also runs while the keyboard is in
    /// the conversation list, on the conversation the reader previews.
    pub fn confirm_unsubscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.thread.clone() else {
            toast::show(Toast::new(self.nothing_open()), cx);
            return;
        };
        let Some((index, method)) = unsubscribe_target(&thread) else {
            toast::show(
                Toast::new("This conversation does not offer a way to unsubscribe"),
                cx,
            );
            return;
        };
        let entry = &thread.detail.messages[index];
        let sender = entry.message.from.display().to_owned();
        let rows = vec![
            (
                PickerItem::new("Unsubscribe", unsubscribe_explanation(&method))
                    .icon(IconName::Mail),
                Choice::Unsubscribe {
                    message: entry.message.id.clone(),
                },
            ),
            (
                PickerItem::new("Cancel", "Nothing is sent").icon(IconName::Close),
                Choice::Cancel,
            ),
        ];
        self.open_choice(
            format!("Unsubscribe from {sender}?"),
            rows,
            "confirm",
            window,
            cx,
        );
    }

    fn unsubscribe_now(&mut self, message: MessageId, cx: &mut Context<Self>) {
        let Some(key) = self.open_key() else {
            return;
        };
        if self.extras.unsubscribing {
            return;
        }
        self.extras.unsubscribing = true;
        let service = self.service.clone();
        let cancel = self.cancel.clone();
        let id = message.clone();
        let key_for_log = key.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { service.unsubscribe(&key, &id, &cancel) })
                .await;
            this.update(cx, |this, cx| {
                this.extras.unsubscribing = false;
                if result.is_ok() {
                    crate::ui::learn::note(
                        romail_core::learn::ActivityNote::new(
                            romail_core::learn::ActivityKind::Unsubscribed,
                            crate::ui::learn::source(cx),
                            vec![key_for_log.clone()],
                        )
                        .message(message.clone()),
                        cx,
                    );
                }
                let toast = match result {
                    Ok(UnsubscribeOutcome::Requested) => {
                        this.extras.unsubscribed.insert(message);
                        Toast::new("Unsubscribe request sent")
                    }
                    Ok(UnsubscribeOutcome::MailQueued) => {
                        this.extras.unsubscribed.insert(message);
                        Toast::new("Unsubscribe email queued")
                    }
                    Ok(UnsubscribeOutcome::OpenPage { url }) => {
                        // The address came from a mail header: only ever
                        // http(s), and only after the user confirmed.
                        if is_safe_link(&url) {
                            cx.open_url(&url);
                            this.extras.unsubscribed.insert(message);
                            Toast::new("Finish unsubscribing in your browser")
                        } else {
                            Toast::error("The unsubscribe link of this message is not usable")
                        }
                    }
                    Err(error) => Toast::error(format!("Could not unsubscribe: {error}")),
                };
                toast::show(toast, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ---- block ----

    /// Ask whether to block the sender of the current message; when that
    /// one is the user's own (the reply at the end of a conversation), the
    /// newest correspondent of the conversation. Says so when there is
    /// nobody to block. Public for the shell, like
    /// [`Reader::confirm_unsubscribe`].
    pub fn confirm_block_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.thread.is_none() {
            toast::show(Toast::new(self.nothing_open()), cx);
            return;
        }
        let sender = self
            .current_sender(cx)
            .or_else(|| self.newest_correspondent(cx));
        let Some((account, email, _)) = sender else {
            toast::show(
                Toast::new("Every message here is yours: there is nobody to block"),
                cx,
            );
            return;
        };
        self.confirm_block(account, email, window, cx);
    }

    /// A18: whom "VIP" applies to from the reader: the sender of the
    /// current message, else the newest correspondent of the conversation.
    /// `(address, display name)`.
    pub fn vip_target(&self, cx: &App) -> Option<(String, String)> {
        self.thread.as_ref()?;
        self.current_sender(cx)
            .or_else(|| self.newest_correspondent(cx))
            .map(|(_, email, name)| (email, name))
    }

    /// What to say when a command needs a conversation and none is shown.
    fn nothing_open(&self) -> &'static str {
        if self.loading {
            "The conversation is still loading"
        } else {
            "Select a conversation first"
        }
    }

    /// The sender of the newest message that is not the user's own.
    fn newest_correspondent(&self, cx: &App) -> Option<(AccountId, String, String)> {
        let thread = self.thread.as_ref()?;
        let account = thread.detail.summary.key.account_id;
        let me = self
            .mailbox
            .read(cx)
            .account(account)
            .map(|account| account.email.clone());
        thread
            .detail
            .messages
            .iter()
            .rev()
            .map(|entry| &entry.message.from)
            .find(|from| !me.as_ref().is_some_and(|me| from.same_mailbox(me)))
            .filter(|from| !from.email.trim().is_empty())
            .map(|from| {
                (
                    account,
                    from.email.trim().to_ascii_lowercase(),
                    from.display().to_owned(),
                )
            })
    }

    fn confirm_block(
        &mut self,
        account: AccountId,
        email: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows = vec![
            (
                PickerItem::new("Block sender", "New mail from this address skips the Inbox")
                    .icon(IconName::Spam),
                Choice::Block {
                    account,
                    email: email.clone(),
                },
            ),
            (
                PickerItem::new("Cancel", "Nothing changes").icon(IconName::Close),
                Choice::Cancel,
            ),
        ];
        self.open_choice(format!("Block {email}?"), rows, "confirm", window, cx);
    }

    fn block_now(&mut self, account: AccountId, email: String, cx: &mut Context<Self>) {
        let service = self.service.clone();
        cx.spawn(async move |_, cx| {
            let address = email.clone();
            let result = cx
                .background_spawn(async move { service.block_sender(account, &address) })
                .await;
            cx.update(|cx| {
                let toast = match result {
                    Ok(outcome) if outcome.server_filter => {
                        Toast::new(format!("Blocked {email} (a Gmail filter was added)"))
                    }
                    Ok(_) => Toast::new(format!("Blocked {email} on this Mac")),
                    Err(error) => Toast::error(format!("Could not block {email}: {error}")),
                };
                toast::show(toast, cx);
            });
        })
        .detach();
    }

    fn unblock_now(&mut self, account: AccountId, email: String, cx: &mut Context<Self>) {
        let service = self.service.clone();
        cx.spawn(async move |_, cx| {
            let address = email.clone();
            let result = cx
                .background_spawn(async move { service.unblock_sender(account, &address) })
                .await;
            cx.update(|cx| {
                let toast = match result {
                    Ok(true) => Toast::new(format!("Unblocked {email}")),
                    Ok(false) => Toast::new(format!("{email} was not blocked")),
                    Err(error) => Toast::error(format!("Could not unblock {email}: {error}")),
                };
                toast::show(toast, cx);
            });
        })
        .detach();
    }

    // ---- the sender card ----

    /// `(account, address, display name)` of the sender of the message
    /// under the cursor; `None` for the user's own messages.
    fn current_sender(&self, cx: &App) -> Option<(AccountId, String, String)> {
        let thread = self.thread.as_ref()?;
        let entry = thread.detail.messages.get(self.message_cursor)?;
        let account = thread.detail.summary.key.account_id;
        let me = self
            .mailbox
            .read(cx)
            .account(account)
            .map(|account| account.email.clone());
        if me.is_some_and(|me| entry.message.from.same_mailbox(&me)) {
            return None;
        }
        Some((
            account,
            entry.message.from.email.trim().to_ascii_lowercase(),
            entry.message.from.display().to_owned(),
        ))
    }

    /// `b`: the sender of the current message.
    pub(super) fn peek_current_sender(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.current_sender(cx) {
            Some((account, email, name)) => self.peek_sender(account, email, name, window, cx),
            None => {
                toast::show(Toast::new("You sent this message"), cx);
            }
        }
    }

    /// Show what is known about a correspondent, with what can be done:
    /// their conversations, copy the address, block or unblock. The entry
    /// point for anything that wants to peek at a sender (a click on a
    /// name, a hover card).
    pub fn peek_sender(
        &mut self,
        account: AccountId,
        email: String,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = AppState::store(cx);
        let scope = self.mailbox.read(cx).scope();
        let address = email.clone();
        cx.spawn_in(window, async move |this, cx| {
            let (contact, blocked, meta) = cx
                .background_spawn(async move {
                    let contact = store.get_contact(scope, &address).ok().flatten();
                    let meta = store.get_contact_meta(&address).ok().flatten();
                    let blocked = store
                        .list_blocked_senders(AccountScope::One(account))
                        .map(|blocked| {
                            blocked
                                .iter()
                                .any(|sender| sender.email.eq_ignore_ascii_case(&address))
                        })
                        .unwrap_or(false);
                    (contact, blocked, meta)
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                let (title, rows) = sender_card(
                    account,
                    &email,
                    &name,
                    contact.as_ref(),
                    meta.as_ref(),
                    blocked,
                );
                this.open_choice(title, rows, "choose", window, cx);
            })
            .ok();
        })
        .detach();
    }

    // ---- rendering ----

    /// Notices under the subject: a change that failed (with Retry), the
    /// snooze and mute state, and the way to unsubscribe.
    pub(super) fn render_notices(
        &self,
        thread: &LoadedThread,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = Theme::get(cx).clone();
        let summary = &thread.detail.summary;
        let views = self.extras.views.read(cx);
        let mut notices: Vec<AnyElement> = Vec::new();
        let notice = |id: &'static str, color: gpui::Hsla, icon: IconName, text: SharedString| {
            div()
                .id(id)
                .role(gpui::Role::Note)
                .aria_label(text.clone())
                .flex()
                .items_center()
                .gap(space::S2)
                .px(space::S3)
                .py(space::S1_5)
                .rounded(radius::MD)
                .border_1()
                .border_color(color.opacity(0.35))
                .bg(color.opacity(0.08))
                .text_size(text::SM)
                .text_color(theme.text_muted)
                .child(Icon::new(icon).size(px(13.)).color(color))
                .child(div().flex_1().min_w_0().child(text))
        };
        if let Some((id, error)) = views.failure(&summary.key) {
            notices.push(
                notice(
                    "reader-failed",
                    theme.danger,
                    IconName::Warning,
                    format!("A change to this conversation was not saved: {error}").into(),
                )
                .child(
                    Button::new("reader-retry", "Retry")
                        .small()
                        .key(display_keys("alt-r"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.extras
                                .views
                                .update(cx, |views, cx| views.retry(id, cx));
                        })),
                )
                .into_any_element(),
            );
        } else if views.is_waiting(&summary.key) {
            notices.push(
                notice(
                    "reader-waiting",
                    theme.text_faint,
                    IconName::Refresh,
                    "A change to this conversation is waiting to be saved".into(),
                )
                .into_any_element(),
            );
        }
        if let Some(until) = summary.local.snoozed_until {
            notices.push(
                notice(
                    "reader-snoozed",
                    theme.warning,
                    IconName::Clock,
                    format!("Snoozed until {}", format_when(until, Timestamp::now())).into(),
                )
                .child(
                    Button::new("reader-unsnooze", "Bring back")
                        .small()
                        .ghost()
                        .key(display_keys("shift-h"))
                        .action(Box::new(crate::keymap::Unsnooze)),
                )
                .into_any_element(),
            );
        }
        if summary.local.muted {
            notices.push(
                notice(
                    "reader-muted",
                    theme.text_faint,
                    IconName::MailOpen,
                    "Muted: new replies stay out of the Inbox".into(),
                )
                .child(
                    Button::new("reader-unmute", "Unmute")
                        .small()
                        .ghost()
                        .key(display_keys("m"))
                        .action(Box::new(crate::keymap::ToggleMute)),
                )
                .into_any_element(),
            );
        }
        if let Some((index, method)) = unsubscribe_target(thread) {
            let entry = &thread.detail.messages[index];
            let done = self.extras.unsubscribed.contains(&entry.message.id);
            let text: SharedString = if done {
                "You asked to be unsubscribed from this list".into()
            } else {
                format!("Mailing list from {}", one_word_host(method.destination())).into()
            };
            notices.push(
                notice("reader-unsubscribe", theme.accent, IconName::Mail, text)
                    .when(!done, |el| {
                        el.child(
                            Button::new("reader-unsubscribe-button", "Unsubscribe…")
                                .small()
                                .ghost()
                                .disabled(self.extras.unsubscribing)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_unsubscribe(window, cx);
                                })),
                        )
                    })
                    .into_any_element(),
            );
        }
        notices
    }
}

/// Header-derived text shown in a notice: bounded, one line.
fn one_word_host(destination: &str) -> String {
    destination
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect()
}

/// Title and rows of the sender card. `meta`: what the user noted about
/// them (its title and company join the card's title).
pub fn sender_card(
    account: AccountId,
    email: &str,
    name: &str,
    contact: Option<&Contact>,
    meta: Option<&romail_core::contacts::ContactMeta>,
    blocked: bool,
) -> (String, Vec<(PickerItem, Choice)>) {
    let history = match contact {
        Some(contact) => {
            let mut parts = Vec::new();
            if contact.received_count > 0 {
                parts.push(format!("{} received", contact.received_count));
            }
            if contact.sent_count > 0 {
                parts.push(format!("{} sent", contact.sent_count));
            }
            parts.push(format!(
                "last {}",
                format::list_date(contact.last_seen, Timestamp::now())
            ));
            parts.join(" · ")
        }
        None => "no history yet".to_owned(),
    };
    let who = if name.trim().is_empty() || name.eq_ignore_ascii_case(email) {
        email.to_owned()
    } else {
        format!("{name} <{email}>")
    };
    let role: Vec<&str> = meta
        .map(|m| {
            [m.title.as_deref(), m.company.as_deref()]
                .into_iter()
                .flatten()
                .collect()
        })
        .unwrap_or_default();
    let title = if role.is_empty() {
        format!("{who} · {history}")
    } else {
        format!("{who} · {} · {history}", role.join(", "))
    };
    let shown_name = if name.trim().is_empty() {
        email.to_owned()
    } else {
        name.to_owned()
    };
    let has_details = meta.is_some_and(|m| !m.is_empty());
    let mut rows = vec![
        (
            PickerItem::new("Show conversations", email.to_owned()).icon(IconName::Mail),
            Choice::ShowConversations {
                email: email.to_owned(),
            },
        ),
        (
            PickerItem::new(
                "Edit contact details…",
                if has_details {
                    "Notes, company, tags"
                } else {
                    "No details yet"
                },
            )
            .icon(IconName::User),
            Choice::EditContact {
                email: email.to_owned(),
                name: shown_name.clone(),
                note: false,
            },
        ),
        (
            PickerItem::new("Add note…", "Dated, kept on this Mac").icon(IconName::Compose),
            Choice::EditContact {
                email: email.to_owned(),
                name: shown_name,
                note: true,
            },
        ),
        (
            PickerItem::new("Copy address", email.to_owned()).icon(IconName::File),
            Choice::CopyAddress {
                email: email.to_owned(),
            },
        ),
    ];
    rows.push(if blocked {
        (
            PickerItem::new("Unblock sender", "Blocked now").icon(IconName::Check),
            Choice::Unblock {
                account,
                email: email.to_owned(),
            },
        )
    } else {
        (
            PickerItem::new("Block sender…", "Asks first").icon(IconName::Spam),
            Choice::AskBlock {
                account,
                email: email.to_owned(),
            },
        )
    });
    (title, rows)
}

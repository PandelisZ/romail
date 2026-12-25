//! Composer-wide pieces that outlive a single composer view: the extra key
//! bindings, the registry of open composers, and "Undo send".
//!
//! `MailService::send_draft` queues the message and returns a
//! [`SendReceipt`]; the message leaves when the undo window
//! (`sync.undo_send_secs`) is over. Until then the toast's Undo button or
//! `cmd-shift-z` cancels it and reopens the draft.

use super::{ComposeIntent, Composer};
use crate::keymap::context;
use crate::state::AppState;
use crate::ui::components::motion::Flourish;
use crate::ui::components::toast::{self, Toast};
use crate::ui::shell::Shell;
use gpui::{App, AppContext as _, Global, KeyBinding, WeakEntity, actions};
use rumomail_core::service::SendReceipt;
use rumomail_core::{DraftId, Timestamp};
use std::time::Duration;

actions!(
    composer,
    [
        /// `cmd-shift-z`: cancel the message that was just sent and reopen it.
        UndoSend,
        /// `cmd-shift-f`: choose the address to send from (every identity of
        /// every account).
        ChooseFrom,
        /// `cmd-shift-o`: move the composer into its own window.
        PopOut,
        /// `cmd-shift-e`: put the quoted original into the editable body.
        EditQuotedText,
        /// `cmd-alt-e`: show or hide a long quoted original (it is sent in
        /// full either way).
        ToggleQuotedText,
        /// `cmd-alt-backspace`: remove the attachment added last.
        RemoveLastAttachment,
        /// `cmd-shift-enter`: choose when the message is sent.
        SendLater,
        /// `cmd-shift-u`: insert or edit the link at the caret or selection
        /// (`cmd-k` stays the palette).
        EditLink,
        /// `cmd-shift-t`: switch between formatted and plain text.
        TogglePlainText,
        /// Take a reopened scheduled message off the schedule for good (it
        /// stays a draft).
        KeepUnscheduled,
    ]
);

/// Keys of the composer's own actions, in GPUI syntax, for hints.
pub mod keys {
    pub const UNDO_SEND: &str = "cmd-shift-z";
    pub const CHOOSE_FROM: &str = "cmd-shift-f";
    pub const POP_OUT: &str = "cmd-shift-o";
    pub const EDIT_QUOTE: &str = "cmd-shift-e";
    pub const TOGGLE_QUOTE: &str = "cmd-alt-e";
    pub const REMOVE_ATTACHMENT: &str = "cmd-alt-backspace";
    pub const SEND_LATER: &str = "cmd-shift-enter";
    pub const EDIT_LINK: &str = "cmd-shift-u";
    pub const PLAIN_TEXT: &str = "cmd-shift-t";
}

/// The toast shown while a send can still be undone never disappears sooner
/// or stays longer than this, whatever the configured window.
const UNDO_TOAST_RANGE: (Duration, Duration) = (Duration::from_secs(4), Duration::from_secs(30));

#[derive(Default)]
struct ComposerGlobal {
    last_send: Option<SendReceipt>,
    open: Vec<WeakEntity<Composer>>,
    /// Scheduled times travelling with a draft from one composer to the
    /// next (pop-out), keyed by draft id.
    schedules: Vec<(DraftId, Timestamp)>,
}

impl Global for ComposerGlobal {}

/// Install the composer's key bindings and the app-level Undo-send handler.
/// Idempotent; called by every composer when it is created, so the app's
/// start-up code does not have to know about it.
pub fn init(cx: &mut App) {
    if cx.has_global::<ComposerGlobal>() {
        return;
    }
    cx.set_global(ComposerGlobal::default());
    let composer = Some(context::COMPOSER);
    crate::keymap::bind_local_keys(
        cx,
        [
            KeyBinding::new(keys::CHOOSE_FROM, ChooseFrom, composer),
            KeyBinding::new(keys::POP_OUT, PopOut, composer),
            KeyBinding::new(keys::EDIT_QUOTE, EditQuotedText, composer),
            KeyBinding::new(keys::TOGGLE_QUOTE, ToggleQuotedText, composer),
            KeyBinding::new(keys::REMOVE_ATTACHMENT, RemoveLastAttachment, composer),
            KeyBinding::new(keys::SEND_LATER, SendLater, composer),
            KeyBinding::new(keys::EDIT_LINK, EditLink, composer),
            KeyBinding::new(keys::PLAIN_TEXT, TogglePlainText, composer),
            // Inside a text field `cmd-shift-z` stays "redo" (deeper context).
            KeyBinding::new(keys::UNDO_SEND, UndoSend, Some(context::ROOT)),
        ],
    );
    cx.on_action(|_: &UndoSend, cx: &mut App| undo_last_send(cx));
}

pub(super) fn register(composer: WeakEntity<Composer>, cx: &mut App) {
    init(cx);
    let global = cx.global_mut::<ComposerGlobal>();
    global.open.retain(|c| c.upgrade().is_some());
    global.open.push(composer);
}

/// A composer that held a reopened scheduled message hands the draft to
/// another one: the time it was scheduled for goes along.
pub(super) fn hand_over_schedule(draft: DraftId, at: Timestamp, cx: &mut App) {
    init(cx);
    let global = cx.global_mut::<ComposerGlobal>();
    global.schedules.retain(|(id, _)| *id != draft);
    global.schedules.push((draft, at));
}

pub(super) fn take_schedule(draft: &DraftId, cx: &mut App) -> Option<Timestamp> {
    let global = cx.try_global::<ComposerGlobal>()?;
    let at = global.schedules.iter().position(|(id, _)| id == draft)?;
    Some(cx.global_mut::<ComposerGlobal>().schedules.remove(at).1)
}

/// Tell the user a message was put on the schedule.
pub(super) fn scheduled(at: Timestamp, cx: &mut App) {
    let when = super::schedule::describe(at, super::schedule::local_clock());
    toast::show(Toast::success(format!("Will be sent {when}")), cx);
}

/// Composers currently open (the modal one, inline ones and windows).
pub fn open_composers(cx: &App) -> Vec<gpui::Entity<Composer>> {
    cx.try_global::<ComposerGlobal>()
        .map(|global| global.open.iter().filter_map(WeakEntity::upgrade).collect())
        .unwrap_or_default()
}

/// Whether a send can still be undone.
pub fn pending_undo(cx: &App) -> Option<SendReceipt> {
    let receipt = cx.try_global::<ComposerGlobal>()?.last_send.clone()?;
    (receipt.sends_at > Timestamp::now()).then_some(receipt)
}

/// Remember a queued send and offer to undo it.
pub(super) fn sent(receipt: SendReceipt, cx: &mut App) {
    init(cx);
    let window = receipt
        .sends_at
        .since(Timestamp::now())
        .clamp(UNDO_TOAST_RANGE.0, UNDO_TOAST_RANGE.1);
    cx.global_mut::<ComposerGlobal>().last_send = Some(receipt.clone());
    AppState::mailbox(cx).update(cx, |mailbox, _| mailbox.push_send_undo(receipt));
    toast::show(
        Toast::success("Message sent")
            .icon(Flourish::Send.icon())
            .flourish(Flourish::Send)
            .action("Undo", "z", Box::new(UndoSend))
            .duration(window),
        cx,
    );
}

/// Cancel the most recent send if it has not left yet and reopen its draft.
pub fn undo_last_send(cx: &mut App) {
    init(cx);
    let Some(receipt) = cx.global_mut::<ComposerGlobal>().last_send.take() else {
        toast::show(Toast::new("There is no sent message to undo"), cx);
        return;
    };
    AppState::mailbox(cx).update(cx, |mailbox, _| mailbox.forget_send_undo(&receipt));
    undo_send(receipt, cx);
}

/// Cancel this send if it has not left yet and reopen its draft.
pub fn undo_send(receipt: SendReceipt, cx: &mut App) {
    init(cx);
    let last = &mut cx.global_mut::<ComposerGlobal>().last_send;
    last.take_if(|last| *last == receipt);
    let service = AppState::service(cx);
    cx.spawn(async move |cx| {
        let pending = receipt.clone();
        let result = cx
            .background_spawn(async move { service.undo_send(&pending) })
            .await;
        cx.update(|cx| match result {
            Ok(true) => {
                toast::show(Toast::new("Sending cancelled"), cx);
                reopen(
                    ComposeIntent::Edit {
                        account: receipt.account_id,
                        draft: receipt.draft_id.clone(),
                    },
                    cx,
                );
            }
            Ok(false) => {
                toast::show(
                    Toast::warning("Too late to undo: the message has been sent"),
                    cx,
                );
            }
            Err(error) => {
                toast::show(
                    Toast::error(format!("Could not undo the send: {error}")),
                    cx,
                );
            }
        });
    })
    .detach();
}

/// Open a composer in the main window if there is one, else in its own.
pub fn reopen(intent: ComposeIntent, cx: &mut App) {
    for handle in cx.windows() {
        let Some(shell) = handle.downcast::<Shell>() else {
            continue;
        };
        let opened = shell
            .update(cx, |shell, window, cx| {
                shell.open_composer(intent.clone(), window, cx);
                window.activate_window();
            })
            .is_ok();
        if opened {
            return;
        }
    }
    super::open_window(intent, cx);
}

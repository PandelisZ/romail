//! App-level handlers for the commands that belong to no pane: the Outbox
//! and Contacts overlays, the Settings destinations (filters, vacation
//! responder, blocked senders, shortcuts, mail to keep), "retry everything
//! that failed", pausing the download of older mail and editing how the
//! current account connects.
//!
//! They are registered with `cx.on_action`, which GPUI consults only when
//! no element in the focused window handled the action, so a pane that
//! later grows its own handler wins without any change here. Installed once
//! by `keymap::bind_default_keys`.

use super::contacts::Contacts;
use super::outbox::Outbox;
use super::rows::RowId;
use super::{Page, StartAt};
use crate::keymap::{
    CustomizeShortcuts, EditConnection, GoToContacts, GoToOutbox, GoToSnoozed, MailToKeep,
    ManageBlockedSenders, ManageFilters, RetryAllFailed, ToggleBackfillPaused, VacationResponder,
};
use crate::state::AppState;
use crate::ui::components::ModalPlacement;
use crate::ui::components::toast::{self, Toast};
use crate::ui::help::local::with_shell;
use crate::ui::shell::{OverlayKind, Shell};
use gpui::{App, AppContext, Context, Window};
use romail_core::labels::ReservedLabel;
use romail_core::query::{MailboxView, ThreadQuery};
use romail_core::syncpolicy::BackfillPhase;

/// Run `f` with the shell of the active window, once the current dispatch
/// is over (the window is busy while it dispatches the action).
fn in_shell(cx: &mut App, f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>) + 'static) {
    cx.defer(move |cx| {
        let Some(window) = cx.active_window().or_else(|| cx.windows().first().copied()) else {
            return;
        };
        window
            .update(cx, |_, window, cx| with_shell(window, cx, f))
            .ok();
    });
}

/// Open the Outbox over the shell. The integrator may give it its own
/// `OverlayKind`; until then it shares the Settings slot.
pub fn open_outbox(shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>) {
    let view = cx.new(|cx| Outbox::new(window, cx));
    shell.open_overlay(
        OverlayKind::Settings,
        ModalPlacement::Center,
        view,
        window,
        cx,
    );
}

/// Open Contacts over the shell.
pub fn open_contacts(shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>) {
    let view = cx.new(|cx| Contacts::new(window, cx));
    shell.open_overlay(OverlayKind::Settings, ModalPlacement::Top, view, window, cx);
}

fn open_settings(cx: &mut App, page: Page, row: Option<RowId>) {
    in_shell(cx, move |shell, window, cx| match row {
        Some(row) => {
            super::request_start(
                StartAt {
                    page,
                    expand: None,
                    row,
                    activate: false,
                },
                cx,
            );
            if shell.overlay() == Some(OverlayKind::Settings) {
                shell.close_overlay(window, cx);
            }
            shell.open_settings(window, cx);
        }
        None => shell.open_settings_page(page, window, cx),
    });
}

/// Retry every failed change in the current scope; says how many.
pub fn retry_all_failed(cx: &mut App) {
    let service = AppState::service(cx);
    let scope = AppState::mailbox(cx).read(cx).scope();
    cx.spawn(async move |cx| {
        let result = cx
            .background_spawn(async move { service.retry_all_failed(scope) })
            .await;
        cx.update(|cx| {
            let message = match result {
                Ok(0) => Toast::new("Nothing has failed"),
                Ok(1) => Toast::success("Retrying 1 change"),
                Ok(count) => Toast::success(format!("Retrying {count} changes")),
                Err(error) => Toast::error(format!("Could not retry: {error}")),
            };
            toast::show(message, cx);
        });
    })
    .detach();
}

/// Pause the download of older mail for the accounts in scope, or resume it
/// when all of them are paused.
pub fn toggle_backfill_paused(cx: &mut App) {
    let mailbox = AppState::mailbox(cx);
    let service = AppState::service(cx);
    let (accounts, all_paused) = {
        let mailbox = mailbox.read(cx);
        let accounts: Vec<_> = mailbox.accounts_in_scope().map(|a| a.id).collect();
        let all_paused = !accounts.is_empty()
            && accounts.iter().all(|id| {
                mailbox
                    .sync_status(*id)
                    .is_some_and(|s| s.backfill.phase == BackfillPhase::Paused)
            });
        (accounts, all_paused)
    };
    if accounts.is_empty() {
        return;
    }
    let pause = !all_paused;
    cx.spawn(async move |cx| {
        let result = cx
            .background_spawn(async move {
                accounts
                    .into_iter()
                    .try_for_each(|id| service.set_backfill_paused(id, pause))
            })
            .await;
        cx.update(|cx| {
            let message = match result {
                Ok(()) if pause => Toast::new("Paused downloading older mail"),
                Ok(()) => Toast::new("Downloading older mail again"),
                Err(error) => Toast::error(format!("Could not change the download: {error}")),
            };
            toast::show(message, cx);
        });
    })
    .detach();
}

pub fn install_global_actions(cx: &mut App) {
    cx.on_action(|_: &GoToOutbox, cx| in_shell(cx, open_outbox));
    cx.on_action(|_: &GoToContacts, cx| in_shell(cx, open_contacts));
    cx.on_action(|_: &GoToSnoozed, cx| {
        let Some(mailbox) = cx.try_global::<AppState>().map(|_| AppState::mailbox(cx)) else {
            return;
        };
        mailbox.update(cx, |mailbox, cx| {
            let query = ThreadQuery::new(
                mailbox.scope(),
                MailboxView::Reserved(ReservedLabel::Snoozed),
            );
            mailbox.set_query(query, cx);
        });
    });
    cx.on_action(|_: &ManageFilters, cx| open_settings(cx, Page::Rules, Some(RowId::NewFilter)));
    cx.on_action(|_: &VacationResponder, cx| {
        open_settings(cx, Page::Rules, Some(RowId::VacationEnabled));
    });
    cx.on_action(|_: &ManageBlockedSenders, cx| {
        open_settings(cx, Page::Rules, Some(RowId::BlockSender));
    });
    cx.on_action(|_: &CustomizeShortcuts, cx| open_settings(cx, Page::Shortcuts, None));
    cx.on_action(|_: &MailToKeep, cx| open_settings(cx, Page::Accounts, None));
    cx.on_action(|_: &RetryAllFailed, cx| retry_all_failed(cx));
    cx.on_action(|_: &ToggleBackfillPaused, cx| toggle_backfill_paused(cx));
    cx.on_action(|_: &EditConnection, cx| {
        let account = AppState::mailbox(cx)
            .read(cx)
            .current_account()
            .or_else(|| AppState::mailbox(cx).read(cx).default_account())
            .map(|a| a.id);
        let Some(account) = account else {
            return;
        };
        in_shell(cx, move |shell, window, cx| {
            crate::ui::accounts::request_reauth(account, cx);
            shell.open_add_account(window, cx);
        });
    });
}

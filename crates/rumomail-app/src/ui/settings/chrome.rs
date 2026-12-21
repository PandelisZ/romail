//! App-level handlers for the commands that belong to no pane: showing the
//! Outbox and Contacts lists, the Settings destinations (filters, vacation
//! responder, blocked senders, shortcuts, mail to keep), "retry everything
//! that failed", pausing the download of older mail and editing how the
//! current account connects.
//!
//! They are registered with `cx.on_action`, which GPUI consults only when
//! no element in the focused window handled the action, so a pane that
//! later grows its own handler wins without any change here. Installed once
//! by `keymap::bind_default_keys`.

use super::rows::RowId;
use super::{Page, StartAt};
use crate::keymap::{
    BringAllToFront, CopyThreadLink, CustomizeShortcuts, CustomizeSidebar, EditConnection,
    GoToContacts, GoToOutbox, GoToSnoozed, GoToWaiting, MailToKeep, MakeDefaultMailApp,
    ManageBlockedSenders, ManageFilters, Minimize, RetryAllFailed, ShowAbout, ToggleBackfillPaused,
    ToggleOpenAtLogin, ToggleSidebar, VacationResponder, Zoom,
};
#[cfg(target_os = "macos")]
use crate::keymap::{HideApp, HideOthers, ShowAll};
use crate::state::AppState;
use crate::ui::components::toast::{self, Toast};
use crate::ui::help::local::with_shell;
use crate::ui::shell::{OverlayKind, Pane, Shell};
use crate::ui::text_input as ti;
use crate::ui::thread_list::views::{AuxKind, MailViews};
use gpui::ClipboardItem;
use gpui::{App, AppContext, Context, Window};
use rumomail_core::deeplink::DeepLink;
use rumomail_core::labels::ReservedLabel;
use rumomail_core::query::{MailboxView, ThreadQuery};
use rumomail_core::syncpolicy::BackfillPhase;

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

/// Show the Outbox in the list pane (the same view the sidebar row opens)
/// and move the keyboard there.
pub fn open_outbox(shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>) {
    show_aux(AuxKind::Outbox, shell, window, cx);
}

/// Show Contacts in the list pane.
pub fn open_contacts(shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>) {
    show_aux(AuxKind::Contacts, shell, window, cx);
}

fn show_aux(kind: AuxKind, shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>) {
    if shell.overlay().is_some() {
        shell.close_overlay(window, cx);
    }
    MailViews::show(kind, cx);
    shell.focus_pane(Pane::ThreadList, window, cx);
}

/// Open Settings at `start` (closing an open Settings first).
pub fn open_settings_at(start: StartAt, cx: &mut App) {
    in_shell(cx, move |shell, window, cx| {
        super::request_start(start, cx);
        if shell.overlay() == Some(OverlayKind::Settings) {
            shell.close_overlay(window, cx);
        }
        shell.open_settings(window, cx);
    });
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

/// Run `f` on the active window once the current dispatch is over.
fn in_window(cx: &mut App, f: impl FnOnce(&mut Window, &mut App) + 'static) {
    cx.defer(move |cx| {
        let Some(window) = cx.active_window().or_else(|| cx.windows().first().copied()) else {
            return;
        };
        window.update(cx, |_, window, cx| f(window, cx)).ok();
    });
}

/// Ask macOS to make RumoMail the default mail app (A3), off the UI thread,
/// and say what happened. Only ever on the user's request.
pub fn make_default_mail_app(cx: &mut App) {
    cx.spawn(async move |cx| {
        let result = cx
            .background_spawn(async move {
                rumomail_platform::mail_handler::make_default()?;
                // macOS answers asynchronously (and may ask the user); give
                // it a moment before reading the answer back.
                std::thread::sleep(std::time::Duration::from_millis(400));
                Ok::<_, rumomail_core::Error>(rumomail_platform::mail_handler::current_default())
            })
            .await;
        cx.update(|cx| {
            let message = match result {
                Ok(Some(app)) if app.is_rumomail => {
                    Toast::success("RumoMail is now the default mail app")
                }
                Ok(Some(app)) => Toast::new(format!(
                    "Asked macOS; {} is still the default mail app",
                    app.name
                )),
                Ok(None) => Toast::new("Asked macOS to make RumoMail the default mail app"),
                Err(error) => Toast::error(format!("Could not change the mail app: {error}")),
            };
            toast::show(message, cx);
            super::refresh_default_mail_app(cx);
        });
    })
    .detach();
}

/// Turn "Open at login" on or off (A2), off the UI thread. Refused in the
/// demo and outside RumoMail.app (the platform checks that too).
pub fn set_open_at_login(on: bool, cx: &mut App) {
    if AppState::get(cx).config.demo {
        toast::show(Toast::new("Open at login is off in the demo"), cx);
        return;
    }
    cx.spawn(async move |cx| {
        let result = cx
            .background_spawn(async move { rumomail_platform::login_item::set_enabled(on) })
            .await;
        cx.update(|cx| {
            let message = match &result {
                Ok(status)
                    if *status
                        == rumomail_platform::login_item::LoginItemStatus::RequiresApproval =>
                {
                    rumomail_platform::login_item::open_login_items_settings();
                    Toast::new("Approve RumoMail in System Settings > Login Items")
                }
                Ok(status) if status.is_on() => Toast::success("RumoMail opens at login"),
                Ok(_) => Toast::new("RumoMail no longer opens at login"),
                Err(error) => Toast::error(format!("Could not change Open at login: {error}")),
            };
            toast::show(message, cx);
            if let Ok(status) = result {
                cx.set_global(super::LoginItemState(Some(status)));
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

/// `rumomail://thread/<account>/<thread>` for the conversations the action
/// would apply to (A6 "Copy link"); one per line.
pub fn thread_links(cx: &App) -> Vec<String> {
    let mailbox = AppState::mailbox(cx).read(cx);
    let mut targets = mailbox.action_targets();
    if targets.is_empty()
        && let Some(open) = mailbox.open_thread()
    {
        targets.push(open.clone());
    }
    targets
        .iter()
        .filter_map(|key| {
            let account = mailbox.account(key.account_id)?;
            Some(DeepLink::thread(&account.email, key.thread_id.as_str()).to_string())
        })
        .collect()
}

/// Copy [`thread_links`] to the clipboard.
pub fn copy_thread_links(cx: &mut App) {
    let links = thread_links(cx);
    if links.is_empty() {
        toast::show(Toast::new("No conversation to link to"), cx);
        return;
    }
    cx.write_to_clipboard(ClipboardItem::new_string(links.join("\n")));
    let message = match links.len() {
        1 => "Copied the link".to_owned(),
        n => format!("Copied {n} links"),
    };
    toast::show(Toast::success(message), cx);
}

pub fn install_global_actions(cx: &mut App) {
    // ---- A4: the RumoMail and Window menus ----
    // App hiding is AppKit-only; elsewhere these menu actions do nothing.
    #[cfg(target_os = "macos")]
    {
        cx.on_action(|_: &HideApp, cx| cx.hide());
        cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
        cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    }
    cx.on_action(|_: &BringAllToFront, cx| cx.activate(true));
    cx.on_action(|_: &Minimize, cx| in_window(cx, |window, _| window.minimize_window()));
    cx.on_action(|_: &Zoom, cx| in_window(cx, |window, _| window.zoom_window()));
    cx.on_action(|_: &ShowAbout, cx| {
        // The standard About panel needs an AppKit call the integrator
        // owns; until then the version is shown here.
        toast::show(
            Toast::new(format!(
                "RumoMail {} · a native mail client",
                env!("CARGO_PKG_VERSION")
            )),
            cx,
        );
    });
    // Edit > Undo when no text field took it: the mail Undo.
    cx.on_action(|_: &ti::Undo, cx| {
        if cx.try_global::<AppState>().is_some() {
            AppState::mailbox(cx).update(cx, |mailbox, cx| mailbox.undo(cx));
        }
    });
    // ---- A3, A6, A8, A16 ----
    cx.on_action(|_: &MakeDefaultMailApp, cx| make_default_mail_app(cx));
    cx.on_action(|_: &ToggleOpenAtLogin, cx| {
        let on = super::login_item_state(cx).is_some_and(|status| status.is_on());
        // Unknown yet: ask first, then flip.
        set_open_at_login(!on, cx);
    });
    cx.on_action(|_: &CopyThreadLink, cx| copy_thread_links(cx));
    cx.on_action(|_: &ToggleSidebar, cx| crate::ui::sidebar::toggle_sidebar(cx));
    cx.on_action(|_: &GoToWaiting, cx| {
        let Some(mailbox) = cx.try_global::<AppState>().map(|_| AppState::mailbox(cx)) else {
            return;
        };
        crate::ui::thread_list::go_to_view(&mailbox, MailboxView::waiting(), cx);
    });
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
    cx.on_action(|_: &CustomizeSidebar, cx| open_settings(cx, Page::Sidebar, None));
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

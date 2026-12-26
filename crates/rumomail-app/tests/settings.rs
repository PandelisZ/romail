//! Settings, adding an account and onboarding, driven by keystrokes against
//! the in-memory demo provider. Nothing here talks to Google: the OAuth
//! steps are exercised up to and from the service boundary.

mod hang_guard;
use gpui::{
    AnyView, Context, Entity, Focusable, Modifiers, TestAppContext, VisualTestContext, Window, div,
    prelude::*, px,
};
use rumomail_ai::connect::Assistant;
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::demo::{DemoAi, DemoProvider};
use rumomail_app::integration::cloud;
use rumomail_app::integration::connect::{self, Scripted};
use rumomail_app::keymap;
use rumomail_app::state::{AppState, Services};
use rumomail_app::theme::{Theme, ThemeMode};
use rumomail_app::ui::accounts::{self, AddAccountFlow, FlowState};
use rumomail_app::ui::assistant_setup::Choice;
use rumomail_app::ui::onboarding::{Onboarding, Step};
use rumomail_app::ui::settings::prefs::{self, Density, McpHooks};
use rumomail_app::ui::settings::rows::{Control, Row, RowId};
use rumomail_app::ui::settings::{Page, Settings};
use rumomail_app::ui::shell::{OverlayKind, Shell};
use rumomail_cloud::settings::{PREFERENCES, Settings as _};
use rumomail_cloud::worker::Status;
use rumomail_core::config::AppConfig;
use rumomail_core::mcp::ActionPolicy;
use rumomail_core::notify::NotifyRule;
use rumomail_core::otp::OtpPostAction;
use rumomail_core::query::{AccountScope, ThreadQuery};
use rumomail_core::service::AuthFlow;
use rumomail_core::store::MailStore;
use rumomail_core::{Account, Error, LabelKind, ServiceEvent};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

/// Stands in for the shell: a window root with the application key context
/// (where `escape` is bound), showing one overlay view.
struct Host(AnyView);

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context(keymap::context::ROOT)
            .size_full()
            .child(self.0.clone())
    }
}

fn install(provider: &DemoProvider, cx: &mut TestAppContext, tweak: impl FnOnce(&mut AppConfig)) {
    cx.update(|cx| {
        let mut services = Services::from_demo(provider, DemoAi::instant());
        tweak(&mut services.config);
        AppState::install(services, cx);
        app::init(
            &LaunchOptions {
                dark: Some(true),
                ..Default::default()
            },
            cx,
        );
    });
    cx.run_until_parked();
}

/// Settings alone in a window, on `page`, with the keyboard in it.
fn open_settings(
    page: Page,
    cx: &mut TestAppContext,
) -> (Entity<Settings>, DemoProvider, &mut VisualTestContext) {
    let provider = DemoProvider::with_size(30);
    install(&provider, cx, |_| {});
    let slot: Rc<RefCell<Option<Entity<Settings>>>> = Rc::default();
    hang_guard::arm();
    let (_host, cx) = cx.add_window_view({
        let slot = slot.clone();
        move |window, cx| {
            let settings = cx.new(|cx| Settings::on_page(page, window, cx));
            *slot.borrow_mut() = Some(settings.clone());
            Host(settings.into())
        }
    });
    let settings = slot.borrow_mut().take().unwrap();
    cx.update(|window, cx| window.focus(&settings.focus_handle(cx), cx));
    cx.run_until_parked();
    (settings, provider, cx)
}

fn open_shell_with(
    provider: DemoProvider,
    cx: &mut TestAppContext,
    tweak: impl FnOnce(&mut AppConfig),
) -> (Entity<Shell>, DemoProvider, &mut VisualTestContext) {
    install(&provider, cx, tweak);
    hang_guard::arm();
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    (shell, provider, cx)
}

fn keys(cx: &mut VisualTestContext, keystrokes: &str) {
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

fn type_text(cx: &mut VisualTestContext, text: &str) {
    cx.simulate_input(text);
    cx.run_until_parked();
}

fn config(cx: &mut VisualTestContext) -> AppConfig {
    cx.update(|_, cx| AppState::get(cx).config.clone())
}

fn current(settings: &Entity<Settings>, cx: &mut VisualTestContext) -> Row {
    settings.read_with(cx, |settings, cx| {
        settings
            .current_row(cx)
            .expect("the page has a selectable row")
    })
}

fn select(settings: &Entity<Settings>, id: RowId, cx: &mut VisualTestContext) {
    settings.update(cx, |settings, cx| settings.select(id.clone(), cx));
    cx.run_until_parked();
    assert_eq!(current(settings, cx).id, id, "the row exists on this page");
}

fn row(settings: &Entity<Settings>, id: &RowId, cx: &mut VisualTestContext) -> Option<Row> {
    settings.read_with(cx, |settings, cx| {
        settings.rows(cx).into_iter().find(|row| &row.id == id)
    })
}

fn first_account(provider: &DemoProvider) -> Account {
    provider.list_accounts().unwrap().remove(0)
}

fn overlay(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<OverlayKind> {
    shell.read_with(cx, |shell, _| shell.overlay())
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

#[gpui::test]
fn theme_and_density_change_from_the_keyboard(cx: &mut TestAppContext) {
    let (settings, provider, cx) = open_settings(Page::General, cx);
    assert_eq!(current(&settings, cx).id, RowId::Theme);
    assert_eq!(cx.update(|_, cx| Theme::get(cx).mode), ThemeMode::Dark);

    // Left steps back through System / Light / Dark.
    keys(cx, "left");
    assert_eq!(cx.update(|_, cx| Theme::get(cx).mode), ThemeMode::Light);
    assert!(!cx.update(|_, cx| Theme::get(cx).dark));
    keys(cx, "right");
    assert_eq!(cx.update(|_, cx| Theme::get(cx).mode), ThemeMode::Dark);
    keys(cx, "right");
    assert_eq!(
        cx.update(|_, cx| Theme::get(cx).mode),
        ThemeMode::Dark,
        "the last option is the end"
    );

    keys(cx, "down");
    assert_eq!(current(&settings, cx).id, RowId::Density);
    assert_eq!(cx.update(|_, cx| Theme::get(cx).row_height), px(54.));
    keys(cx, "right");
    assert_eq!(cx.update(|_, cx| prefs::density(cx)), Density::Compact);
    assert_eq!(cx.update(|_, cx| Theme::get(cx).row_height), px(44.));
    assert_eq!(
        provider.get_setting(prefs::DENSITY_KEY).unwrap().as_deref(),
        Some("compact"),
        "density is remembered"
    );

    // A new theme keeps the density.
    keys(cx, "up enter");
    assert_eq!(cx.update(|_, cx| Theme::get(cx).mode), ThemeMode::System);
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| Theme::get(cx).row_height), px(44.));
}

#[gpui::test]
fn mail_settings_change_the_configuration_and_tell_listeners(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::General, cx);
    let seen: Rc<RefCell<Vec<(u64, u64)>>> = Rc::default();
    cx.update(|_, cx| {
        let seen = seen.clone();
        prefs::on_config_changed(cx, move |config, _| {
            seen.borrow_mut()
                .push((config.sync.polling.active_secs, config.sync.undo_send_secs));
        });
    });
    let before = config(cx);

    // How often accounts without push are checked while RumoMail is in use.
    select(&settings, RowId::PollActive, cx);
    keys(cx, "right");
    let after = config(cx);
    assert!(
        after.sync.polling.active_secs > before.sync.polling.active_secs,
        "the next longer interval"
    );
    assert!(
        after.sync.polling.recent_secs >= after.sync.polling.active_secs,
        "never checked more often when less in use"
    );
    // The idle interval and its ceiling stay in order.
    select(&settings, RowId::PollMaxIdle, cx);
    keys(cx, "left left left left left");
    let polling = config(cx).sync.polling;
    assert!(polling.idle_secs <= polling.max_idle_secs, "{polling:?}");

    select(&settings, RowId::UndoSend, cx);
    // Left as far as it goes turns undo-send off.
    keys(cx, "left left left left left left");
    assert_eq!(config(cx).sync.undo_send_secs, 0);
    let Control::Choice { options, selected } = current(&settings, cx).control else {
        panic!("undo send is a choice");
    };
    assert_eq!(options[selected], "Off");

    let seen = seen.borrow();
    assert_eq!(seen[0].0, after.sync.polling.active_secs);
    assert_eq!(seen.last().unwrap().1, 0);
}

#[gpui::test]
fn snooze_and_send_later_times_are_settings(cx: &mut TestAppContext) {
    let (settings, provider, cx) = open_settings(Page::General, cx);
    let before = config(cx).snooze;

    select(&settings, RowId::SnoozeMorning, cx);
    keys(cx, "right");
    assert_eq!(config(cx).snooze.morning_minute, before.morning_minute + 60);
    select(&settings, RowId::SnoozeEvening, cx);
    keys(cx, "left");
    assert_eq!(config(cx).snooze.evening_minute, before.evening_minute - 60);
    select(&settings, RowId::SnoozeLater, cx);
    keys(cx, "right");
    assert!(config(cx).snooze.later_hours > before.later_hours);
    select(&settings, RowId::SnoozeWeekStart, cx);
    keys(cx, "left");
    assert_eq!(config(cx).snooze.week_start, before.week_start - 1);

    // Send-later times are remembered with the other preferences.
    let times = cx.update(|_, cx| prefs::send_later(cx));
    select(&settings, RowId::SendLaterMorning, cx);
    keys(cx, "right");
    let changed = cx.update(|_, cx| prefs::send_later(cx));
    assert_eq!(changed.morning_minute, times.morning_minute + 60);
    assert!(changed.morning_minute < changed.afternoon_minute);
    let saved = provider
        .get_setting(prefs::SEND_LATER_KEY)
        .unwrap()
        .expect("saved");
    assert_eq!(
        serde_json::from_str::<prefs::SendLaterTimes>(&saved).unwrap(),
        changed
    );
}

#[gpui::test]
fn tab_moves_between_pages(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::General, cx);
    let mut seen = vec![settings.read_with(cx, |s, _| s.page())];
    for _ in 1..Page::ALL.len() {
        keys(cx, "tab");
        seen.push(settings.read_with(cx, |s, _| s.page()));
    }
    assert_eq!(seen, Page::ALL);
    keys(cx, "tab");
    assert_eq!(settings.read_with(cx, |s, _| s.page()), Page::General);
    keys(cx, "shift-tab");
    assert_eq!(settings.read_with(cx, |s, _| s.page()), Page::Data);

    // Every page puts the cursor on something that can be changed, and the
    // cursor stays inside the page.
    for page in Page::ALL {
        settings.update(cx, |settings, cx| settings.show_page(page, cx));
        cx.run_until_parked();
        let first = current(&settings, cx);
        assert!(first.is_selectable(), "{page:?}");
        keys(cx, "up");
        assert_eq!(current(&settings, cx).id, first.id, "{page:?}");
        keys(cx, "end");
        let last = current(&settings, cx);
        keys(cx, "down");
        assert_eq!(current(&settings, cx).id, last.id, "{page:?}");
    }
}

#[gpui::test]
fn an_account_gets_an_alias_colour_signature_and_rule(cx: &mut TestAppContext) {
    let (settings, provider, cx) = open_settings(Page::Accounts, cx);
    let account = first_account(&provider);
    assert_eq!(current(&settings, cx).id, RowId::Account(account.id));
    let Control::Disclosure { detail, marker, .. } = current(&settings, cx).control else {
        panic!("accounts open to show their settings");
    };
    assert!(
        detail.contains("Up to date"),
        "sync status is shown: {detail}"
    );
    assert_eq!(marker, Some(account.tag_color()));

    // Enter opens the account; its settings follow.
    keys(cx, "enter down");
    assert_eq!(current(&settings, cx).id, RowId::AccountAlias(account.id));
    keys(cx, "enter");
    assert!(settings.read_with(cx, |s, _| s.is_editing()));
    type_text(cx, "Work");
    keys(cx, "enter");
    assert!(!settings.read_with(cx, |s, _| s.is_editing()));
    assert_eq!(first_account(&provider).alias.as_deref(), Some("Work"));

    // Escape abandons an edit.
    keys(cx, "enter");
    type_text(cx, "Nope");
    keys(cx, "escape");
    assert!(!settings.read_with(cx, |s, _| s.is_editing()));
    assert_eq!(first_account(&provider).alias.as_deref(), Some("Work"));

    keys(cx, "down");
    assert_eq!(current(&settings, cx).id, RowId::AccountColor(account.id));
    let before = first_account(&provider).tag_color();
    keys(cx, "right");
    let after = first_account(&provider);
    assert!(after.color.is_some(), "an explicit colour was chosen");
    assert_ne!(after.tag_color(), before);

    // The signature is a multi-line field: enter is a line break,
    // cmd-enter saves.
    select(&settings, RowId::AccountSignature(account.id), cx);
    keys(cx, "enter");
    type_text(cx, "Ada");
    keys(cx, "enter");
    type_text(cx, "Engine Works");
    keys(cx, "cmd-enter");
    assert_eq!(first_account(&provider).signature, "Ada\nEngine Works");

    keys(cx, "down");
    assert_eq!(current(&settings, cx).id, RowId::AccountNotify(account.id));
    let rule = first_account(&provider).notify;
    let at = NotifyRule::ALL.iter().position(|r| *r == rule).unwrap();
    keys(
        cx,
        if at + 1 < NotifyRule::ALL.len() {
            "right"
        } else {
            "left"
        },
    );
    assert_ne!(first_account(&provider).notify, rule);

    // Left on the account row closes it again.
    select(&settings, RowId::Account(account.id), cx);
    keys(cx, "left");
    assert!(row(&settings, &RowId::AccountAlias(account.id), cx).is_none());
}

#[gpui::test]
fn removing_an_account_asks_twice(cx: &mut TestAppContext) {
    let (settings, provider, cx) = open_settings(Page::Accounts, cx);
    let account = first_account(&provider);
    let count = provider.list_accounts().unwrap().len();
    keys(cx, "right");
    select(&settings, RowId::AccountRemove(account.id), cx);

    keys(cx, "enter");
    assert_eq!(provider.list_accounts().unwrap().len(), count);
    assert!(current(&settings, cx).label.starts_with("Press again"));
    // Moving away withdraws the question.
    keys(cx, "up down");
    assert_eq!(current(&settings, cx).label, "Remove account…");

    keys(cx, "enter enter");
    let left = provider.list_accounts().unwrap();
    assert_eq!(left.len(), count - 1);
    assert!(left.iter().all(|a| a.id != account.id));
    assert!(row(&settings, &RowId::Account(account.id), cx).is_none());
}

#[gpui::test]
fn google_credentials_are_entered_in_settings(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::Accounts, cx);
    assert!(!config(cx).google.is_configured());

    // The OAuth client is an advanced matter: it is behind a disclosure.
    assert!(row(&settings, &RowId::GoogleClientId, cx).is_none());
    select(&settings, RowId::AccountsAdvanced, cx);
    keys(cx, "enter");
    select(&settings, RowId::GoogleClientId, cx);
    keys(cx, "enter");
    type_text(cx, "  1234-abc.apps.googleusercontent.com ");
    // Tab saves the field as well.
    keys(cx, "tab");
    assert_eq!(
        config(cx).google.client_id.as_deref(),
        Some("1234-abc.apps.googleusercontent.com")
    );
    assert_eq!(settings.read_with(cx, |s, _| s.page()), Page::Accounts);

    keys(cx, "down");
    assert_eq!(current(&settings, cx).id, RowId::GoogleClientSecret);
    keys(cx, "enter");
    type_text(cx, "GOCSPX-secret");
    keys(cx, "enter");
    assert_eq!(
        config(cx).google.client_secret.as_deref(),
        Some("GOCSPX-secret")
    );
    assert!(config(cx).google.is_configured());

    // Clearing a field removes the value.
    keys(cx, "enter cmd-a backspace enter");
    assert_eq!(config(cx).google.client_secret, None);
}

#[gpui::test]
fn labels_are_created_coloured_hidden_renamed_and_deleted(cx: &mut TestAppContext) {
    let (settings, provider, cx) = open_settings(Page::Labels, cx);
    let account = settings
        .read_with(cx, |s, cx| s.labels_account(cx))
        .expect("the first account");
    let find = |provider: &DemoProvider, name: &str| {
        provider
            .list_labels(account)
            .unwrap()
            .into_iter()
            .find(|l| l.name == name)
    };

    select(&settings, RowId::NewLabel, cx);
    keys(cx, "enter");
    type_text(cx, "Receipts");
    keys(cx, "enter");
    let label = find(&provider, "Receipts").expect("the label was created");
    assert_eq!(label.kind, LabelKind::User);
    assert!(label.show_in_sidebar);

    select(&settings, RowId::Label(label.id.clone()), cx);
    keys(cx, "enter");
    select(&settings, RowId::LabelColor(label.id.clone()), cx);
    keys(cx, "right right");
    let coloured = find(&provider, "Receipts").unwrap();
    let color = coloured
        .effective_color()
        .expect("the label has a colour now")
        .background
        .clone();
    assert!(
        coloured.local.color_override.is_some(),
        "kept in RumoMail only"
    );
    assert_eq!(coloured.color, label.color, "Gmail's colour is untouched");
    // "No colour" is the first swatch.
    keys(cx, "left left");
    assert!(
        find(&provider, "Receipts")
            .unwrap()
            .effective_color()
            .is_none()
    );
    keys(cx, "right right");
    assert_eq!(
        find(&provider, "Receipts")
            .unwrap()
            .effective_color()
            .unwrap()
            .background,
        color
    );

    select(&settings, RowId::LabelVisible(label.id.clone()), cx);
    keys(cx, "enter");
    assert!(!find(&provider, "Receipts").unwrap().show_in_sidebar);

    select(&settings, RowId::LabelNotify(label.id.clone()), cx);
    keys(cx, "right");
    assert_eq!(
        find(&provider, "Receipts").unwrap().local.notify,
        Some(NotifyRule::ALL[0])
    );

    select(&settings, RowId::LabelName(label.id.clone()), cx);
    keys(cx, "enter");
    type_text(cx, "Money/Receipts");
    keys(cx, "enter");
    assert!(find(&provider, "Receipts").is_none());
    let renamed = find(&provider, "Money/Receipts").expect("renamed (and nested)");
    assert_eq!(renamed.id, label.id);

    select(&settings, RowId::LabelDelete(label.id.clone()), cx);
    keys(cx, "enter");
    assert!(find(&provider, "Money/Receipts").is_some(), "asked first");
    keys(cx, "enter");
    assert!(find(&provider, "Money/Receipts").is_none());
}

#[gpui::test]
fn shared_labels_are_created_and_linked_per_account(cx: &mut TestAppContext) {
    let (settings, provider, cx) = open_settings(Page::Labels, cx);
    let accounts = provider.list_accounts().unwrap();
    assert!(accounts.len() >= 2);
    let before = provider.list_shared_labels().unwrap().len();

    select(&settings, RowId::NewSharedLabel, cx);
    keys(cx, "enter");
    type_text(cx, "Travel plans");
    keys(cx, "enter");
    let shared = provider
        .list_shared_labels()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "Travel plans")
        .expect("the shared label was created");
    assert_eq!(provider.list_shared_labels().unwrap().len(), before + 1);
    assert!(shared.links.is_empty());

    select(&settings, RowId::Shared(shared.id), cx);
    keys(cx, "right");
    for account in &accounts[..2] {
        select(&settings, RowId::SharedLink(shared.id, account.id), cx);
        keys(cx, "enter");
    }
    let linked = provider.get_shared_label(shared.id).unwrap().unwrap();
    assert_eq!(linked.links.len(), 2);
    for account in &accounts[..2] {
        assert!(
            provider
                .list_labels(account.id)
                .unwrap()
                .iter()
                .any(|l| l.name == "Travel plans"),
            "each linked account has the Gmail label"
        );
    }

    select(&settings, RowId::SharedLink(shared.id, accounts[0].id), cx);
    keys(cx, "enter");
    let linked = provider.get_shared_label(shared.id).unwrap().unwrap();
    assert_eq!(linked.links.len(), 1);
    assert_eq!(linked.links[0].account_id, accounts[1].id);

    select(&settings, RowId::SharedDelete(shared.id), cx);
    keys(cx, "enter enter");
    assert!(provider.get_shared_label(shared.id).unwrap().is_none());
    assert!(
        provider
            .list_labels(accounts[1].id)
            .unwrap()
            .iter()
            .any(|l| l.name == "Travel plans"),
        "deleting the shared label keeps the Gmail labels"
    );
}

#[gpui::test]
fn notification_code_and_notch_settings_are_all_reachable(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::Notifications, cx);
    let before = config(cx);
    assert_eq!(current(&settings, cx).id, RowId::NotificationsEnabled);
    keys(cx, "enter");
    assert_eq!(
        config(cx).notifications.enabled,
        !before.notifications.enabled
    );

    select(&settings, RowId::QuietHours, cx);
    keys(cx, "enter");
    assert_eq!(
        config(cx).notifications.quiet_hours.enabled,
        !before.notifications.quiet_hours.enabled
    );
    keys(cx, "down");
    assert_eq!(current(&settings, cx).id, RowId::QuietStart);
    let start = config(cx).notifications.quiet_hours.start_minute;
    keys(cx, "left");
    assert_eq!(
        config(cx).notifications.quiet_hours.start_minute,
        start - 60,
        "an hour earlier"
    );

    select(&settings, RowId::NotchEnabled, cx);
    keys(cx, "enter");
    assert_eq!(config(cx).notch.enabled, !before.notch.enabled);
    select(&settings, RowId::NotchDuration, cx);
    keys(cx, "right");
    assert!(config(cx).notch.duration_ms > before.notch.duration_ms);

    select(&settings, RowId::OtpEnabled, cx);
    keys(cx, "space");
    assert_eq!(config(cx).otp.enabled, !before.otp.enabled);
    keys(cx, "down space");
    assert_eq!(config(cx).otp.auto_copy, !before.otp.auto_copy);
    keys(cx, "down");
    assert_eq!(current(&settings, cx).id, RowId::OtpAutoClear);
    keys(cx, "left left left left left");
    assert_eq!(config(cx).otp.auto_clear_secs, 0, "never clear");
    keys(cx, "right");
    assert_eq!(config(cx).otp.auto_clear_secs, 30);
    keys(cx, "down");
    assert_eq!(current(&settings, cx).id, RowId::OtpPostAction);
    assert_eq!(before.otp.post_action, OtpPostAction::None);
    keys(cx, "right right");
    assert_eq!(config(cx).otp.post_action, OtpPostAction::Archive);
    select(&settings, RowId::OtpShowCode, cx);
    keys(cx, "enter");
    assert_eq!(
        config(cx).otp.show_code_in_notification,
        !before.otp.show_code_in_notification
    );
}

#[gpui::test]
fn the_assistant_page_sets_roder_path_and_model(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::Assistant, cx);
    assert_eq!(current(&settings, cx).id, RowId::AiEnabled);
    let enabled = config(cx).ai.enabled;
    keys(cx, "enter");
    assert_eq!(config(cx).ai.enabled, !enabled);

    // A21: the model picker comes first; then the reference as text and
    // the path.
    select(&settings, RowId::RoderPath, cx);
    keys(cx, "enter");
    type_text(cx, "/opt/roder/bin/roder");
    keys(cx, "enter");
    assert_eq!(
        config(cx).ai.roder_path.as_deref(),
        Some(std::path::Path::new("/opt/roder/bin/roder"))
    );
    select(&settings, RowId::AiModel, cx);
    keys(cx, "enter");
    type_text(cx, "roder/acme/large");
    keys(cx, "enter");
    assert_eq!(config(cx).ai.model.as_deref(), Some("roder/acme/large"));

    // "Check again" asks the engine off the UI thread and shows the answer.
    select(&settings, RowId::AiRecheck, cx);
    keys(cx, "enter");
    let status = settings.read_with(cx, |s, cx| {
        s.rows(cx)
            .into_iter()
            .find(|row| row.label == "Status")
            .map(|row| row.control)
    });
    let Some(Control::Info(status)) = status else {
        panic!("the page shows a status");
    };
    assert_ne!(status, "Checking…");
}

#[gpui::test]
fn the_agents_page_controls_the_mcp_server(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::General, cx);
    cx.update(|_, cx| {
        prefs::set_mcp_hooks(
            McpHooks {
                token: Some(Arc::new(|| Ok("tok-for-tests".to_owned()))),
                snippets: Some(Arc::new(|token: &str| {
                    vec![("Claude Code".to_owned(), format!("add --token {token}"))]
                })),
                ..McpHooks::default()
            },
            cx,
        );
    });
    settings.update(cx, |settings, cx| settings.show_page(Page::Agents, cx));
    cx.run_until_parked();
    let before = config(cx).mcp;

    assert_eq!(current(&settings, cx).id, RowId::McpEnabled);
    keys(cx, "enter");
    assert_eq!(config(cx).mcp.enabled, !before.enabled);

    select(&settings, RowId::McpPort, cx);
    keys(cx, "enter");
    type_text(cx, "80");
    keys(cx, "enter");
    assert_eq!(
        config(cx).mcp.port,
        before.port,
        "privileged ports are refused"
    );
    keys(cx, "enter");
    type_text(cx, "48123");
    keys(cx, "enter");
    assert_eq!(config(cx).mcp.port, 48123);

    select(&settings, RowId::McpReadOnly, cx);
    keys(cx, "enter");
    assert_eq!(config(cx).mcp.read_only, !before.read_only);
    select(&settings, RowId::McpSend, cx);
    keys(cx, "right right");
    assert_eq!(config(cx).mcp.send, ActionPolicy::Deny);
    keys(cx, "left left left");
    assert_eq!(config(cx).mcp.send, ActionPolicy::Allow);
    select(&settings, RowId::McpExposeCodes, cx);
    assert!(!before.expose_one_time_codes, "codes are hidden by default");
    keys(cx, "enter");
    assert!(config(cx).mcp.expose_one_time_codes);

    // The token is never shown, only copied on request.
    let shown = settings.read_with(cx, |s, cx| format!("{:?}", s.rows(cx)));
    assert!(!shown.contains("tok-for-tests"));
    select(&settings, RowId::McpCopyToken, cx);
    keys(cx, "enter");
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("tok-for-tests".to_owned())
    );
    select(&settings, RowId::McpCopySnippet(0), cx);
    keys(cx, "enter");
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("add --token tok-for-tests".to_owned())
    );
}

#[gpui::test]
fn the_shortcuts_page_lists_the_keymap(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::Shortcuts, cx);
    let rows = settings.read_with(cx, |s, cx| s.rows(cx));
    let keys_for = |title: &str| {
        rows.iter()
            .find(|row| row.label == title)
            .map(|row| match &row.control {
                // Shortcuts that can be changed are recordable rows.
                Control::Keys { keys, .. } | Control::Info(keys) => keys.clone(),
                other => panic!("{title}: {other:?}"),
            })
    };
    assert_eq!(keys_for("Send"), Some(keymap::display_keys("cmd-enter")));
    assert_eq!(keys_for("Settings"), Some(keymap::display_keys("cmd-,")));
    assert_eq!(
        keys_for("Undo send"),
        Some(keymap::display_keys("cmd-shift-z"))
    );
    let all = keymap::default_shortcuts();
    let listed = all
        .iter()
        .filter(|s| !s.alias)
        .filter(|s| rows.iter().any(|row| row.label == s.title))
        .count();
    assert_eq!(listed, all.iter().filter(|s| !s.alias).count());
    // A key an action has in two contexts is listed once ("j or ↓", not
    // "j or ↓ or ↓").
    for row in &rows {
        if let Control::Keys { keys, .. } | Control::Info(keys) = &row.control {
            let mut parts: Vec<&str> = keys.split("  or  ").collect();
            let count = parts.len();
            parts.sort_unstable();
            parts.dedup();
            assert_eq!(parts.len(), count, "{}: {keys}", row.label);
        }
    }
    assert_eq!(
        keys_for("Next"),
        Some(format!("j  or  {}", keymap::display_keys("down")))
    );
}

#[gpui::test]
fn the_cache_is_measured_and_cleared_after_confirmation(cx: &mut TestAppContext) {
    let (settings, provider, cx) = open_settings(Page::Data, cx);
    let all = ThreadQuery::new(
        AccountScope::All,
        rumomail_core::query::MailboxView::label(rumomail_core::system_labels::ALL_MAIL),
    );
    let threads = provider.count_threads(&all).unwrap();
    assert!(threads > 0);
    let stats = settings
        .read_with(cx, |s, _| s.stats().cloned())
        .expect("the page counted the cache");
    assert!(stats.threads >= threads, "every folder is counted");
    let labels = provider
        .list_labels(first_account(&provider).id)
        .unwrap()
        .len();

    select(&settings, RowId::ClearCache, cx);
    keys(cx, "enter");
    assert_eq!(
        provider.count_threads(&all).unwrap(),
        threads,
        "asked first"
    );
    assert!(current(&settings, cx).label.starts_with("Press again"));
    keys(cx, "escape");
    assert_eq!(current(&settings, cx).label, "Clear cache…");

    keys(cx, "enter enter");
    assert_eq!(provider.count_threads(&all).unwrap(), 0);
    assert_eq!(settings.read_with(cx, |s, _| s.stats().unwrap().threads), 0);
    // Accounts and labels are not part of the cache.
    assert!(!provider.list_accounts().unwrap().is_empty());
    assert_eq!(
        provider
            .list_labels(first_account(&provider).id)
            .unwrap()
            .len(),
        labels
    );
}

#[gpui::test]
fn settings_open_from_the_shell_on_a_requested_page(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell_with(DemoProvider::with_size(20), cx, |_| {});
    keys(cx, "cmd-,");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Settings));
    // General comes first: enter cycles the theme.
    let mode = cx.update(|_, cx| Theme::get(cx).mode);
    keys(cx, "enter");
    assert_ne!(cx.update(|_, cx| Theme::get(cx).mode), mode);
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);

    // Asking for a page first opens Settings there: the first row of
    // Accounts is the first account, and `right` opens it.
    cx.update(|_, cx| rumomail_app::ui::settings::request_page(Page::Accounts, cx));
    keys(cx, "cmd-,");
    keys(cx, "right down enter");
    type_text(cx, "Home");
    keys(cx, "enter");
    assert_eq!(first_account(&provider).alias.as_deref(), Some("Home"));

    // "Add Google account" hands over to the sign-in flow.
    cx.update(|_, cx| rumomail_app::ui::settings::request_page(Page::Accounts, cx));
    keys(cx, "escape cmd-,");
    let add = provider.list_accounts().unwrap().len();
    for _ in 0..add {
        keys(cx, "down");
    }
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::AddAccount));
}

// ---------------------------------------------------------------------------
// Adding an account
// ---------------------------------------------------------------------------

fn open_flow(
    cx: &mut TestAppContext,
    tweak: impl FnOnce(&mut AppConfig),
    before: impl FnOnce(&DemoProvider, &mut gpui::App),
) -> (Entity<AddAccountFlow>, DemoProvider, &mut VisualTestContext) {
    let provider = DemoProvider::with_size(10);
    install(&provider, cx, tweak);
    cx.update(|cx| before(&provider, cx));
    let slot: Rc<RefCell<Option<Entity<AddAccountFlow>>>> = Rc::default();
    hang_guard::arm();
    let (_host, cx) = cx.add_window_view({
        let slot = slot.clone();
        move |window, cx| {
            let flow = cx.new(|cx| AddAccountFlow::new(window, cx));
            *slot.borrow_mut() = Some(flow.clone());
            Host(flow.into())
        }
    });
    let flow = slot.borrow_mut().take().unwrap();
    cx.update(|window, cx| window.focus(&flow.focus_handle(cx), cx));
    cx.run_until_parked();
    (flow, provider, cx)
}

fn state(flow: &Entity<AddAccountFlow>, cx: &mut VisualTestContext) -> FlowState {
    flow.read_with(cx, |flow, _| flow.state().clone())
}

fn auth_flow(id: u64) -> AuthFlow {
    AuthFlow {
        flow_id: id,
        authorize_url: format!("https://accounts.google.com/o/oauth2/v2/auth?state={id}"),
    }
}

#[gpui::test]
fn adding_an_account_starts_with_the_app_password_form(cx: &mut TestAppContext) {
    let (flow, _provider, cx) = open_flow(cx, |_| {}, |_, _| {});
    assert_eq!(state(&flow, cx), FlowState::Form);
    assert!(!flow.read_with(cx, |flow, _| flow.advanced_open()));
    // "Sign in with Google" is reached from the form and left with escape.
    keys(cx, "cmd-g");
    assert!(matches!(state(&flow, cx), FlowState::Failed(_)));
    keys(cx, "escape");
    assert_eq!(state(&flow, cx), FlowState::Form);
}

#[gpui::test]
fn demo_mode_says_why_it_cannot_sign_in(cx: &mut TestAppContext) {
    // By default the modal asks for an address and an app password.
    let (flow, _provider, cx) = open_flow(cx, |_| {}, |_, cx| accounts::request_oauth(cx));
    let FlowState::Failed(message) = state(&flow, cx) else {
        panic!("the demo provider cannot start OAuth");
    };
    assert!(message.contains("demo data"), "{message}");
    // Enter tries again (and gets the same answer).
    keys(cx, "enter");
    assert!(matches!(state(&flow, cx), FlowState::Failed(_)));
}

#[gpui::test]
fn missing_credentials_are_asked_for_and_saved(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().to_path_buf();
    let (flow, _provider, cx) = open_flow(
        cx,
        |config| {
            config.demo = false;
            config.paths.data_dir = data_dir.clone();
        },
        |_, cx| accounts::request_oauth(cx),
    );
    assert_eq!(state(&flow, cx), FlowState::NeedsCredentials);
    assert!(!config(cx).google.is_configured());

    // Enter without a client id is refused in place.
    keys(cx, "enter");
    assert_eq!(state(&flow, cx), FlowState::NeedsCredentials);
    assert!(flow.read_with(cx, |flow, _| flow.problem().is_some()));

    type_text(cx, "1234-abc.apps.googleusercontent.com");
    keys(cx, "tab");
    type_text(cx, "GOCSPX-secret");
    keys(cx, "enter");
    let saved = config(cx);
    assert_eq!(
        saved.google.client_id.as_deref(),
        Some("1234-abc.apps.googleusercontent.com")
    );
    assert_eq!(saved.google.client_secret.as_deref(), Some("GOCSPX-secret"));
    assert!(
        flow.read_with(cx, |flow, cx| flow
            .client_secret_input()
            .read(cx)
            .is_empty()),
        "the secret does not linger in the field"
    );

    // config.toml was written, private to the user.
    let file = data_dir.join("config.toml");
    let text = std::fs::read_to_string(&file).expect("config.toml exists");
    assert!(text.contains("1234-abc.apps.googleusercontent.com"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // The demo service still cannot sign in; its answer is shown with the
    // fields so the credentials can be corrected.
    assert_eq!(state(&flow, cx), FlowState::NeedsCredentials);
    assert!(flow.read_with(cx, |flow, _| flow.problem().is_some()));
}

#[gpui::test]
fn a_finished_sign_in_asks_for_an_alias_and_colour(cx: &mut TestAppContext) {
    let (flow, provider, cx) = open_flow(cx, |_| {}, |_, _| {});
    flow.update(cx, |flow, cx| flow.flow_started(Ok(auth_flow(7)), cx));
    cx.run_until_parked();
    assert_eq!(state(&flow, cx), FlowState::Waiting(auth_flow(7)));

    // `c` copies the link for another browser.
    keys(cx, "c");
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some(auth_flow(7).authorize_url)
    );

    // Somebody else's flow finishing is not ours.
    let account = provider
        .insert_account(&rumomail_core::NewAccount {
            connection: Default::default(),
            email: "new@example.com".into(),
            display_name: "New".into(),
        })
        .unwrap();
    provider.publish(ServiceEvent::AccountAdded {
        flow_id: 99,
        account: account.clone(),
    });
    cx.run_until_parked();
    assert!(matches!(state(&flow, cx), FlowState::Waiting(_)));

    provider.publish(ServiceEvent::AccountAdded {
        flow_id: 7,
        account: account.clone(),
    });
    cx.run_until_parked();
    assert_eq!(
        state(&flow, cx),
        FlowState::Added(Box::new(account.clone()))
    );
    assert!(!flow.read_with(cx, |flow, _| flow.is_reauth()));

    // The alias field has the keyboard; ctrl-n steps through the colours.
    type_text(cx, "Side project");
    let first = flow.read_with(cx, |flow, _| flow.chosen_color());
    keys(cx, "ctrl-n");
    let chosen = flow.read_with(cx, |flow, _| flow.chosen_color()).unwrap();
    assert_ne!(Some(chosen), first);
    // Tab reaches the colour row, where the arrows work too.
    keys(cx, "tab right left");
    assert_eq!(
        flow.read_with(cx, |flow, _| flow.chosen_color()),
        Some(chosen)
    );
    keys(cx, "enter");

    let stored = provider
        .list_accounts()
        .unwrap()
        .into_iter()
        .find(|a| a.id == account.id)
        .unwrap();
    assert_eq!(stored.alias.as_deref(), Some("Side project"));
    assert_eq!(stored.color.as_deref(), Some(chosen));
}

#[gpui::test]
fn a_failed_sign_in_can_be_retried(cx: &mut TestAppContext) {
    let (flow, provider, cx) = open_flow(cx, |_| {}, |_, _| {});
    flow.update(cx, |flow, cx| flow.flow_started(Ok(auth_flow(3)), cx));
    provider.publish(ServiceEvent::AuthFailed {
        flow_id: 3,
        message: "Google did not grant access.".into(),
    });
    cx.run_until_parked();
    assert_eq!(
        state(&flow, cx),
        FlowState::Failed("Google did not grant access.".into())
    );
    // Enter starts over: the service is asked again.
    keys(cx, "enter");
    let FlowState::Failed(message) = state(&flow, cx) else {
        panic!("the demo provider refuses again");
    };
    assert!(message.contains("demo data"));

    // Network trouble is reported, not mistaken for missing credentials.
    flow.update(cx, |flow, cx| {
        flow.flow_started(Err(Error::Network("offline".into())), cx);
    });
    let FlowState::Failed(message) = state(&flow, cx) else {
        panic!("a network error fails the flow");
    };
    assert!(message.contains("offline"));
}

#[gpui::test]
fn signing_in_again_skips_the_naming_step(cx: &mut TestAppContext) {
    let (flow, provider, cx) = open_flow(
        cx,
        |_| {},
        |provider, cx| {
            accounts::request_reauth(provider.list_accounts().unwrap()[0].id, cx);
        },
    );
    // Accounts load in the background; the request is taken when they are in.
    let account = first_account(&provider);
    assert!(flow.read_with(cx, |flow, _| flow.is_reauth()));
    flow.update(cx, |flow, cx| flow.flow_started(Ok(auth_flow(5)), cx));
    provider.publish(ServiceEvent::AccountAdded {
        flow_id: 5,
        account: account.clone(),
    });
    cx.run_until_parked();
    assert!(
        !matches!(
            state(&flow, cx),
            FlowState::Added(_) | FlowState::Waiting(_)
        ),
        "re-authentication is done when Google says so"
    );
    assert_eq!(first_account(&provider).alias, account.alias);
}

// ---------------------------------------------------------------------------
// Onboarding
// ---------------------------------------------------------------------------

#[gpui::test]
fn onboarding_leads_to_the_app_password_form(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().to_path_buf();
    let (shell, _provider, cx) = open_shell_with(DemoProvider::empty(), cx, |config| {
        config.demo = false;
        config.paths.data_dir = data_dir.clone();
    });
    assert_eq!(overlay(&shell, cx), None);
    assert!(!config(cx).google.is_configured());

    // The pages turn from the keyboard; nothing has to be read first.
    keys(cx, "right right right left");
    assert_eq!(overlay(&shell, cx), None);

    // Enter goes on, then adds an account: the address and app password
    // form, with no OAuth client asked for.
    keys(cx, "enter enter");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::AddAccount));
    assert!(!config(cx).google.is_configured());
    assert!(!data_dir.join("config.toml").exists(), "nothing was saved");

    // Escape closes it; application shortcuts work on the screen.
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
    keys(cx, "cmd-,");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Settings));
}

fn open_onboarding(
    connect: Scripted,
    cx: &mut TestAppContext,
) -> (Entity<Onboarding>, &mut VisualTestContext) {
    install(&DemoProvider::empty(), cx, |config| {
        config.ai.enabled = true
    });
    cx.update(|cx| connect::install(Arc::new(connect), cx));
    hang_guard::arm();
    let (screen, cx) = cx.add_window_view(Onboarding::new);
    cx.update(|window, cx| window.focus(&screen.focus_handle(cx), cx));
    cx.run_until_parked();
    (screen, cx)
}

fn step(screen: &Entity<Onboarding>, cx: &mut VisualTestContext) -> Step {
    screen.read_with(cx, |screen, _| screen.step())
}

fn connected(screen: &Entity<Onboarding>, cx: &mut VisualTestContext) -> bool {
    screen.read_with(cx, |screen, cx| {
        screen.assistant().read(cx).connected().is_some()
    })
}

#[gpui::test]
fn the_onboarding_pages_turn_and_stop_at_the_ends(cx: &mut TestAppContext) {
    let (screen, cx) = open_onboarding(Scripted::default(), cx);
    let before = config(cx);
    for (key, expected) in [
        ("left", Step::Welcome),
        ("right", Step::Assistant),
        // No channels without an AI to sort the mail.
        ("tab", Step::Keyboard),
        ("l", Step::Connect),
        ("right", Step::Connect),
        ("shift-tab", Step::Keyboard),
        ("h", Step::Assistant),
        ("left", Step::Welcome),
    ] {
        keys(cx, key);
        assert_eq!(step(&screen, cx), expected, "after {key}");
    }
    let after = config(cx);
    assert_eq!(after.ai, before.ai, "looking around changes nothing");
    assert_eq!(after.channels, before.channels);
}

#[gpui::test]
fn a_found_assistant_is_connected_with_enter_and_offers_channels(cx: &mut TestAppContext) {
    let (screen, cx) = open_onboarding(Scripted::default(), cx);
    keys(cx, "enter");
    keys(cx, "enter");
    cx.run_until_parked();
    assert!(connected(&screen, cx));
    assert_eq!(step(&screen, cx), Step::Assistant, "its answer is shown");
    let it = config(cx);
    assert!(it.ai.enabled);
    assert!(it.ai.model.is_some_and(|model| model.contains("claude")));

    keys(cx, "enter");
    assert_eq!(step(&screen, cx), Step::Channels);
    assert!(!config(cx).channels.enabled, "nothing is sorted unasked");
    // Up from "Not now": all of the Inbox, then new mail only.
    keys(cx, "up");
    let it = config(cx).channels;
    assert!(it.enabled && it.read_text && it.since.is_none());
    keys(cx, "up");
    let it = config(cx).channels;
    assert!(it.enabled && it.since.is_some());
    keys(cx, "down down");
    assert!(!config(cx).channels.enabled);
    keys(cx, "enter");
    assert_eq!(step(&screen, cx), Step::Keyboard);
}

#[gpui::test]
fn an_assistant_that_fails_says_so_and_changes_nothing(cx: &mut TestAppContext) {
    let (screen, cx) = open_onboarding(
        Scripted {
            error: Some("The browser was closed.".into()),
            ..Scripted::default()
        },
        cx,
    );
    let before = config(cx);
    keys(cx, "enter");
    keys(cx, "enter");
    cx.run_until_parked();
    assert!(!connected(&screen, cx));
    let error = screen.read_with(cx, |screen, cx| {
        screen.assistant().read(cx).error().map(|it| it.to_string())
    });
    assert!(error.is_some_and(|it| it.contains("The browser was closed.")));
    assert_eq!(config(cx).ai, before.ai);
    // And one can still go on.
    keys(cx, "right");
    assert_eq!(step(&screen, cx), Step::Keyboard);
}

#[gpui::test]
fn a_sign_in_that_has_ended_leads_to_the_browser(cx: &mut TestAppContext) {
    let (screen, cx) = open_onboarding(
        Scripted {
            error: Some("Claude Code is not signed in.".into()),
            ..Scripted::default()
        },
        cx,
    );
    let ready = |cx: &mut VisualTestContext| {
        screen.read_with(cx, |screen, cx| {
            let found = screen.assistant().read(cx).cards();
            let claude = found.into_iter().find(|card| card.title == "Claude");
            claude.map(|card| card.choice)
        })
    };
    keys(cx, "enter");
    let choice = |ready| {
        Some(Choice::Account {
            which: Assistant::Claude,
            ready,
        })
    };
    assert_eq!(ready(cx), choice(true));
    keys(cx, "enter");
    cx.run_until_parked();
    assert_eq!(ready(cx), choice(false));
    assert!(!connected(&screen, cx));
}

#[gpui::test]
fn typing_an_api_key_turns_no_pages(cx: &mut TestAppContext) {
    let (screen, cx) = open_onboarding(Scripted::default(), cx);
    keys(cx, "enter");
    keys(cx, "down down enter");
    cx.run_until_parked();
    let form = |cx: &mut VisualTestContext| {
        screen.read_with(cx, |screen, cx| {
            screen.assistant().read(cx).form().is_some()
        })
    };
    assert!(form(cx), "the third card asks for a key");
    // Letters that turn pages elsewhere.
    cx.simulate_input("hlj-key");
    assert_eq!(step(&screen, cx), Step::Assistant);
    assert!(form(cx));
    keys(cx, "enter");
    cx.run_until_parked();
    assert!(connected(&screen, cx));
    let saved = config(cx);
    assert!(saved.ai.model.is_some_and(|model| model.contains("gemini")));
    keys(cx, "enter");
    assert_eq!(step(&screen, cx), Step::Channels, "the keyboard is back");
}

#[gpui::test]
fn going_without_ai_turns_it_off(cx: &mut TestAppContext) {
    let (screen, cx) = open_onboarding(Scripted::default(), cx);
    keys(cx, "enter");
    settle(cx);
    let at = cx
        .debug_bounds("onboarding-no-ai-label")
        .expect("Go without AI")
        .center();
    cx.simulate_click(at, Modifiers::none());
    assert!(!config(cx).ai.enabled);
    assert_eq!(step(&screen, cx), Step::Keyboard);
}

/// Let every animation of the screen run out.
fn settle(cx: &mut VisualTestContext) {
    for _ in 0..400 {
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(16));
        if !cx.update(|window, cx| {
            let asked = window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
            asked > 0
        }) {
            return;
        }
    }
    panic!("the screen never comes to rest");
}

#[gpui::test]
fn every_page_comes_to_rest(cx: &mut TestAppContext) {
    let (screen, cx) = open_onboarding(Scripted::default(), cx);
    settle(cx);
    keys(cx, "enter");
    settle(cx);
    keys(cx, "enter");
    cx.run_until_parked();
    settle(cx);
    for expected in [Step::Channels, Step::Keyboard, Step::Connect] {
        keys(cx, "enter");
        assert_eq!(step(&screen, cx), expected);
        if expected == Step::Keyboard {
            keys(cx, "j s e e e e");
            assert_eq!(step(&screen, cx), expected, "practising stays here");
        }
        settle(cx);
    }
}

// ---------------------------------------------------------------------------
// Agent confirmations
// ---------------------------------------------------------------------------

mod confirmations {
    use super::*;
    use rumomail_app::ui::settings::mcp_confirm::{McpConfirm, Outcome, watch_confirmations};
    use rumomail_core::Timestamp;
    use rumomail_core::mcp::{
        ConfirmationBroker, ConfirmationDetail, ConfirmationState, GuardedAction, NewConfirmation,
    };
    use std::time::Duration;

    fn ask(broker: &ConfirmationBroker, id: &str) -> rumomail_core::mcp::ConfirmationRequest {
        broker.request(
            id.to_owned(),
            NewConfirmation {
                action: GuardedAction::Send,
                tool: "send_message".into(),
                summary: "Send \"Q3 numbers\" to ada@example.com".into(),
                details: vec![
                    ConfirmationDetail {
                        label: "To".into(),
                        value: "ada@example.com".into(),
                    },
                    ConfirmationDetail {
                        label: "Body".into(),
                        value: "Numbers attached.".into(),
                    },
                ],
                account_id: None,
                client: Some("test-agent 1.0".into()),
                fingerprint: "abc".into(),
            },
            Timestamp::now(),
            Duration::from_secs(120),
        )
    }

    fn open_dialog<'a>(
        id: &str,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<McpConfirm>,
        Arc<ConfirmationBroker>,
        &'a mut VisualTestContext,
    ) {
        let provider = DemoProvider::with_size(5);
        install(&provider, cx, |_| {});
        let broker = Arc::new(ConfirmationBroker::new());
        let request = ask(&broker, id);
        let slot: Rc<RefCell<Option<Entity<McpConfirm>>>> = Rc::default();
        hang_guard::arm();
        let (_host, cx) = cx.add_window_view({
            let slot = slot.clone();
            let broker = broker.clone();
            move |window, cx| {
                let dialog = cx.new(|cx| McpConfirm::new(request, broker, window, cx));
                *slot.borrow_mut() = Some(dialog.clone());
                Host(dialog.into())
            }
        });
        let dialog = slot.borrow_mut().take().unwrap();
        cx.update(|window, cx| window.focus(&dialog.focus_handle(cx), cx));
        cx.run_until_parked();
        (dialog, broker, cx)
    }

    #[gpui::test]
    fn plain_enter_does_not_approve_but_cmd_enter_does(cx: &mut TestAppContext) {
        let (dialog, broker, cx) = open_dialog("c1", cx);
        keys(cx, "enter space y");
        assert_eq!(
            broker.state("c1", Timestamp::now()),
            ConfirmationState::Pending
        );
        assert_eq!(dialog.read_with(cx, |d, _| d.outcome()), Outcome::Waiting);

        keys(cx, "cmd-enter");
        assert_eq!(
            broker.state("c1", Timestamp::now()),
            ConfirmationState::Approved
        );
        assert_eq!(dialog.read_with(cx, |d, _| d.outcome()), Outcome::Approved);
    }

    #[gpui::test]
    fn escape_denies(cx: &mut TestAppContext) {
        let (dialog, broker, cx) = open_dialog("c2", cx);
        keys(cx, "escape");
        assert_eq!(
            broker.state("c2", Timestamp::now()),
            ConfirmationState::Denied
        );
        assert_eq!(dialog.read_with(cx, |d, _| d.outcome()), Outcome::Denied);
        // A second answer changes nothing.
        keys(cx, "cmd-enter");
        assert_eq!(
            broker.state("c2", Timestamp::now()),
            ConfirmationState::Denied
        );
    }

    #[gpui::test]
    fn new_requests_reach_the_ui_thread(cx: &mut TestAppContext) {
        let broker = Arc::new(ConfirmationBroker::new());
        let seen: Rc<RefCell<Vec<String>>> = Rc::default();
        let _task = cx.update(|cx| {
            let seen = seen.clone();
            watch_confirmations(broker.clone(), cx, move |request, _, _| {
                seen.borrow_mut().push(request.id);
            })
        });
        ask(&broker, "c3");
        ask(&broker, "c4");
        cx.run_until_parked();
        assert_eq!(*seen.borrow(), ["c3", "c4"]);
    }
}

/// "New label…", "New shared label…" and "Edit account tag…" each land in
/// their own field, ready to type; they used to open the same page with the
/// cursor on the account selector.
#[gpui::test]
fn label_and_tag_commands_open_their_own_field(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell_with(DemoProvider::with_size(40), cx, |_| {});
    let account = first_account(&provider);
    let settings_view = |cx: &mut VisualTestContext| overlay(&shell, cx);

    // cmd-shift-n: type a name, enter, and the label exists.
    keys(cx, "cmd-shift-n");
    assert_eq!(settings_view(cx), Some(OverlayKind::Settings));
    type_text(cx, "Receipts 2026");
    keys(cx, "enter");
    let labels = provider.list_labels(account.id).unwrap();
    assert!(
        labels.iter().any(|label| label.name == "Receipts 2026"),
        "the label was created from the keyboard alone"
    );
    keys(cx, "escape");
    assert_eq!(settings_view(cx), None);

    // "New shared label…" starts the shared label, not a per-account one.
    let before = provider.list_shared_labels().unwrap().len();
    shell.update_in(cx, |_, window, cx| {
        window.dispatch_action(Box::new(rumomail_app::keymap::NewSharedLabel), cx);
    });
    cx.run_until_parked();
    type_text(cx, "Tax");
    keys(cx, "enter");
    let shared = provider.list_shared_labels().unwrap();
    assert_eq!(shared.len(), before + 1);
    assert!(shared.iter().any(|s| s.name == "Tax"));
    assert!(
        !provider
            .list_labels(account.id)
            .unwrap()
            .iter()
            .any(|label| label.name == "Tax"),
        "no per-account label was made"
    );
    keys(cx, "escape");

    // "Edit account tag…" edits the alias of the account in view.
    shell.update_in(cx, |_, window, cx| {
        window.dispatch_action(Box::new(rumomail_app::keymap::EditAccountTag), cx);
    });
    cx.run_until_parked();
    type_text(cx, "Main");
    keys(cx, "enter");
    let alias = provider
        .list_accounts()
        .unwrap()
        .into_iter()
        .find(|a| a.id == account.id)
        .unwrap()
        .alias;
    assert_eq!(alias.as_deref(), Some("Main"));
}

// ---------------------------------------------------------------------------
// Round 4 (app-items): A21 Assistant page, A23 Shortcuts filter, A3 default
// mail app, R1 plain text, the non-Gmail password words
// ---------------------------------------------------------------------------

fn labels(settings: &Entity<Settings>, cx: &mut VisualTestContext) -> Vec<String> {
    settings.read_with(cx, |settings, cx| {
        settings.rows(cx).into_iter().map(|row| row.label).collect()
    })
}

#[gpui::test]
fn the_assistant_page_names_the_provider_lists_models_and_the_canvas_guardrails(
    cx: &mut TestAppContext,
) {
    let (settings, _provider, cx) = open_settings(Page::Assistant, cx);
    let all = labels(&settings, cx);
    // Two honest sections.
    assert!(all.iter().any(|l| l == "Assistant (no tools)"), "{all:#?}");
    assert!(all.iter().any(|l| l == "Canvas agent"), "{all:#?}");
    for guardrail in rumomail_core::canvas::GUARDRAILS {
        let head: String = guardrail.chars().skip(1).take(24).collect();
        assert!(
            all.iter().any(|l| l.contains(&head)),
            "the guardrail {guardrail:?} is listed"
        );
    }
    // The provider it is signed in with (demo: nothing is run).
    let status = row(&settings, &RowId::AiEnabled, cx).map(|_| ());
    assert!(status.is_some());
    let info = settings
        .read_with(cx, |settings, cx| {
            settings
                .rows(cx)
                .into_iter()
                .find(|row| row.label == "Status")
        })
        .expect("a status row");
    let Control::Info(text) = &info.control else {
        panic!("{info:?}");
    };
    assert!(text.contains("Codex") || text.contains("Roder"), "{text}");

    // The Model row says what is chosen and opens the model picker.
    let model = row(&settings, &RowId::AiModelChoice, cx).expect("a model row");
    let Control::Menu { value, detail } = &model.control else {
        panic!("{model:?}");
    };
    assert_eq!(value, "Roder's default (GPT-6.3 Astra)");
    assert_eq!(detail, "Codex");
    assert!(
        model.spoken().contains("Roder's default"),
        "{}",
        model.spoken()
    );

    // Canvas switches live on the page that explains them.
    let before = config(cx).canvas.unattended_actions;
    select(&settings, RowId::CanvasUnattended, cx);
    keys(cx, "enter");
    assert_eq!(config(cx).canvas.unattended_actions, !before);
}

#[gpui::test]
fn the_shortcuts_page_filters_as_you_type(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::Shortcuts, cx);
    let all = labels(&settings, cx);
    assert!(all.len() > 30, "{}", all.len());
    // `/` puts the cursor in the filter.
    keys(cx, "/");
    assert!(settings.read_with(cx, |s, _| s.is_editing()));
    type_text(cx, "archive");
    let filtered = labels(&settings, cx);
    assert!(filtered.len() < all.len() / 2, "{filtered:#?}");
    assert!(
        filtered
            .iter()
            .any(|l| l.to_lowercase().contains("archive")),
        "{filtered:#?}"
    );
    assert!(!filtered.iter().any(|l| l == "Compose"), "{filtered:#?}");
    // Nothing matches: one honest line.
    keys(cx, "cmd-a");
    type_text(cx, "zzqqxx");
    let none = labels(&settings, cx);
    assert!(
        none.iter().any(|l| l.contains("No shortcut matches")),
        "{none:#?}"
    );
    // Escape keeps the filter's text out of the config.
    keys(cx, "escape");
}

#[gpui::test]
fn general_offers_the_default_mail_app_and_plain_text(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::General, cx);
    let all = labels(&settings, cx);
    assert!(all.iter().any(|l| l == "Default mail app"), "{all:#?}");
    // R1: Prefer plain text is a toggle in Reading.
    assert!(!config(cx).reading.prefer_plain_text);
    select(&settings, RowId::PreferPlainText, cx);
    keys(cx, "enter");
    assert!(config(cx).reading.prefer_plain_text);
    // The opt-in button is never pressed here: it would change this Mac's
    // mail handler.
}

#[gpui::test]
fn non_gmail_addresses_get_their_providers_password_words(cx: &mut TestAppContext) {
    let (flow, _provider, cx) = open_flow(cx, |_| {}, |_, _| {});
    let placeholder = |flow: &Entity<AddAccountFlow>, cx: &mut VisualTestContext| -> String {
        flow.read_with(cx, |flow, cx| {
            flow.password_input().read(cx).placeholder_text().to_owned()
        })
    };
    // The form starts as Gmail's.
    assert_eq!(placeholder(&flow, cx), "abcd efgh ijkl mnop");
    type_text(cx, "ada@icloud.com");
    assert_eq!(
        flow.read_with(cx, |flow, _| flow.provider()),
        rumomail_core::account::MailProvider::ICloud
    );
    assert_ne!(placeholder(&flow, cx), "abcd efgh ijkl mnop");
    assert_eq!(
        placeholder(&flow, cx),
        accounts::password_placeholder(rumomail_core::account::MailProvider::ICloud)
    );
}

/// A21: on every page every control (switch, segmented choice, stepper,
/// read-only value, text value, button hint, key caps) ends at one trailing
/// edge; a stepper's `›` slot is that edge's last 14 pt.
#[gpui::test]
fn every_settings_control_ends_at_one_trailing_edge(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::General, cx);
    let mut pages = 0;
    for page in Page::ALL {
        settings.update(cx, |settings, cx| settings.show_page(page, cx));
        cx.run_until_parked();
        let rows = settings.read_with(cx, |settings, cx| settings.rows(cx));
        let mut edges: Vec<(usize, f32)> = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            let selector: &'static str =
                Box::leak(format!("settings-row-{index}-control").into_boxed_str());
            if let Some(bounds) = cx.debug_bounds(selector) {
                // A stepper's box includes its arrow slot (10 pt and a 4 pt
                // gap); its value ends where the others end.
                let slot = if row.control.is_stepper() { 14. } else { 0. };
                edges.push((index, f32::from(bounds.right()) - slot));
            }
        }
        if edges.len() < 2 {
            continue;
        }
        pages += 1;
        let first = edges[0].1;
        for (index, right) in &edges {
            assert!(
                (right - first).abs() <= 0.5,
                "{page:?} row {index} ends at {right}, row {} at {first}",
                edges[0].0
            );
        }
    }
    assert!(pages >= 3, "only {pages} pages had controls to compare");
}

/// Standing alignment rule on every settings page, light and dark: a row's
/// label (with its help line) and its control (switch, popup value,
/// stepper, button, key caps) share one centre line within 0.5 pt.
#[gpui::test]
fn every_settings_row_centres_its_label_and_control(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::General, cx);
    let centre = |cx: &mut VisualTestContext, selector: String| -> Option<f32> {
        let selector: &'static str = Box::leak(selector.into_boxed_str());
        cx.debug_bounds(selector)
            .map(|bounds| f32::from(bounds.center().y))
    };
    let mut measured = 0;
    for dark in [true, false] {
        cx.update(|window, cx| {
            use rumomail_app::theme::Theme;
            Theme::install(if dark { Theme::dark() } else { Theme::light() }, cx);
            window.refresh();
        });
        for page in Page::ALL {
            settings.update(cx, |settings, cx| settings.show_page(page, cx));
            cx.run_until_parked();
            for index in 0..80 {
                let (Some(label), Some(control)) = (
                    centre(cx, format!("settings-row-{index}-label")),
                    centre(cx, format!("settings-row-{index}-control")),
                ) else {
                    continue;
                };
                measured += 1;
                assert!(
                    (label - control).abs() <= 0.5,
                    "{page:?} row {index} (dark: {dark}): label at {label}, control at {control}"
                );
            }
        }
    }
    assert!(measured > 20, "only {measured} rows were measured");
}

// ---------------------------------------------------------------------------
// The model picker (Settings > Assistant)
// ---------------------------------------------------------------------------

fn model_picker(
    settings: &Entity<Settings>,
    cx: &mut VisualTestContext,
) -> Option<Entity<rumomail_app::ui::settings::model_picker::ModelPicker>> {
    settings.read_with(cx, |settings, _| settings.model_picker())
}

fn picker_lines(settings: &Entity<Settings>, cx: &mut VisualTestContext) -> (Vec<String>, String) {
    let picker = model_picker(settings, cx).expect("the model picker is open");
    picker.read_with(cx, |picker, _| {
        (picker.visible_lines(), picker.selected_title())
    })
}

fn open_model_picker(settings: &Entity<Settings>, cx: &mut VisualTestContext) {
    select(settings, RowId::AiModelChoice, cx);
    keys(cx, "enter");
    assert!(
        model_picker(settings, cx).is_some(),
        "enter opens the picker"
    );
}

#[gpui::test]
fn the_model_picker_filters_and_chooses_from_the_keyboard(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::Assistant, cx);
    assert_eq!(config(cx).ai.model, None);
    open_model_picker(&settings, cx);

    // Roder's default pinned first and highlighted (it is the current
    // choice); providers grouped, signed-in ones first; the custom row last.
    let (lines, selected) = picker_lines(&settings, cx);
    assert_eq!(lines[0], "Roder's default (GPT-6.3 Astra)");
    assert_eq!(selected, lines[0]);
    let headers: Vec<&String> = lines.iter().filter(|l| l.starts_with("# ")).collect();
    assert_eq!(
        headers,
        [
            "# Codex",
            "# Claude Code",
            "# SuperGrok",
            "# Claude",
            "# OpenRouter"
        ]
    );
    assert!(lines.contains(&"Google: Gemini Helium Latest".to_owned()));
    assert_eq!(lines.last().unwrap(), "Use a custom model reference…");

    // Typing filters by name, id or provider; the best match is
    // highlighted; down skips the provider headers.
    type_text(cx, "opus");
    let (lines, selected) = picker_lines(&settings, cx);
    assert_eq!(
        lines,
        [
            "# Claude Code",
            "Claude Code Opus 5.5",
            "# Claude",
            "claude-opus-5-5",
            "# OpenRouter",
            "Anthropic: Claude Opus 5.5",
            "Use a custom model reference…",
        ]
    );
    assert_eq!(selected, "Claude Code Opus 5.5");
    keys(cx, "down down");
    assert_eq!(picker_lines(&settings, cx).1, "Anthropic: Claude Opus 5.5");
    keys(cx, "up");
    assert_eq!(picker_lines(&settings, cx).1, "claude-opus-5-5");
    keys(cx, "down enter");

    // Chosen: written to the config as a reference (the model id keeps its
    // slash), the picker closes and the keyboard is back on the row.
    assert_eq!(
        config(cx).ai.model.as_deref(),
        Some("roder/openrouter/anthropic/claude-opus-5-5")
    );
    assert!(model_picker(&settings, cx).is_none());
    assert!(cx.update(|window, cx| settings.focus_handle(cx).is_focused(window)));
    assert_eq!(current(&settings, cx).id, RowId::AiModelChoice);
    let Control::Menu { value, detail } = current(&settings, cx).control else {
        panic!("a model row");
    };
    assert_eq!(
        (value.as_str(), detail.as_str()),
        ("Anthropic: Claude Opus 5.5", "OpenRouter")
    );

    // Reopened, it starts on the current choice; escape changes nothing.
    keys(cx, "enter");
    assert_eq!(picker_lines(&settings, cx).1, "Anthropic: Claude Opus 5.5");
    keys(cx, "escape");
    assert!(model_picker(&settings, cx).is_none());
    assert!(
        settings.read_with(cx, |_, _| true),
        "Settings stays open behind it"
    );
    assert_eq!(
        config(cx).ai.model.as_deref(),
        Some("roder/openrouter/anthropic/claude-opus-5-5")
    );

    // Back to Roder's default, found by name.
    keys(cx, "enter");
    type_text(cx, "default");
    assert_eq!(
        picker_lines(&settings, cx).1,
        "Roder's default (GPT-6.3 Astra)"
    );
    keys(cx, "enter");
    assert_eq!(config(cx).ai.model, None);
}

#[gpui::test]
fn the_model_picker_takes_a_custom_reference(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::Assistant, cx);

    // A whole reference typed in the filter can be used as it is.
    open_model_picker(&settings, cx);
    type_text(cx, "roder/acme/large");
    let (lines, selected) = picker_lines(&settings, cx);
    assert_eq!(lines, ["Use “roder/acme/large” as the model reference"]);
    assert_eq!(selected, lines[0]);
    keys(cx, "enter");
    assert_eq!(config(cx).ai.model.as_deref(), Some("roder/acme/large"));

    // It is kept (and current) even though Roder does not list it.
    keys(cx, "enter");
    let (lines, selected) = picker_lines(&settings, cx);
    assert_eq!(selected, "large");
    assert!(lines.contains(&"# Acme".to_owned()), "{lines:?}");

    // "Use a custom model reference…" opens the reference field with what
    // was typed; enter saves it.
    type_text(cx, "my-model");
    keys(cx, "up");
    assert_eq!(
        picker_lines(&settings, cx).1,
        "Use a custom model reference…"
    );
    keys(cx, "enter");
    assert!(model_picker(&settings, cx).is_none());
    assert!(settings.read_with(cx, |s, _| s.is_editing()));
    assert_eq!(current(&settings, cx).id, RowId::AiModel);
    type_text(cx, "roder/acme/small");
    keys(cx, "enter");
    assert_eq!(config(cx).ai.model.as_deref(), Some("roder/acme/small"));
}

#[gpui::test]
fn the_model_picker_handles_hundreds_of_models(cx: &mut TestAppContext) {
    use rumomail_ai::models::Model;
    use rumomail_app::ui::settings::assistant::{RoderInfo, RoderInfoCache};
    let (settings, _provider, cx) = open_settings(Page::Assistant, cx);
    // A catalogue the size of OpenRouter's, as Roder would report it.
    let mut info = RoderInfo::demo();
    for at in 0..800 {
        info.catalog.models.push(Model {
            provider: "openrouter".into(),
            id: format!("vendor{}/model-{at}", at % 50),
            name: Some(format!("Vendor {}: Model {at}", at % 50)),
            context_window: Some(128_000),
            reasoning: Vec::new(),
        });
    }
    cx.update(|_, cx| {
        cx.set_global(RoderInfoCache {
            info: Some(info),
            loading: false,
            loaded_at: None,
        })
    });
    cx.run_until_parked();
    let model = row(&settings, &RowId::AiModelChoice, cx).unwrap();
    assert!(
        model.help.as_deref().unwrap_or("").contains("808 models"),
        "{:?}",
        model.help
    );
    open_model_picker(&settings, cx);
    let (lines, _) = picker_lines(&settings, cx);
    assert!(lines.len() > 800, "{}", lines.len());
    // `up` from the top wraps to the last row; the list scrolls with it.
    keys(cx, "up up");
    assert_eq!(picker_lines(&settings, cx).1, "Vendor 49: Model 799");
    type_text(cx, "model 42");
    let (lines, selected) = picker_lines(&settings, cx);
    assert!(
        lines.contains(&"Vendor 42: Model 42".to_owned()),
        "{lines:?}"
    );
    assert!(selected.contains("Model 42"), "{selected}");
    keys(cx, "enter");
    assert!(
        config(cx)
            .ai
            .model
            .as_deref()
            .is_some_and(|m| m.starts_with("roder/openrouter/vendor")),
        "{:?}",
        config(cx).ai.model
    );
}

#[gpui::test]
fn the_model_picker_works_with_the_mouse(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::Assistant, cx);
    let click = |cx: &mut VisualTestContext, selector: String| {
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        let bounds = cx
            .debug_bounds(Box::leak(selector.clone().into_boxed_str()))
            .unwrap_or_else(|| panic!("{selector} is drawn"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
    };
    // A click on the Model row opens the picker.
    let index = settings.read_with(cx, |settings, cx| {
        settings
            .rows(cx)
            .iter()
            .position(|row| row.id == RowId::AiModelChoice)
            .unwrap()
    });
    click(cx, format!("settings-row-{index}-control"));
    assert!(model_picker(&settings, cx).is_some(), "a click opens it");

    // A click on a model chooses it.
    let (lines, _) = picker_lines(&settings, cx);
    let grok = lines.iter().position(|l| l == "Grok 4.7").unwrap();
    click(cx, format!("model-row-{grok}-content"));
    assert_eq!(
        config(cx).ai.model.as_deref(),
        Some("roder/supergrok/grok-4.7")
    );
    assert!(model_picker(&settings, cx).is_none());

    // A click outside closes it without a change.
    click(cx, format!("settings-row-{index}-control"));
    assert!(model_picker(&settings, cx).is_some());
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    cx.simulate_click(gpui::point(px(4.), px(4.)), gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(model_picker(&settings, cx).is_none());
    assert_eq!(
        config(cx).ai.model.as_deref(),
        Some("roder/supergrok/grok-4.7")
    );
}

#[gpui::test]
fn full_html_and_remote_images_are_on_by_default(cx: &mut TestAppContext) {
    // Offered everywhere (litehtml, drawn by the app); both on by default,
    // the readable view one switch away.
    let (settings, _provider, cx) = open_settings(Page::General, cx);
    let full = row(&settings, &RowId::FullHtml, cx).expect("the full HTML row");
    assert_eq!(full.label, "Show emails as designed (full HTML)");
    assert!(!full.disabled);
    let remote = row(&settings, &RowId::LoadRemoteImages, cx).expect("the remote row");
    assert_eq!(remote.label, "Load remote images");
    assert!(!remote.disabled);
    assert!(config(cx).reading.full_html);
    assert!(config(cx).reading.load_remote_images);

    select(&settings, RowId::FullHtml, cx);
    keys(cx, "enter");
    assert!(!config(cx).reading.full_html);
    select(&settings, RowId::LoadRemoteImages, cx);
    keys(cx, "enter");
    assert!(!config(cx).reading.load_remote_images);
}

#[gpui::test]
fn the_learning_page_sets_recording_automation_and_the_heartbeat(cx: &mut TestAppContext) {
    let (settings, _provider, cx) = open_settings(Page::Learning, cx);
    let defaults = config(cx);
    assert!(defaults.learning.record && defaults.learning.automate && defaults.learning.ai_pass);
    assert!(defaults.heartbeat.enabled);
    assert_eq!(current(&settings, cx).id, RowId::LearnRecord);

    keys(cx, "enter");
    assert!(!config(cx).learning.record, "recording can be turned off");
    select(&settings, RowId::LearnAutomate, cx);
    keys(cx, "enter");
    assert!(!config(cx).learning.automate);
    select(&settings, RowId::LearnAiPass, cx);
    keys(cx, "enter");
    assert!(!config(cx).learning.ai_pass);

    select(&settings, RowId::HeartbeatEvery, cx);
    keys(cx, "right");
    assert_eq!(config(cx).heartbeat.every, "1h");

    // Active hours must parse; nonsense is refused and the old value kept.
    select(&settings, RowId::HeartbeatHours, cx);
    keys(cx, "enter cmd-a");
    type_text(cx, "after lunch");
    keys(cx, "enter");
    assert_eq!(config(cx).heartbeat.active_hours, "07:00-23:00");
    keys(cx, "enter cmd-a");
    type_text(cx, "08:30-22:00");
    keys(cx, "enter");
    assert_eq!(config(cx).heartbeat.active_hours, "08:30-22:00");

    select(&settings, RowId::HeartbeatEnabled, cx);
    keys(cx, "enter");
    assert!(!config(cx).heartbeat.enabled);

    // The log, the files and the clear button are all on the page.
    for id in [
        RowId::LearnUserMd,
        RowId::LearnMemoryMd,
        RowId::HeartbeatChecklist,
        RowId::LearnFilterKind,
        RowId::LearnFilterSource,
        RowId::LearnClear,
    ] {
        assert!(row(&settings, &id, cx).is_some(), "{id:?}");
    }
    let off = settings.read_with(cx, |s, cx| {
        s.rows(cx)
            .into_iter()
            .any(|row| row.label == "Recording is off.")
    });
    assert!(off, "says why the log is empty");
}

/// Settings › Learning has "Tell RumoMail what you want instead" under each
/// open suggestion, by keyboard: `enter` opens the field, `escape` closes
/// it unsent, `enter` sends; the outcome is a line on the page with Undo.
#[gpui::test]
fn the_learning_page_takes_typed_feedback_on_a_suggestion(cx: &mut TestAppContext) {
    use rumomail_app::integration::learning::LearningStack;
    use rumomail_core::learn::{Suggestion, SuggestionKind, SuggestionOrigin, SuggestionState};

    let provider = DemoProvider::with_size(30);
    install(&provider, cx, |_| {});
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(rumomail_store::SqliteStore::open_in_memory().unwrap());
    let account = store
        .insert_account(&rumomail_core::model::NewAccount::gmail_api(
            "me@example.com",
            "Me",
        ))
        .unwrap()
        .id;
    let shared = Arc::new(parking_lot::RwLock::new(AppConfig {
        paths: rumomail_core::config::Paths::at(dir.path()),
        ..AppConfig::default()
    }));
    let stack = Arc::new(LearningStack::new(
        store.clone(),
        store.clone(),
        provider.service(),
        None,
        shared,
        None,
        Arc::new(|| false),
    ));
    let now = rumomail_core::Timestamp::now();
    let waymo = Suggestion {
        id: Suggestion::key(
            SuggestionKind::AutoArchive,
            Some(account),
            "noreply@waymo.com",
            None,
        ),
        kind: SuggestionKind::AutoArchive,
        account: Some(account),
        target: "noreply@waymo.com".into(),
        label: None,
        label_name: None,
        reason: "You ignored 13 of 13 emails from noreply@waymo.com in the last month".into(),
        confidence: 0.9,
        evidence: 13,
        state: SuggestionState::Open,
        origin: SuggestionOrigin::Patterns,
        created_at: now,
        updated_at: now,
        example: None,
    };
    stack.learn.upsert_suggestion(&waymo).unwrap();
    cx.update(|cx| {
        rumomail_app::ui::learn::install(
            rumomail_app::ui::learn::LearnDeps {
                stack: stack.clone(),
                notify: Arc::new(|_| false),
                clock: Arc::new(rumomail_core::Timestamp::now),
                launch_delay: std::time::Duration::from_secs(3600),
            },
            cx,
        );
    });
    cx.run_until_parked();
    let slot: Rc<RefCell<Option<Entity<Settings>>>> = Rc::default();
    hang_guard::arm();
    let (_host, cx) = cx.add_window_view({
        let slot = slot.clone();
        move |window, cx| {
            let settings = cx.new(|cx| Settings::on_page(Page::Learning, window, cx));
            *slot.borrow_mut() = Some(settings.clone());
            Host(settings.into())
        }
    });
    let settings = slot.borrow_mut().take().unwrap();
    cx.update(|window, cx| window.focus(&settings.focus_handle(cx), cx));
    cx.run_until_parked();

    let tell = RowId::LearnTell(waymo.id.clone());
    let row_now = row(&settings, &tell, cx).expect("a Tell RumoMail row under the suggestion");
    assert_eq!(row_now.label, "Tell RumoMail what you want instead");
    assert_eq!(row_now.indent, 1);
    let Control::Text { placeholder, .. } = &row_now.control else {
        panic!("a text row");
    };
    assert!(placeholder.starts_with("Something else?"));

    // Keyboard: down to it from the Dismiss row; enter opens the field.
    select(&settings, RowId::LearnDismiss(waymo.id.clone()), cx);
    keys(cx, "down");
    assert_eq!(current(&settings, cx).id, tell);
    keys(cx, "enter");
    assert!(settings.read_with(cx, |s, _| s.is_editing()));
    type_text(cx, "keep them");
    keys(cx, "escape");
    assert!(!settings.read_with(cx, |s, _| s.is_editing()));
    assert!(
        row(&settings, &RowId::LearnAccept(waymo.id.clone()), cx).is_some(),
        "escape sent nothing"
    );

    keys(cx, "enter");
    type_text(cx, "keep them in the inbox");
    keys(cx, "enter");
    let line = "Noted — RumoMail won't suggest archiving mail from noreply@waymo.com again";
    let shown = settings.read_with(cx, |s, cx| s.rows(cx).into_iter().any(|r| r.label == line));
    assert!(shown, "the outcome is on the page");
    assert!(row(&settings, &RowId::LearnAccept(waymo.id.clone()), cx).is_none());
    assert!(rumomail_learn::feedback::suppresses(
        &rumomail_learn::feedback::preferences(stack.learn.as_ref()),
        SuggestionKind::AutoArchive,
        Some(account),
        "noreply@waymo.com",
    ));

    // Undo, by keyboard.
    select(&settings, RowId::LearnNoteUndo, cx);
    keys(cx, "enter");
    assert!(row(&settings, &RowId::LearnAccept(waymo.id.clone()), cx).is_some());
    assert!(rumomail_learn::feedback::preferences(stack.learn.as_ref()).is_empty());
}

/// Settings › Learning manages the rules: "Tell RumoMail a new rule" (not
/// about a suggestion), each rule with where it came from and how often
/// it fired, Remove (twice), resume a paused one, "Also save as a Gmail
/// filter", and the "don't suggest" list with Remove.
#[gpui::test]
fn the_learning_page_manages_rules_and_what_not_to_suggest(cx: &mut TestAppContext) {
    use rumomail_app::integration::learning::LearningStack;

    let provider = DemoProvider::with_size(30);
    install(&provider, cx, |_| {});
    let dir = tempfile::tempdir().unwrap();
    let shared = Arc::new(parking_lot::RwLock::new(AppConfig {
        paths: rumomail_core::config::Paths::at(dir.path()),
        ..AppConfig::default()
    }));
    let stack = Arc::new(LearningStack::new(
        Arc::new(rumomail_learn::memstore::MemoryLearningStore::new()),
        provider.store(),
        provider.service(),
        None,
        shared,
        None,
        Arc::new(|| false),
    ));
    cx.update(|cx| {
        rumomail_app::ui::learn::install(
            rumomail_app::ui::learn::LearnDeps {
                stack: stack.clone(),
                notify: Arc::new(|_| false),
                clock: Arc::new(rumomail_core::Timestamp::now),
                launch_delay: std::time::Duration::from_secs(3600),
            },
            cx,
        );
    });
    cx.run_until_parked();
    let slot: Rc<RefCell<Option<Entity<Settings>>>> = Rc::default();
    hang_guard::arm();
    let (_host, cx) = cx.add_window_view({
        let slot = slot.clone();
        move |window, cx| {
            let settings = cx.new(|cx| Settings::on_page(Page::Learning, window, cx));
            *slot.borrow_mut() = Some(settings.clone());
            Host(settings.into())
        }
    });
    let settings = slot.borrow_mut().take().unwrap();
    cx.update(|window, cx| window.focus(&settings.focus_handle(cx), cx));
    cx.run_until_parked();

    // A new rule in the user's own words, by keyboard.
    let tell = row(&settings, &RowId::LearnTellFree, cx).expect("always there");
    assert_eq!(tell.label, "Tell RumoMail a new rule");
    select(&settings, RowId::LearnTellFree, cx);
    keys(cx, "enter");
    type_text(cx, "always archive mail from deals@shop.example");
    keys(cx, "enter");
    let rules = stack.learn.list_rules().unwrap();
    assert_eq!(rules.len(), 1);
    let id = rules[0].id;
    let rule_row = |cx: &mut VisualTestContext| {
        settings.read_with(cx, |s, cx| {
            s.rows(cx)
                .into_iter()
                .find(|r| r.label == "Archiving mail from deals@shop.example as it arrives")
        })
    };
    let title = rule_row(cx).expect("listed");
    assert!(
        !title.is_selectable(),
        "the rule's line is text, not a button"
    );
    assert!(matches!(&title.control, Control::Info(v) if v.is_empty()));
    let help = title.help.clone().unwrap_or_default();
    assert!(
        help.starts_with("You asked: “always archive mail from deals@shop.example”."),
        "{help}"
    );
    assert!(help.contains("Hasn't fired yet"), "{help}");
    let remove = row(&settings, &RowId::LearnRuleDelete(id), cx).expect("under it");
    assert_eq!(remove.label, "Remove");
    assert_eq!(remove.indent, 1);
    assert!(matches!(remove.control, Control::Button { danger: true }));
    // The outcome is under the field, with Undo.
    let shown = settings.read_with(cx, |s, cx| {
        s.rows(cx).into_iter().any(|r| {
            r.label
                .starts_with("Done: archiving mail from deals@shop.example")
        })
    });
    assert!(shown);
    assert!(row(&settings, &RowId::LearnNoteUndo, cx).is_some());

    // "Also save as a Gmail filter": there, usable on a Gmail account.
    let gmail = row(&settings, &RowId::LearnRuleGmail(id), cx).expect("offered");
    assert_eq!(gmail.label, "Also save as a Gmail filter");
    let caps = provider
        .service()
        .account_capabilities(rules[0].account)
        .unwrap();
    assert_eq!(gmail.disabled, !caps.server_filters);

    // Paused (the user kept undoing it): said so, and it can run again.
    rumomail_learn::stats::set_paused(stack.learn.as_ref(), id, true).unwrap();
    stack.reload_rules();
    let hub = cx.update(|_, cx| rumomail_app::ui::learn::hub(cx)).unwrap();
    hub.update(cx, |h, cx| h.refresh(cx));
    cx.run_until_parked();
    let title = rule_row(cx).expect("still listed");
    assert!(matches!(&title.control, Control::Info(v) if v == "Paused"));
    let help = title.help.unwrap_or_default();
    assert!(
        help.contains("Paused because you kept undoing it."),
        "{help}"
    );
    select(&settings, RowId::LearnRuleResume(id), cx);
    keys(cx, "enter");
    assert!(!rumomail_learn::stats::is_paused(stack.learn.as_ref(), id));
    assert!(row(&settings, &RowId::LearnRuleResume(id), cx).is_none());

    // "Don't suggest": listed, and removable.
    select(&settings, RowId::LearnTellFree, cx);
    keys(cx, "enter");
    type_text(cx, "never suggest anything about substack.com");
    keys(cx, "enter");
    let prefs = rumomail_learn::feedback::preferences(stack.learn.as_ref());
    assert_eq!(prefs.len(), 1, "{prefs:?}");
    let pref = RowId::LearnPrefRemove(prefs[0].suggestion.clone());
    let pref_row = row(&settings, &pref, cx).expect("listed");
    assert_eq!(
        pref_row.label,
        "Don't suggest anything about anyone at substack.com"
    );
    select(&settings, pref, cx);
    keys(cx, "enter");
    assert!(rumomail_learn::feedback::preferences(stack.learn.as_ref()).is_empty());
    let user = stack.memory.read(rumomail_learn::memory::USER_MD);
    assert!(!user.contains("substack.com"), "{user}");

    // Remove, twice (no dialog).
    select(&settings, RowId::LearnRuleDelete(id), cx);
    keys(cx, "enter");
    assert_eq!(
        row(&settings, &RowId::LearnRuleDelete(id), cx)
            .unwrap()
            .label,
        "Press again to remove this rule"
    );
    keys(cx, "enter");
    assert!(stack.learn.list_rules().unwrap().is_empty());
    assert!(row(&settings, &RowId::LearnRuleDelete(id), cx).is_none());
    assert!(rule_row(cx).is_none());
}

#[gpui::test]
fn an_account_gets_addresses_to_send_as(cx: &mut TestAppContext) {
    let (settings, provider, cx) = open_settings(Page::Accounts, cx);
    let account = first_account(&provider);
    keys(cx, "right");
    // Its own address is listed, as the default.
    let own = RowId::Identity(account.id, account.email.clone());
    assert!(row(&settings, &own, cx).is_some());

    // Add one: "Name <address>".
    select(&settings, RowId::IdentityAdd(account.id), cx);
    keys(cx, "enter");
    type_text(cx, "Ada (Sales) <Sales@Demo.example>");
    keys(cx, "enter");
    let added = |provider: &DemoProvider| {
        provider
            .list_identities(AccountScope::One(account.id))
            .unwrap()
            .into_iter()
            .find(|i| i.email == "sales@demo.example")
    };
    let sales = added(&provider).expect("the address was added");
    assert_eq!(sales.name, "Ada (Sales)");
    assert!(!sales.is_default);
    let key = RowId::Identity(account.id, sales.email.clone());
    let Control::Disclosure { detail, open, .. } = row(&settings, &key, cx).unwrap().control else {
        panic!("an address is a disclosure");
    };
    assert!(open, "a new address opens to be edited");
    assert!(detail.contains("added here"), "{detail}");

    // Edit it.
    select(
        &settings,
        RowId::IdentityReplyTo(account.id, sales.email.clone()),
        cx,
    );
    keys(cx, "enter");
    type_text(cx, "team@demo.example");
    keys(cx, "enter");
    assert_eq!(
        added(&provider).unwrap().reply_to.as_deref(),
        Some("team@demo.example")
    );
    select(
        &settings,
        RowId::IdentityName(account.id, sales.email.clone()),
        cx,
    );
    keys(cx, "enter cmd-a");
    type_text(cx, "Sales desk");
    keys(cx, "enter");
    assert_eq!(added(&provider).unwrap().name, "Sales desk");

    // Make it the default for new mail.
    select(
        &settings,
        RowId::IdentityDefault(account.id, sales.email.clone()),
        cx,
    );
    keys(cx, "enter");
    assert!(added(&provider).unwrap().is_default);
    assert!(
        row(
            &settings,
            &RowId::IdentityDefault(account.id, sales.email.clone()),
            cx
        )
        .is_none(),
        "the default needs no \"Use for new mail\""
    );
    let mine = provider
        .list_identities(AccountScope::One(account.id))
        .unwrap();
    assert_eq!(mine.iter().filter(|i| i.is_default).count(), 1);

    // Remove it: asks twice; the account's own address is the default again.
    select(
        &settings,
        RowId::IdentityRemove(account.id, sales.email.clone()),
        cx,
    );
    keys(cx, "enter");
    assert!(added(&provider).is_some());
    assert!(current(&settings, cx).label.starts_with("Press again"));
    keys(cx, "enter");
    assert!(added(&provider).is_none());
    assert!(row(&settings, &key, cx).is_none());
    let left = provider
        .list_identities(AccountScope::One(account.id))
        .unwrap();
    assert_eq!(left.len(), 1);
    assert!(left[0].is_default && left[0].email == account.email);
    // The account's own address cannot be removed.
    select(&settings, own.clone(), cx);
    keys(cx, "right");
    assert!(
        row(
            &settings,
            &RowId::IdentityRemove(account.id, account.email.clone()),
            cx
        )
        .is_none()
    );

    // Not an address: nothing is added and it says so.
    select(&settings, RowId::IdentityAdd(account.id), cx);
    keys(cx, "enter");
    type_text(cx, "not an address");
    keys(cx, "enter");
    assert_eq!(
        provider
            .list_identities(AccountScope::One(account.id))
            .unwrap()
            .len(),
        1
    );
}

#[gpui::test]
fn colour_theme_picker_steps_through_default_and_custom_themes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let themes_dir = dir.path().join("themes");
    std::fs::create_dir_all(&themes_dir).unwrap();
    std::fs::write(
        themes_dir.join("sunset.toml"),
        r##"
name = "Sunset"
description = "Warm dusk custom theme"
appearance = "dark"
background = "#1b141a"
accent = "#f2845c"
"##,
    )
    .unwrap();

    let provider = DemoProvider::with_size(20);
    let data_dir = dir.path().to_path_buf();
    install(&provider, cx, move |config| {
        config.paths = rumomail_core::config::Paths::at(data_dir);
    });
    let slot: Rc<RefCell<Option<Entity<Settings>>>> = Rc::default();
    hang_guard::arm();
    let (_host, cx) = cx.add_window_view({
        let slot = slot.clone();
        move |window, cx| {
            let settings = cx.new(|cx| Settings::on_page(Page::General, window, cx));
            *slot.borrow_mut() = Some(settings.clone());
            Host(settings.into())
        }
    });
    let settings = slot.borrow_mut().take().unwrap();
    cx.update(|window, cx| window.focus(&settings.focus_handle(cx), cx));
    cx.run_until_parked();

    select(&settings, RowId::ColorTheme, cx);
    assert_eq!(cx.update(|_, cx| Theme::get(cx).id.to_string()), "default");

    // Step through Paper, Nord, Forest, Rosé Pine, and the custom Sunset theme.
    let expected = ["paper", "nord", "forest", "rose-pine", "sunset"];
    for id in expected {
        keys(cx, "right");
        assert_eq!(cx.update(|_, cx| Theme::get(cx).id.to_string()), id);
        assert_eq!(config(cx).ui.theme_name.as_deref(), Some(id));
    }

    // Enter wraps back to Default.
    keys(cx, "enter");
    assert_eq!(cx.update(|_, cx| Theme::get(cx).id.to_string()), "default");
}

#[gpui::test]
fn custom_theme_builder_creates_edits_saves_and_deletes_and_fonts_change(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let provider = DemoProvider::with_size(20);
    let data_dir = dir.path().to_path_buf();
    install(&provider, cx, move |config| {
        config.paths = rumomail_core::config::Paths::at(data_dir);
    });
    let slot: Rc<RefCell<Option<Entity<Settings>>>> = Rc::default();
    hang_guard::arm();
    let (_host, cx) = cx.add_window_view({
        let slot = slot.clone();
        move |window, cx| {
            let settings = cx.new(|cx| Settings::on_page(Page::General, window, cx));
            *slot.borrow_mut() = Some(settings.clone());
            Host(settings.into())
        }
    });
    let settings = slot.borrow_mut().take().unwrap();
    cx.update(|window, cx| window.focus(&settings.focus_handle(cx), cx));
    cx.run_until_parked();

    // 1. Create a custom theme in-app with live preview and save it to disk.
    select(&settings, RowId::CreateCustomTheme, cx);
    keys(cx, "enter");
    assert_eq!(current(&settings, cx).id, RowId::DraftThemeName);

    // Rename it to "Espresso".
    keys(cx, "enter cmd-a");
    type_text(cx, "Espresso");
    keys(cx, "enter");

    // Pick a terracotta accent swatch & warm dark background swatch (live preview).
    select(&settings, RowId::DraftThemeAccentSwatch, cx);
    keys(cx, "right");
    select(&settings, RowId::DraftThemeBgSwatch, cx);
    keys(cx, "right");

    // Save the theme: creates `<data_dir>/themes/espresso.toml` and activates it.
    select(&settings, RowId::DraftThemeSave, cx);
    keys(cx, "enter");
    assert!(dir.path().join("themes/espresso.toml").is_file());
    assert_eq!(cx.update(|_, cx| Theme::get(cx).id.to_string()), "espresso");
    assert_eq!(
        cx.update(|_, cx| Theme::get(cx).name.to_string()),
        "Espresso"
    );
    assert_eq!(config(cx).ui.theme_name.as_deref(), Some("espresso"));

    // 2. Change global UI font, monospace font, and reading text size.
    select(&settings, RowId::FontUi, cx);
    keys(cx, "enter"); // opens FontPicker
    type_text(cx, "Georgia");
    keys(cx, "enter");
    assert_eq!(
        cx.update(|_, cx| Theme::get(cx).font_ui.as_ref().to_owned()),
        "Georgia"
    );
    assert_eq!(config(cx).ui.font_ui.as_deref(), Some("Georgia"));

    select(&settings, RowId::FontMono, cx);
    keys(cx, "enter");
    type_text(cx, "JetBrains Mono");
    keys(cx, "enter");
    assert_eq!(
        cx.update(|_, cx| Theme::get(cx).font_mono.as_ref().to_owned()),
        "JetBrains Mono"
    );
    assert_eq!(config(cx).ui.font_mono.as_deref(), Some("JetBrains Mono"));

    select(&settings, RowId::FontSize, cx);
    keys(cx, "right");
    assert_eq!(cx.update(|_, cx| Theme::get(cx).body_font_size), px(16.));
    assert_eq!(config(cx).ui.font_size, 16);

    // Font overrides survive switching colour themes and modes.
    select(&settings, RowId::ColorTheme, cx);
    keys(cx, "left");
    assert_eq!(
        cx.update(|_, cx| Theme::get(cx).font_ui.as_ref().to_owned()),
        "Georgia"
    );
    assert_eq!(
        cx.update(|_, cx| Theme::get(cx).font_mono.as_ref().to_owned()),
        "JetBrains Mono"
    );

    // 3. Switch back to the custom theme and delete it (two-press confirm).
    keys(cx, "right");
    assert_eq!(cx.update(|_, cx| Theme::get(cx).id.to_string()), "espresso");
    select(&settings, RowId::DeleteCustomTheme, cx);
    keys(cx, "enter"); // first press asks confirmation
    assert!(dir.path().join("themes/espresso.toml").is_file());
    keys(cx, "enter"); // second press deletes it and returns to Default
    assert!(!dir.path().join("themes/espresso.toml").exists());
    assert_eq!(cx.update(|_, cx| Theme::get(cx).id.to_string()), "default");
}

// ---------------------------------------------------------------------------
// The rumomail.com account
// ---------------------------------------------------------------------------

fn install_account(account: cloud::Scripted, cx: &mut VisualTestContext) -> Arc<cloud::Scripted> {
    let account = Arc::new(account);
    let (_settings, requests) = cloud::UiSettings::new();
    cx.update(|_, cx| cloud::install(account.clone(), requests, cx));
    cx.run_until_parked();
    account
}

fn spoken(settings: &Entity<Settings>, cx: &mut VisualTestContext) -> String {
    settings.read_with(cx, |settings, cx| {
        let rows = settings.rows(cx);
        let rows: Vec<String> = rows.iter().map(Row::spoken).collect();
        rows.join("\n")
    })
}

#[gpui::test]
fn signing_in_and_out_of_the_account(cx: &mut TestAppContext) {
    let (settings, provider, cx) = open_settings(Page::Sync, cx);
    let account = install_account(cloud::Scripted::default(), cx);
    assert!(spoken(&settings, cx).contains("optional"));
    select(&settings, RowId::SyncSignIn, cx);
    keys(cx, "enter");
    cx.run_until_parked();
    let text = spoken(&settings, cx);
    assert!(
        text.contains("Signed in as, alex.morgan@example.com"),
        "{text}"
    );
    assert!(text.contains("Synced just now"), "{text}");

    account.set_status(Status {
        problem: Some("This computer has been signed out.".into()),
        sign_in_again: true,
        ..account_status(cx)
    });
    cx.run_until_parked();
    assert!(row(&settings, &RowId::SyncNow, cx).is_none());
    assert_eq!(
        row(&settings, &RowId::SyncSignIn, cx).unwrap().label,
        "Sign in again…"
    );

    // Removing a mail account says where.
    let first = first_account(&provider);
    settings.update(cx, |settings, cx| settings.show_page(Page::Accounts, cx));
    select(&settings, RowId::Account(first.id), cx);
    keys(cx, "enter");
    select(&settings, RowId::AccountRemove(first.id), cx);
    keys(cx, "enter");
    let remove = row(&settings, &RowId::AccountRemove(first.id), cx).unwrap();
    assert!(
        remove.label.contains("on your other computers"),
        "{remove:?}"
    );

    settings.update(cx, |settings, cx| settings.show_page(Page::Sync, cx));
    select(&settings, RowId::SyncSignOut, cx);
    keys(cx, "enter");
    assert!(account_status(cx).email.is_some(), "asks first");
    keys(cx, "enter");
    cx.run_until_parked();
    assert_eq!(account_status(cx), Status::default());
    assert!(row(&settings, &RowId::SyncSignIn, cx).is_some());
}

fn account_status(cx: &mut VisualTestContext) -> Status {
    cx.update(|_, cx| cloud::status(cx))
}

#[gpui::test]
fn settings_from_another_computer_show_at_once(cx: &mut TestAppContext) {
    let (_settings, _provider, cx) = open_settings(Page::General, cx);
    let before = cx.update(|_, cx| cloud::read_settings(cx)).unwrap();
    let mut other = before.clone();
    let ui = other.get_mut("ui").unwrap();
    ui["theme"] = "light".into();
    ui["theme_name"] = "nord".into();
    ui["font_size"] = 17.into();
    other.get_mut(PREFERENCES).unwrap()["density"] = "compact".into();
    other.get_mut("otp").unwrap()["post_action"] = "teleport".into();
    let taken = cx
        .update(|_, cx| cloud::write_settings(&other, &before, cx))
        .unwrap();
    assert!(!taken.contains_key("otp"), "only a newer version knows it");
    assert_eq!(taken["ui"], other["ui"]);
    assert_eq!(taken[PREFERENCES], other[PREFERENCES]);
    cx.update(|_, cx| {
        let theme = Theme::get(cx);
        assert_eq!(theme.mode, ThemeMode::Light);
        assert_eq!(theme.id.as_ref(), "nord");
        assert_eq!(prefs::density(cx), Density::Compact);
        // A theme that is not here is not replaced in everybody's settings.
        let mut ui = other["ui"].clone();
        ui["theme_name"] = "midnight".into();
        let new = [("ui".to_owned(), ui.clone())].into_iter().collect();
        let was = cloud::read_settings(cx).unwrap();
        assert_eq!(cloud::write_settings(&new, &was, cx).unwrap()["ui"], ui);
        assert_eq!(cloud::read_settings(cx).unwrap()["ui"], ui);
        // Changing the theme here is an edit like any other.
        rumomail_app::ui::settings::set_theme_mode(ThemeMode::Dark, cx);
        assert_eq!(cloud::read_settings(cx).unwrap()["ui"]["theme"], "dark");
        // One made since the sync read the settings stays.
        assert!(cloud::write_settings(&new, &was, cx).unwrap().is_empty());
        assert_eq!(cloud::read_settings(cx).unwrap()["ui"]["theme"], "dark");
    });
}

#[gpui::test]
fn the_sync_hears_of_settings_only_once_they_are_saved(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    // Nothing can be saved in a folder that is a file.
    let data_dir = dir.path().join("data");
    std::fs::write(&data_dir, "").unwrap();
    let (_shell, _provider, cx) = open_shell_with(DemoProvider::with_size(5), cx, |config| {
        config.demo = false;
        config.paths.data_dir = data_dir.clone();
    });
    let (settings, requests) = cloud::UiSettings::new();
    cx.update(|_, cx| cloud::install(Arc::new(cloud::Scripted::default()), requests, cx));
    let settings = Arc::new(settings);
    let was = cx.update(|_, cx| cloud::read_settings(cx)).unwrap();
    let mut new = was.clone();
    new.get_mut("ui").unwrap()["font_size"] = 17.into();

    // The sync asks from a thread of its own.
    let write = {
        let (settings, new) = (settings.clone(), new.clone());
        std::thread::spawn(move || settings.write(&new, &was))
    };
    assert!(answer(write, cx).is_err(), "it was not saved");
    let read = {
        let settings = settings.clone();
        std::thread::spawn(move || settings.read())
    };
    assert!(answer(read, cx).is_err(), "it is still not saved");

    // Once it can be, asking again saves it.
    std::fs::remove_file(&data_dir).unwrap();
    let read = std::thread::spawn(move || settings.read());
    assert_eq!(answer(read, cx).unwrap()["ui"], new["ui"]);
    let text = std::fs::read_to_string(data_dir.join("config.toml")).unwrap();
    assert!(text.contains("font_size = 17"), "{text}");
}

/// What `asking` hears from the UI thread, which runs meanwhile.
fn answer<T>(asking: std::thread::JoinHandle<T>, cx: &mut VisualTestContext) -> T {
    while !asking.is_finished() {
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    asking.join().unwrap()
}

#[gpui::test]
fn the_introduction_offers_the_account(cx: &mut TestAppContext) {
    let (screen, cx) = open_onboarding(Scripted::default(), cx);
    let account = install_account(cloud::Scripted::default(), cx);
    keys(cx, "s");
    cx.run_until_parked();
    assert_eq!(account_status(cx), Status::default(), "only on its page");
    keys(cx, "right right right");
    assert_eq!(step(&screen, cx), Step::Connect);
    keys(cx, "s");
    cx.run_until_parked();
    assert!(account_status(cx).email.is_some());
    account.deliver(&["ada@example.com"]);
    cx.run_until_parked();
}

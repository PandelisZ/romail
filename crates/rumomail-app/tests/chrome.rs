//! Settings & chrome, round 3: adding an account with an app password,
//! capability-aware settings, Gmail filters and the vacation responder,
//! how much mail to keep, the shortcut editor, the Outbox and Contacts.
//!
//! No test here talks to Google or to any network. The add-account and
//! rules tests run on the real SQLite store (in memory) with a scripted
//! `MailService` ([`Fake`]) standing in for the IMAP/SMTP connection test
//! and the Gmail settings API; the Outbox and Contacts tests run on the
//! demo provider.

mod hang_guard;
use gpui::{
    Action as _, AnyView, Context, DismissEvent, Entity, EventEmitter, Focusable, Render,
    TestAppContext, VisualTestContext, Window, div, prelude::*,
};
use parking_lot::Mutex;
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::demo::{DemoAi, DemoProvider};
use rumomail_app::keymap;
use rumomail_app::state::{AppState, Services};
use rumomail_app::ui::accounts::{self, AddAccountFlow, FlowState};
use rumomail_app::ui::settings::rows::{Control, Row, RowId};
use rumomail_app::ui::settings::{Page, Settings};
use rumomail_app::ui::shell::{OverlayKind, Shell};
use rumomail_app::ui::thread_list::views::{AuxKind, MailViews};
use rumomail_core::account::{
    Capabilities, Connection, ConnectionErrorKind, ConnectionFailure, ConnectionReport,
    ConnectionRequest, ConnectionStage, MailProvider, ServerSettings,
};
use rumomail_core::backend::LabelSpec;
use rumomail_core::cancel::CancelToken;
use rumomail_core::config::AppConfig;
use rumomail_core::event::EventBus;
use rumomail_core::filters::{Filter, FilterSpec, RemoteFilter, VacationSettings};
use rumomail_core::ids::{FilterId, MutationId};
use rumomail_core::mutation::{ActionReceipt, MailAction};
use rumomail_core::query::{AccountScope, PageRequest, ThreadPage};
use rumomail_core::service::{AuthFlow, BlockOutcome, ConnectionOutcome, MailService, SendReceipt};
use rumomail_core::store::MailStore;
use rumomail_core::syncpolicy::{BackfillPolicy, backfill_policy_key};
use rumomail_core::{
    Account, AccountId, ComposeMode, Draft, DraftId, Error, Label, LabelId, MessageBody, MessageId,
    NewAccount, RenderedBody, Result, ServiceEvent, SyncStatus, ThreadDetail, ThreadKey, Timestamp,
};
use rumomail_store::SqliteStore;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// A scripted service on the real store
// ---------------------------------------------------------------------------

/// What the next connection test answers.
#[derive(Clone)]
enum Script {
    Pass,
    Fail(ConnectionStage, ConnectionErrorKind, &'static str),
}

/// One connection attempt as the service saw it.
#[derive(Clone, Debug)]
struct Attempt {
    update: Option<AccountId>,
    email: String,
    /// The secret as it would go to the server (tests only).
    password: Option<String>,
    settings: ServerSettings,
}

#[derive(Default)]
struct Calls {
    attempts: Vec<Attempt>,
    reauthorized: Vec<AccountId>,
    backfill: Vec<(AccountId, BackfillPolicy)>,
    paused: Vec<(AccountId, bool)>,
    refreshed: Vec<AccountId>,
    next_filter: u32,
}

struct Fake {
    store: Arc<SqliteStore>,
    bus: EventBus<ServiceEvent>,
    script: Mutex<Script>,
    capabilities: Mutex<HashMap<AccountId, Capabilities>>,
    calls: Mutex<Calls>,
}

impl Fake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            store: Arc::new(SqliteStore::open_in_memory().unwrap()),
            bus: EventBus::new(),
            script: Mutex::new(Script::Pass),
            capabilities: Mutex::default(),
            calls: Mutex::default(),
        })
    }

    fn script(&self, script: Script) {
        *self.script.lock() = script;
    }

    fn attempts(&self) -> Vec<Attempt> {
        self.calls.lock().attempts.clone()
    }

    fn add_api_account(&self, email: &str) -> Account {
        self.store
            .insert_account(&NewAccount {
                email: email.into(),
                display_name: String::new(),
                connection: Connection::GmailApi,
            })
            .unwrap()
    }

    fn add_imap_account(&self, email: &str) -> Account {
        self.store
            .insert_account(&NewAccount {
                email: email.into(),
                display_name: String::new(),
                connection: Connection::ImapSmtp {
                    settings: ServerSettings::gmail(email),
                },
            })
            .unwrap()
    }

    fn filters(&self, account: AccountId) -> Vec<Filter> {
        self.store.list_filters(account).unwrap()
    }

    fn put_filters(&self, account: AccountId, filters: Vec<RemoteFilter>) {
        self.store.replace_filters(account, &filters).unwrap();
        self.bus.publish(ServiceEvent::MailSettingsChanged {
            account_id: account,
        });
    }

    fn attempt(
        &self,
        update: Option<AccountId>,
        test_id: u64,
        request: &ConnectionRequest,
    ) -> Result<ConnectionOutcome> {
        self.calls.lock().attempts.push(Attempt {
            update,
            email: request.email.clone(),
            password: request.password.as_ref().map(|p| p.expose().to_owned()),
            settings: request.settings.clone(),
        });
        let script = self.script.lock().clone();
        let stop_at = match &script {
            Script::Pass => None,
            Script::Fail(stage, ..) => Some(*stage),
        };
        let mut passed = Vec::new();
        for stage in ConnectionStage::ALL {
            if stop_at == Some(stage) {
                break;
            }
            passed.push(stage);
            self.bus
                .publish(ServiceEvent::ConnectionTestProgress { test_id, stage });
        }
        if let Script::Fail(stage, kind, detail) = script {
            return Ok(ConnectionOutcome {
                report: ConnectionReport::failed(
                    passed,
                    ConnectionFailure::new(stage, kind, detail),
                ),
                account: None,
            });
        }
        let connection = Connection::ImapSmtp {
            settings: request.settings.clone(),
        };
        let account = match update {
            Some(id) => {
                let mut account = self
                    .store
                    .list_accounts()?
                    .into_iter()
                    .find(|a| a.id == id)
                    .ok_or_else(|| Error::NotFound("account".into()))?;
                account.connection = connection;
                account.authenticated = true;
                self.store.update_account(&account)?;
                account
            }
            None => self.store.insert_account(&NewAccount {
                email: request.email.clone(),
                display_name: request.display_name.clone(),
                connection,
            })?,
        };
        self.bus.publish(ServiceEvent::AccountsChanged);
        Ok(ConnectionOutcome {
            report: ConnectionReport {
                passed,
                failure: None,
                server: None,
            },
            account: Some(account),
        })
    }
}

fn nope<T>(what: &str) -> Result<T> {
    Err(Error::unimplemented(what))
}

impl MailService for Fake {
    fn subscribe(&self) -> rumomail_core::async_channel::Receiver<ServiceEvent> {
        self.bus.subscribe()
    }
    fn store(&self) -> Arc<dyn MailStore> {
        self.store.clone()
    }
    fn start(&self) -> Result<()> {
        Ok(())
    }
    fn shutdown(&self) {}
    fn begin_add_account(&self) -> Result<AuthFlow> {
        Ok(AuthFlow {
            flow_id: 41,
            authorize_url: "https://accounts.google.com/o/oauth2/v2/auth?state=41".into(),
        })
    }
    fn cancel_add_account(&self, _flow_id: u64) {}
    fn connect_account(
        &self,
        test_id: u64,
        request: &ConnectionRequest,
        _cancel: &CancelToken,
    ) -> Result<ConnectionOutcome> {
        self.attempt(None, test_id, request)
    }
    fn update_connection(
        &self,
        account: AccountId,
        test_id: u64,
        request: &ConnectionRequest,
        _cancel: &CancelToken,
    ) -> Result<ConnectionOutcome> {
        self.attempt(Some(account), test_id, request)
    }
    fn account_capabilities(&self, account: AccountId) -> Result<Capabilities> {
        if let Some(scripted) = self.capabilities.lock().get(&account) {
            return Ok(*scripted);
        }
        let found = self
            .store
            .list_accounts()?
            .into_iter()
            .find(|a| a.id == account)
            .ok_or_else(|| Error::NotFound("account".into()))?;
        Ok(Capabilities::of(&found.connection))
    }
    fn begin_reauthorize(&self, account: AccountId) -> Result<AuthFlow> {
        self.calls.lock().reauthorized.push(account);
        Ok(AuthFlow {
            flow_id: 77,
            authorize_url: "https://accounts.google.com/o/oauth2/v2/auth?state=77".into(),
        })
    }
    fn set_backfill_policy(&self, account: AccountId, policy: BackfillPolicy) -> Result<()> {
        self.calls.lock().backfill.push((account, policy));
        self.store.set_setting(
            &backfill_policy_key(account),
            &serde_json::to_string(&policy).unwrap(),
        )
    }
    fn set_backfill_paused(&self, account: AccountId, paused: bool) -> Result<()> {
        self.calls.lock().paused.push((account, paused));
        Ok(())
    }
    fn remove_account(&self, account: AccountId) -> Result<()> {
        self.store.delete_account(account)?;
        self.bus.publish(ServiceEvent::AccountsChanged);
        Ok(())
    }
    fn update_account(&self, account: &Account) -> Result<()> {
        self.store.update_account(account)?;
        self.bus.publish(ServiceEvent::AccountsChanged);
        Ok(())
    }
    fn sync_now(&self, _account: Option<AccountId>) {}
    fn sync_status(&self, _account: AccountId) -> SyncStatus {
        SyncStatus::default()
    }
    fn load_thread(&self, _key: &ThreadKey) -> Result<ThreadDetail> {
        nope("load_thread")
    }
    fn render_body(&self, _body: &MessageBody) -> RenderedBody {
        RenderedBody::default()
    }
    fn fetch_attachment(
        &self,
        _account: AccountId,
        _message: &MessageId,
        _part_id: &str,
        _cancel: &CancelToken,
    ) -> Result<PathBuf> {
        nope("fetch_attachment")
    }
    fn search_remote(
        &self,
        _account: AccountId,
        _query: &str,
        _page: &PageRequest,
        _page_token: Option<&str>,
    ) -> Result<(ThreadPage, Option<String>)> {
        nope("search_remote")
    }
    fn apply(&self, _action: &MailAction) -> Result<ActionReceipt> {
        nope("apply")
    }
    fn undo(&self, _receipt: &ActionReceipt) -> Result<()> {
        nope("undo")
    }
    fn cancel_mutation(&self, _id: MutationId) -> Result<bool> {
        Ok(false)
    }
    fn block_sender(&self, account: AccountId, email: &str) -> Result<BlockOutcome> {
        let sender = rumomail_core::filters::BlockedSender::new(account, email, Timestamp::now())?;
        self.store.block_sender(&sender)?;
        self.bus.publish(ServiceEvent::MailSettingsChanged {
            account_id: account,
        });
        Ok(BlockOutcome {
            sender,
            server_filter: false,
        })
    }
    fn unblock_sender(&self, account: AccountId, email: &str) -> Result<bool> {
        let removed = self.store.unblock_sender(account, email)?.is_some();
        self.bus.publish(ServiceEvent::MailSettingsChanged {
            account_id: account,
        });
        Ok(removed)
    }
    fn refresh_mail_settings(&self, account: AccountId) -> Result<()> {
        self.calls.lock().refreshed.push(account);
        Ok(())
    }
    fn create_filter(&self, account: AccountId, spec: &FilterSpec) -> Result<Filter> {
        spec.validate()?;
        let id = {
            let mut calls = self.calls.lock();
            calls.next_filter += 1;
            FilterId::new(format!("filter-{}", calls.next_filter))
        };
        let mut all: Vec<RemoteFilter> = self
            .filters(account)
            .into_iter()
            .map(|f| RemoteFilter {
                id: f.id,
                spec: f.spec,
            })
            .collect();
        all.push(RemoteFilter {
            id: id.clone(),
            spec: spec.clone(),
        });
        self.put_filters(account, all);
        Ok(Filter {
            account_id: account,
            id,
            spec: spec.clone(),
        })
    }
    fn delete_filter(&self, account: AccountId, id: &FilterId) -> Result<()> {
        let kept: Vec<RemoteFilter> = self
            .filters(account)
            .into_iter()
            .filter(|f| &f.id != id)
            .map(|f| RemoteFilter {
                id: f.id,
                spec: f.spec,
            })
            .collect();
        self.put_filters(account, kept);
        Ok(())
    }
    fn set_vacation(&self, account: AccountId, settings: &VacationSettings) -> Result<()> {
        settings.validate()?;
        self.store.put_vacation(account, settings)?;
        self.bus.publish(ServiceEvent::MailSettingsChanged {
            account_id: account,
        });
        Ok(())
    }
    fn create_label(&self, _account: AccountId, _spec: &LabelSpec) -> Result<Label> {
        nope("create_label")
    }
    fn update_label(&self, _account: AccountId, _id: &LabelId, _spec: &LabelSpec) -> Result<Label> {
        nope("update_label")
    }
    fn delete_label(&self, _account: AccountId, _id: &LabelId) -> Result<()> {
        nope("delete_label")
    }
    fn new_draft(&self, _account: AccountId) -> Result<Draft> {
        nope("new_draft")
    }
    fn new_reply(
        &self,
        _thread: &ThreadKey,
        _message: &MessageId,
        _mode: ComposeMode,
    ) -> Result<Draft> {
        nope("new_reply")
    }
    fn save_draft(&self, _draft: &Draft) -> Result<()> {
        nope("save_draft")
    }
    fn discard_draft(&self, _account: AccountId, _id: &DraftId) -> Result<()> {
        nope("discard_draft")
    }
    fn send_draft(&self, _draft: &Draft) -> Result<SendReceipt> {
        nope("send_draft")
    }
    fn undo_send(&self, _receipt: &SendReceipt) -> Result<bool> {
        nope("undo_send")
    }
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// Stands in for the shell: a window root with the application key context,
/// showing one overlay view and noting when it asks to be closed.
struct Host {
    view: AnyView,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context(keymap::context::ROOT)
            .size_full()
            .child(self.view.clone())
    }
}

fn install_services(services: Services, cx: &mut TestAppContext) {
    cx.update(|cx| {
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

fn install_fake(fake: &Arc<Fake>, cx: &mut TestAppContext, tweak: impl FnOnce(&mut AppConfig)) {
    let mut config = AppConfig {
        demo: false,
        ..AppConfig::default()
    };
    // Nothing is written outside the test's own directory.
    config.paths.data_dir = std::env::temp_dir().join(format!(
        "rumomail-chrome-test-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    tweak(&mut config);
    install_services(
        Services {
            store: fake.store.clone(),
            service: fake.clone(),
            ai: Arc::new(DemoAi::instant()),
            config,
        },
        cx,
    );
}

fn install_demo(provider: &DemoProvider, cx: &mut TestAppContext) {
    install_services(Services::from_demo(provider, DemoAi::instant()), cx);
}

/// `build`'s view alone in a window with the keyboard in it. The second
/// value turns true when the view asks to be dismissed.
fn open_view<V>(
    cx: &mut TestAppContext,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V + 'static,
) -> (Entity<V>, Rc<RefCell<bool>>, &mut VisualTestContext)
where
    V: Render + Focusable + EventEmitter<DismissEvent>,
{
    let slot: Rc<RefCell<Option<Entity<V>>>> = Rc::default();
    hang_guard::arm();
    let (_host, cx) = cx.add_window_view({
        let slot = slot.clone();
        move |window, cx| {
            let view = cx.new(|cx| build(window, cx));
            *slot.borrow_mut() = Some(view.clone());
            Host { view: view.into() }
        }
    });
    let view = slot.borrow_mut().take().unwrap();
    let dismissed: Rc<RefCell<bool>> = Rc::default();
    cx.update(|window, cx| {
        let dismissed = dismissed.clone();
        cx.subscribe(&view, move |_, _: &DismissEvent, _| {
            *dismissed.borrow_mut() = true;
        })
        .detach();
        window.focus(&view.focus_handle(cx), cx);
    });
    cx.run_until_parked();
    (view, dismissed, cx)
}

fn keys(cx: &mut VisualTestContext, keystrokes: &str) {
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

fn type_text(cx: &mut VisualTestContext, text: &str) {
    cx.simulate_input(text);
    cx.run_until_parked();
}

fn state(flow: &Entity<AddAccountFlow>, cx: &mut VisualTestContext) -> FlowState {
    flow.read_with(cx, |flow, _| flow.state().clone())
}

fn config(cx: &mut VisualTestContext) -> AppConfig {
    cx.update(|_, cx| AppState::get(cx).config.clone())
}

fn rows(settings: &Entity<Settings>, cx: &mut VisualTestContext) -> Vec<Row> {
    settings.read_with(cx, |settings, cx| settings.rows(cx))
}

fn row(settings: &Entity<Settings>, id: &RowId, cx: &mut VisualTestContext) -> Option<Row> {
    rows(settings, cx).into_iter().find(|row| &row.id == id)
}

fn select(settings: &Entity<Settings>, id: RowId, cx: &mut VisualTestContext) {
    settings.update(cx, |settings, cx| settings.select(id.clone(), cx));
    cx.run_until_parked();
    let current = settings.read_with(cx, |settings, cx| settings.current_row(cx));
    assert_eq!(
        current.map(|row| row.id),
        Some(id),
        "the row exists on this page"
    );
}

fn notes(settings: &Entity<Settings>, cx: &mut VisualTestContext) -> String {
    rows(settings, cx)
        .into_iter()
        .filter(|row| matches!(row.control, Control::Note))
        .map(|row| row.label)
        .collect::<Vec<_>>()
        .join("\n")
}

const APP_PASSWORD: &str = "abcd efgh ijkl mnop";

/// Fill in the form and press enter.
fn connect(cx: &mut VisualTestContext, email: &str, password: &str) {
    type_text(cx, email);
    keys(cx, "tab");
    type_text(cx, password);
    keys(cx, "enter");
}

// ---------------------------------------------------------------------------
// Adding an account
// ---------------------------------------------------------------------------

#[gpui::test]
fn an_account_is_added_with_an_address_and_an_app_password(cx: &mut TestAppContext) {
    let fake = Fake::new();
    install_fake(&fake, cx, |_| {});
    let (flow, dismissed, cx) = open_view(cx, AddAccountFlow::new);
    // The default path: no OAuth client is asked for.
    assert_eq!(state(&flow, cx), FlowState::Form);
    assert!(!flow.read_with(cx, |flow, _| flow.is_reauth()));
    assert!(!flow.read_with(cx, |flow, _| flow.advanced_open()));
    assert!(
        flow.read_with(cx, |flow, cx| flow.password_input().read(cx).is_masked()),
        "the password is never shown"
    );

    connect(cx, "Ada@Gmail.com", APP_PASSWORD);

    let attempts = fake.attempts();
    assert_eq!(attempts.len(), 1);
    let attempt = &attempts[0];
    assert_eq!(attempt.update, None);
    assert_eq!(attempt.email, "ada@gmail.com");
    assert_eq!(
        attempt.password.as_deref(),
        Some("abcdefghijklmnop"),
        "the spaces Google shows are not part of the password"
    );
    // Gmail's servers were filled in from the address, encrypted.
    assert_eq!(attempt.settings, ServerSettings::gmail("ada@gmail.com"));
    assert_eq!(attempt.settings.imap.host, "imap.gmail.com");
    assert_eq!(attempt.settings.smtp.host, "smtp.gmail.com");

    // Every stage was ticked, and the account exists.
    assert_eq!(
        flow.read_with(cx, |flow, _| flow.passed_stages().to_vec()),
        ConnectionStage::ALL
    );
    let FlowState::Added(account) = state(&flow, cx) else {
        panic!("the account was added: {:?}", state(&flow, cx));
    };
    assert_eq!(account.email, "ada@gmail.com");
    assert!(matches!(account.connection, Connection::ImapSmtp { .. }));
    assert!(
        flow.read_with(cx, |flow, cx| flow.password_input().read(cx).is_empty()),
        "the secret does not linger in the field"
    );

    // Name it; enter saves and closes.
    type_text(cx, "Personal");
    keys(cx, "enter");
    assert!(*dismissed.borrow());
    let stored = fake.store.list_accounts().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].alias.as_deref(), Some("Personal"));
}

#[gpui::test]
fn a_refused_password_is_explained_and_can_be_corrected(cx: &mut TestAppContext) {
    let fake = Fake::new();
    install_fake(&fake, cx, |_| {});
    let (flow, _dismissed, cx) = open_view(cx, AddAccountFlow::new);
    fake.script(Script::Fail(
        ConnectionStage::ImapLogin,
        ConnectionErrorKind::WrongPassword,
        "[AUTHENTICATIONFAILED] Invalid credentials (Failure)",
    ));
    connect(cx, "ada@gmail.com", "abcd efgh ijkl mnoq");

    // Back on the form, with what failed and where.
    assert_eq!(state(&flow, cx), FlowState::Form);
    let failure = flow
        .read_with(cx, |flow, _| flow.failure().cloned())
        .expect("the failure is shown");
    assert_eq!(failure.stage, ConnectionStage::ImapLogin);
    assert_eq!(failure.kind, ConnectionErrorKind::WrongPassword);
    assert!(failure.detail.contains("AUTHENTICATIONFAILED"));
    assert_eq!(
        flow.read_with(cx, |flow, _| flow.passed_stages().to_vec()),
        [ConnectionStage::ImapConnect]
    );
    assert!(fake.store.list_accounts().unwrap().is_empty());
    // The keyboard is back in the form: retype the password and try again.
    fake.script(Script::Pass);
    flow.update_in(cx, |flow, window, cx| {
        flow.password_input().update(cx, |input, cx| {
            input.set_text(APP_PASSWORD, cx);
            input.focus(window, cx);
        });
    });
    keys(cx, "enter");
    assert!(matches!(state(&flow, cx), FlowState::Added(_)));
    assert!(flow.read_with(cx, |flow, _| flow.failure().is_none()));
    assert_eq!(fake.attempts().len(), 2);
}

/// With Advanced open in a short window, the result of the connection test
/// was painted under the footer buttons. The body now scrolls above the
/// footer and a finished test scrolls its result into view.
#[gpui::test]
fn the_result_of_a_test_is_scrolled_into_view_above_the_buttons(cx: &mut TestAppContext) {
    let fake = Fake::new();
    install_fake(&fake, cx, |_| {});
    let (flow, _dismissed, cx) = open_view(cx, AddAccountFlow::new);
    cx.simulate_resize(gpui::size(gpui::px(1280.), gpui::px(560.)));
    flow.update(cx, |flow, cx| flow.set_advanced(true, cx));
    cx.run_until_parked();
    fake.script(Script::Fail(
        ConnectionStage::ImapConnect,
        ConnectionErrorKind::Unreachable,
        "imap.gmail.comx: failed to lookup address information",
    ));
    connect(cx, "ada@gmail.com", APP_PASSWORD);
    assert!(flow.read_with(cx, |flow, _| flow.failure().is_some()));
    // Let the scroll request be applied by a frame.
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let (offset, max) = flow.read_with(cx, |flow, _| {
        let handle = flow.body_scroll();
        (handle.offset().y, handle.max_offset().y)
    });
    assert!(
        max > gpui::px(0.),
        "the form is taller than the sheet: it scrolls"
    );
    assert_eq!(-offset, max, "scrolled to the end, where the result is");
}

#[gpui::test]
fn each_way_of_failing_has_its_own_explanation(cx: &mut TestAppContext) {
    let fake = Fake::new();
    install_fake(&fake, cx, |_| {});
    let (flow, _dismissed, cx) = open_view(cx, AddAccountFlow::new);
    let cases = [
        (
            ConnectionStage::ImapLogin,
            ConnectionErrorKind::WrongPassword,
        ),
        (
            ConnectionStage::ImapLogin,
            ConnectionErrorKind::AppPasswordRequired,
        ),
        (
            ConnectionStage::ImapLogin,
            ConnectionErrorKind::ImapDisabled,
        ),
        (
            ConnectionStage::ImapLogin,
            ConnectionErrorKind::ImapDisabledByAdmin,
        ),
        (
            ConnectionStage::ImapConnect,
            ConnectionErrorKind::Unreachable,
        ),
        (
            ConnectionStage::ImapConnect,
            ConnectionErrorKind::CertificateInvalid,
        ),
        (
            ConnectionStage::SmtpLogin,
            ConnectionErrorKind::SmtpRejected,
        ),
    ];
    type_text(cx, "ada@gmail.com");
    keys(cx, "tab");
    let mut messages = Vec::new();
    for (stage, kind) in cases {
        fake.script(Script::Fail(stage, kind, "server said no"));
        flow.update(cx, |flow, cx| {
            flow.password_input()
                .update(cx, |input, cx| input.set_text(APP_PASSWORD, cx));
        });
        keys(cx, "enter");
        let failure = flow
            .read_with(cx, |flow, _| flow.failure().cloned())
            .unwrap_or_else(|| panic!("{kind:?} is reported"));
        assert_eq!((failure.stage, failure.kind), (stage, kind));
        let message = kind.message(MailProvider::Gmail);
        assert!(!message.is_empty());
        messages.push(message);
        assert_eq!(state(&flow, cx), FlowState::Form);
    }
    let distinct: std::collections::HashSet<_> = messages.iter().collect();
    assert_eq!(distinct.len(), messages.len(), "{messages:#?}");
    // The ones the user can fix point somewhere.
    for kind in [
        ConnectionErrorKind::WrongPassword,
        ConnectionErrorKind::AppPasswordRequired,
        ConnectionErrorKind::ImapDisabled,
    ] {
        assert!(
            kind.guidance(MailProvider::Gmail)
                .iter()
                .any(|g| g.url.is_some()),
            "{kind:?} links to where it is fixed"
        );
    }
    assert!(fake.store.list_accounts().unwrap().is_empty());
}

#[gpui::test]
fn input_is_checked_before_anything_is_sent(cx: &mut TestAppContext) {
    let fake = Fake::new();
    install_fake(&fake, cx, |_| {});
    let (flow, _dismissed, cx) = open_view(cx, AddAccountFlow::new);

    // Nothing typed.
    keys(cx, "enter");
    assert!(flow.read_with(cx, |flow, _| flow.problem().is_some()));
    assert!(fake.attempts().is_empty());

    // An address without a password.
    type_text(cx, "ada@gmail.com");
    keys(cx, "enter");
    let problem = flow
        .read_with(cx, |flow, _| flow.problem().map(str::to_owned))
        .unwrap();
    assert!(problem.contains("password"), "{problem}");
    assert!(fake.attempts().is_empty());

    // The keyboard was moved to the password; an ordinary password is
    // pointed out for a Google address.
    type_text(cx, "hunter2!");
    let warning = flow.read_with(cx, |flow, cx| flow.password_warning(cx));
    assert!(warning.unwrap().contains("app password"));
    flow.update(cx, |flow, cx| {
        flow.password_input()
            .update(cx, |input, cx| input.set_text(APP_PASSWORD, cx));
    });
    assert!(flow.read_with(cx, |flow, cx| flow.password_warning(cx).is_none()));
    assert_eq!(state(&flow, cx), FlowState::Form);
}

#[gpui::test]
fn advanced_holds_the_servers_and_the_google_sign_in(cx: &mut TestAppContext) {
    let fake = Fake::new();
    install_fake(&fake, cx, |_| {});
    let (flow, dismissed, cx) = open_view(cx, AddAccountFlow::new);
    let host = |flow: &Entity<AddAccountFlow>, cx: &mut VisualTestContext| {
        flow.read_with(cx, |flow, cx| {
            (
                flow.imap_host_input().read(cx).text().to_owned(),
                flow.smtp_host_input().read(cx).text().to_owned(),
            )
        })
    };

    // The servers follow the address.
    type_text(cx, "ada@fastmail.com");
    assert_eq!(
        flow.read_with(cx, |flow, _| flow.provider()),
        MailProvider::Fastmail
    );
    let (imap, smtp) = host(&flow, cx);
    assert_eq!(
        Some((imap, smtp)),
        ServerSettings::for_email("ada@fastmail.com").map(|s| (s.imap.host, s.smtp.host))
    );

    // Advanced opens from the keyboard; an edited server is what is used.
    keys(cx, "cmd-shift-a");
    assert!(flow.read_with(cx, |flow, _| flow.advanced_open()));
    flow.update(cx, |flow, cx| {
        flow.imap_host_input()
            .update(cx, |input, cx| input.set_text("mail.example.org", cx));
    });
    cx.run_until_parked();
    // The address no longer overwrites what was typed.
    flow.update(cx, |flow, cx| {
        flow.email_input()
            .update(cx, |input, cx| input.set_text("ada@example.org", cx));
        flow.password_input()
            .update(cx, |input, cx| input.set_text("correct horse battery", cx));
    });
    cx.run_until_parked();
    assert_eq!(host(&flow, cx).0, "mail.example.org");
    keys(cx, "enter");
    let attempt = fake.attempts().pop().expect("the connection was tried");
    assert_eq!(attempt.settings.imap.host, "mail.example.org");
    assert_eq!(attempt.settings.provider, MailProvider::Other);
    assert_eq!(
        attempt.password.as_deref(),
        Some("correct horse battery"),
        "other providers' passwords keep their spaces"
    );
    assert_eq!(
        attempt.settings.imap.security,
        accounts::security_for_port(attempt.settings.imap.port)
    );
    assert!(matches!(state(&flow, cx), FlowState::Added(_)));
    keys(cx, "escape");
    assert!(*dismissed.borrow());
}

#[gpui::test]
fn google_sign_in_is_an_advanced_choice_that_can_be_left_again(cx: &mut TestAppContext) {
    let fake = Fake::new();
    install_fake(&fake, cx, |_| {});
    let (flow, dismissed, cx) = open_view(cx, AddAccountFlow::new);
    assert_eq!(state(&flow, cx), FlowState::Form);
    // No OAuth client: that path explains what it needs.
    keys(cx, "cmd-g");
    assert_eq!(state(&flow, cx), FlowState::NeedsCredentials);
    keys(cx, "enter");
    assert_eq!(state(&flow, cx), FlowState::NeedsCredentials);
    assert!(flow.read_with(cx, |flow, _| flow.problem().is_some()));
    // Escape goes back to the app-password form instead of closing.
    keys(cx, "escape");
    assert_eq!(state(&flow, cx), FlowState::Form);
    assert!(!*dismissed.borrow());
    assert!(flow.read_with(cx, |flow, _| flow.problem().is_none()));
    keys(cx, "escape");
    assert!(*dismissed.borrow());
}

#[gpui::test]
fn with_an_oauth_client_google_sign_in_starts_at_once(cx: &mut TestAppContext) {
    let fake = Fake::new();
    install_fake(&fake, cx, |config| {
        config.google.client_id = Some("1234-abc.apps.googleusercontent.com".into());
        config.google.client_secret = Some("GOCSPX-secret".into());
    });
    cx.update(accounts::request_oauth);
    let (flow, _dismissed, cx) = open_view(cx, AddAccountFlow::new);
    let FlowState::Waiting(auth) = state(&flow, cx) else {
        panic!("the consent page was opened: {:?}", state(&flow, cx));
    };
    assert_eq!(auth.flow_id, 41);
    let account = fake.add_api_account("new@example.com");
    fake.bus.publish(ServiceEvent::AccountAdded {
        flow_id: 41,
        account: account.clone(),
    });
    cx.run_until_parked();
    assert_eq!(state(&flow, cx), FlowState::Added(Box::new(account)));
}

#[gpui::test]
fn a_stale_answer_is_ignored(cx: &mut TestAppContext) {
    let fake = Fake::new();
    install_fake(&fake, cx, |_| {});
    let (flow, _dismissed, cx) = open_view(cx, AddAccountFlow::new);
    let account = fake.add_api_account("other@example.com");
    // No test is running: an answer for one changes nothing.
    flow.update(cx, |flow, cx| {
        flow.connection_finished(
            999,
            Ok(ConnectionOutcome {
                report: ConnectionReport {
                    passed: ConnectionStage::ALL.to_vec(),
                    failure: None,
                    server: None,
                },
                account: Some(account),
            }),
            cx,
        );
    });
    assert_eq!(state(&flow, cx), FlowState::Form);
    assert_eq!(flow.read_with(cx, |flow, _| flow.running_test()), None);
}

#[gpui::test]
fn the_app_password_of_an_account_can_be_replaced(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let account = fake.add_imap_account("ada@gmail.com");
    install_fake(&fake, cx, |_| {});
    cx.update(|cx| accounts::request_edit_connection(account.id, cx));
    let (flow, dismissed, cx) = open_view(cx, AddAccountFlow::new);
    assert!(flow.read_with(cx, |flow, _| flow.is_reauth()));
    assert_eq!(state(&flow, cx), FlowState::Form);
    flow.read_with(cx, |flow, cx| {
        let email = flow.email_input().read(cx);
        assert_eq!(email.text(), "ada@gmail.com");
        assert!(email.is_disabled(), "the address of an account is fixed");
    });

    // The keyboard is in the password field.
    type_text(cx, "zyxw vuts rqpo nmlk");
    keys(cx, "enter");
    let attempt = fake.attempts().pop().unwrap();
    assert_eq!(attempt.update, Some(account.id));
    assert_eq!(attempt.email, "ada@gmail.com");
    assert_eq!(attempt.password.as_deref(), Some("zyxwvutsrqponmlk"));
    assert!(*dismissed.borrow(), "nothing to name: it closes");
    assert_eq!(fake.store.list_accounts().unwrap().len(), 1);
}

#[gpui::test]
fn an_account_without_the_settings_scope_is_reauthorised(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let account = fake.add_api_account("ada@example.com");
    install_fake(&fake, cx, |config| {
        config.google.client_id = Some("1234-abc.apps.googleusercontent.com".into());
        config.google.client_secret = Some("GOCSPX-secret".into());
    });
    cx.update(|cx| accounts::request_reauthorize(account.id, cx));
    let (flow, dismissed, cx) = open_view(cx, AddAccountFlow::new);
    assert_eq!(fake.calls.lock().reauthorized, [account.id]);
    let FlowState::Waiting(auth) = state(&flow, cx) else {
        panic!("waiting for Google: {:?}", state(&flow, cx));
    };
    assert_eq!(auth.flow_id, 77);
    fake.bus.publish(ServiceEvent::AccountAdded {
        flow_id: 77,
        account,
    });
    cx.run_until_parked();
    assert!(
        *dismissed.borrow(),
        "done when Google says so; no naming step"
    );
}

#[gpui::test]
fn a_colour_another_account_uses_is_not_suggested(cx: &mut TestAppContext) {
    let fake = Fake::new();
    // The first account wears the colour the second one would get.
    let mut first = fake.add_imap_account("first@gmail.com");
    let probe = fake.add_imap_account("probe@gmail.com");
    let clashing = probe.tag_color();
    fake.store.delete_account(probe.id).unwrap();
    first.color = Some(clashing.clone());
    fake.store.update_account(&first).unwrap();
    install_fake(&fake, cx, |_| {});
    let (flow, _dismissed, cx) = open_view(cx, AddAccountFlow::new);
    connect(cx, "second@gmail.com", APP_PASSWORD);
    let FlowState::Added(added) = state(&flow, cx) else {
        panic!("added: {:?}", state(&flow, cx));
    };
    if added.tag_color() == clashing {
        assert!(flow.read_with(cx, |flow, _| flow.color_was_suggested()));
    }
    let chosen = flow
        .read_with(cx, |flow, _| flow.chosen_color())
        .expect("a colour is preselected");
    let others = fake.store.list_accounts().unwrap();
    assert!(
        accounts::color_clash(chosen, Some(added.id), &others).is_none(),
        "{chosen} is nobody else's"
    );
    keys(cx, "enter");
    let stored = fake
        .store
        .list_accounts()
        .unwrap()
        .into_iter()
        .find(|a| a.id == added.id)
        .unwrap();
    assert!(accounts::color_clash(&stored.tag_color(), Some(stored.id), &others).is_none());
}

// ---------------------------------------------------------------------------
// Settings: capabilities, retention, rules
// ---------------------------------------------------------------------------

fn open_settings(
    page: Page,
    cx: &mut TestAppContext,
) -> (Entity<Settings>, &mut VisualTestContext) {
    let (settings, _dismissed, cx) =
        open_view(cx, move |window, cx| Settings::on_page(page, window, cx));
    (settings, cx)
}

#[gpui::test]
fn settings_explain_what_an_imap_account_cannot_do(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let account = fake.add_imap_account("ada@gmail.com");
    install_fake(&fake, cx, |_| {});
    let (settings, cx) = open_settings(Page::Rules, cx);

    // No filter editor and no vacation rows: a sentence says why.
    assert!(row(&settings, &RowId::NewFilter, cx).is_none());
    assert!(row(&settings, &RowId::VacationEnabled, cx).is_none());
    assert!(row(&settings, &RowId::RulesReauthorize, cx).is_none());
    let text = notes(&settings, cx);
    assert!(text.contains("Sign in with Google"), "{text}");
    assert!(text.contains("vacation responder"), "{text}");
    // Blocking still works, as a local rule, and says so.
    assert!(text.contains("kept on this Mac"), "{text}");
    select(&settings, RowId::BlockSender, cx);
    keys(cx, "enter");
    type_text(cx, "Spam@Example.com");
    keys(cx, "enter");
    let blocked = fake
        .store
        .list_blocked_senders(AccountScope::One(account.id))
        .unwrap();
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].email, "spam@example.com");
    let blocked_row = RowId::Blocked(account.id, "spam@example.com".into());
    assert!(row(&settings, &blocked_row, cx).is_some());
    // Enter twice unblocks.
    select(&settings, blocked_row.clone(), cx);
    keys(cx, "enter");
    assert_eq!(settings.read_with(cx, |s, _| s.blocked_senders().len()), 1);
    keys(cx, "enter");
    assert!(row(&settings, &blocked_row, cx).is_none());

    // On the Accounts page the account says how it connects, and offers a
    // new app password instead of "sign in again".
    settings.update(cx, |settings, cx| settings.show_page(Page::Accounts, cx));
    cx.run_until_parked();
    keys(cx, "enter");
    let all = rows(&settings, cx);
    assert!(all.iter().any(|row| {
        row.label == "Connection"
            && matches!(&row.control, Control::Info(value) if value.contains("imap.gmail.com"))
    }));
    let reauth = row(&settings, &RowId::AccountReauth(account.id), cx).unwrap();
    assert!(reauth.label.contains("app password"), "{}", reauth.label);
    assert!(row(&settings, &RowId::AccountReauthorize(account.id), cx).is_none());
    // The OAuth client is tucked away under Advanced.
    assert!(row(&settings, &RowId::GoogleClientId, cx).is_none());
    select(&settings, RowId::AccountsAdvanced, cx);
    keys(cx, "enter");
    assert!(row(&settings, &RowId::GoogleClientId, cx).is_some());
    assert!(row(&settings, &RowId::AddGoogleAccount, cx).is_some());
}

#[gpui::test]
fn an_account_lacking_the_settings_scope_is_offered_reauthorisation(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let account = fake.add_api_account("ada@example.com");
    let mut capabilities = Capabilities::of(&account.connection);
    capabilities.server_filters = false;
    capabilities.vacation_responder = false;
    capabilities.needs_reauthorization = true;
    fake.capabilities.lock().insert(account.id, capabilities);
    install_fake(&fake, cx, |_| {});
    let (settings, cx) = open_settings(Page::Rules, cx);
    assert!(row(&settings, &RowId::RulesReauthorize, cx).is_some());
    assert!(row(&settings, &RowId::NewFilter, cx).is_none());
    assert!(row(&settings, &RowId::VacationEnabled, cx).is_none());
    assert_eq!(
        rows(&settings, cx)
            .iter()
            .filter(|row| row.id == RowId::RulesReauthorize)
            .count(),
        1,
        "asked for once"
    );

    settings.update(cx, |settings, cx| settings.show_page(Page::Accounts, cx));
    cx.run_until_parked();
    keys(cx, "enter");
    let prompt = row(&settings, &RowId::AccountReauthorize(account.id), cx)
        .expect("the account offers to re-authorise");
    assert!(prompt.help.unwrap().contains("filters"));

    // Once Google granted the scope, the editors appear.
    fake.capabilities.lock().clear();
    fake.bus.publish(ServiceEvent::CapabilitiesChanged {
        account_id: account.id,
    });
    cx.run_until_parked();
    assert!(row(&settings, &RowId::AccountReauthorize(account.id), cx).is_none());
    settings.update(cx, |settings, cx| settings.show_page(Page::Rules, cx));
    cx.run_until_parked();
    assert!(row(&settings, &RowId::NewFilter, cx).is_some());
    assert!(row(&settings, &RowId::VacationEnabled, cx).is_some());
}

#[gpui::test]
fn gmail_filters_are_listed_created_and_deleted(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let account = fake.add_api_account("ada@example.com");
    install_fake(&fake, cx, |_| {});
    let (settings, cx) = open_settings(Page::Rules, cx);
    assert_eq!(fake.calls.lock().refreshed, [account.id], "fetched on open");
    assert!(settings.read_with(cx, |s, _| s.filters().is_empty()));

    // An empty filter is refused in place.
    select(&settings, RowId::NewFilter, cx);
    keys(cx, "enter");
    select(&settings, RowId::NewFilterCreate, cx);
    keys(cx, "enter");
    assert!(settings.read_with(cx, |s, _| s.filter_problem().is_some()));
    assert!(fake.filters(account.id).is_empty());

    // Criteria and actions, all from the keyboard.
    select(&settings, RowId::NewFilterFrom, cx);
    keys(cx, "enter");
    type_text(cx, "news@example.com");
    keys(cx, "enter");
    assert!(settings.read_with(cx, |s, _| s.filter_problem().is_none()));
    select(&settings, RowId::NewFilterArchive, cx);
    keys(cx, "enter");
    select(&settings, RowId::NewFilterMarkRead, cx);
    keys(cx, "space");
    assert_eq!(
        settings
            .read_with(cx, |s, _| s.filter_draft().clone())
            .spec(),
        {
            rumomail_app::ui::settings::more::FilterDraft {
                from: "news@example.com".into(),
                archive: true,
                mark_read: true,
                ..Default::default()
            }
            .spec()
        }
    );
    select(&settings, RowId::NewFilterCreate, cx);
    keys(cx, "enter");

    let created = fake.filters(account.id);
    assert_eq!(created.len(), 1);
    assert_eq!(
        created[0].spec.criteria.from.as_deref(),
        Some("news@example.com")
    );
    assert_eq!(settings.read_with(cx, |s, _| s.filters().len()), 1);
    assert_eq!(
        settings.read_with(cx, |s, _| s.filter_draft().clone()),
        Default::default(),
        "the form is empty again"
    );
    let listed = row(&settings, &RowId::Filter("filter-1".into()), cx).unwrap();
    assert_eq!(listed.label, "From news@example.com");
    let Control::Disclosure { detail, .. } = listed.control else {
        panic!("a filter opens");
    };
    assert_eq!(detail, "Skip the Inbox, mark as read");

    // A filter made elsewhere shows up when Gmail reports it.
    fake.put_filters(
        account.id,
        fake.filters(account.id)
            .into_iter()
            .map(|f| RemoteFilter {
                id: f.id,
                spec: f.spec,
            })
            .chain([RemoteFilter {
                id: FilterId::new("made-in-gmail"),
                spec: FilterSpec::block_sender("spam@example.com").unwrap(),
            }])
            .collect(),
    );
    cx.run_until_parked();
    assert_eq!(settings.read_with(cx, |s, _| s.filters().len()), 2);

    // Deleting asks twice.
    select(&settings, RowId::Filter("filter-1".into()), cx);
    keys(cx, "enter");
    select(&settings, RowId::FilterDelete("filter-1".into()), cx);
    keys(cx, "enter");
    assert_eq!(fake.filters(account.id).len(), 2);
    keys(cx, "enter");
    let left = fake.filters(account.id);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id.as_str(), "made-in-gmail");
    assert!(row(&settings, &RowId::Filter("filter-1".into()), cx).is_none());
}

#[gpui::test]
fn the_vacation_responder_is_edited_and_saved(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let account = fake.add_api_account("ada@example.com");
    install_fake(&fake, cx, |_| {});
    let (settings, cx) = open_settings(Page::Rules, cx);
    assert!(
        row(&settings, &RowId::VacationSave, cx).is_none(),
        "nothing to save"
    );

    let status = |settings: &Entity<Settings>, cx: &mut VisualTestContext| {
        row(settings, &RowId::VacationEnabled, cx)
            .and_then(|row| row.help)
            .unwrap_or_default()
    };
    select(&settings, RowId::VacationEnabled, cx);
    keys(cx, "enter");
    assert!(row(&settings, &RowId::VacationSave, cx).is_some());
    // Switched on here is not answering at Gmail: the status says what
    // saving would do, and that it needs something to send.
    assert_eq!(
        status(&settings, cx),
        "Write a subject or a message, then save to switch it on."
    );
    select(&settings, RowId::VacationSave, cx);
    keys(cx, "enter");
    assert!(settings.read_with(cx, |s, _| s.vacation_problem().is_some()));
    assert_eq!(fake.store.vacation(account.id).unwrap(), None);
    select(&settings, RowId::VacationSubject, cx);
    keys(cx, "enter");
    type_text(cx, "Away until January");
    keys(cx, "enter");
    select(&settings, RowId::VacationBody, cx);
    keys(cx, "enter");
    type_text(cx, "Back on the 5th.");
    keys(cx, "cmd-enter");

    // A date that is not one is refused and nothing changes.
    select(&settings, RowId::VacationStart, cx);
    keys(cx, "enter");
    type_text(cx, "next week");
    keys(cx, "enter");
    assert!(settings.read_with(cx, |s, _| s.vacation_problem().is_some()));
    assert_eq!(
        settings.read_with(cx, |s, _| s.vacation_draft().start),
        None
    );
    keys(cx, "enter");
    keys(cx, "cmd-a");
    type_text(cx, "2026-12-24");
    keys(cx, "enter");
    select(&settings, RowId::VacationEnd, cx);
    keys(cx, "enter");
    type_text(cx, "2027-01-04");
    keys(cx, "enter");
    assert!(settings.read_with(cx, |s, _| s.vacation_problem().is_none()));
    // Nothing reached Gmail yet.
    assert_eq!(fake.store.vacation(account.id).unwrap(), None);
    assert_eq!(status(&settings, cx), "Answers once saved.");

    select(&settings, RowId::VacationSave, cx);
    keys(cx, "enter");
    let saved = fake.store.vacation(account.id).unwrap().expect("saved");
    assert!(saved.enabled);
    assert_eq!(saved.subject, "Away until January");
    assert_eq!(saved.body, "Back on the 5th.");
    assert!(saved.start.is_some() && saved.end > saved.start);
    assert_eq!(
        settings.read_with(cx, |s, _| s.vacation_draft().clone()),
        saved
    );
    assert!(row(&settings, &RowId::VacationSave, cx).is_none());
    assert_ne!(status(&settings, cx), "Answers once saved.");
}

#[gpui::test]
fn each_account_chooses_how_much_mail_to_keep(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let account = fake.add_imap_account("ada@gmail.com");
    install_fake(&fake, cx, |_| {});
    let (settings, cx) = open_settings(Page::Accounts, cx);
    keys(cx, "enter");
    select(&settings, RowId::AccountBackfill(account.id), cx);
    let options = |settings: &Entity<Settings>, cx: &mut VisualTestContext| {
        let row = settings.read_with(cx, |s, cx| s.current_row(cx)).unwrap();
        let Control::Choice { options, selected } = row.control else {
            panic!("retention is a choice");
        };
        (options, selected, row.help)
    };
    let (labels, before, help) = options(&settings, cx);
    assert_eq!(labels.len(), BackfillPolicy::PRESETS.len());
    assert!(help.is_some(), "progress is shown with the choice");
    // To the far end: the whole mailbox.
    for _ in before..labels.len() {
        keys(cx, "right");
    }
    let (labels, selected, _) = options(&settings, cx);
    assert_eq!(labels[selected], "Everything");
    let recorded = fake.calls.lock().backfill.clone();
    assert_eq!(
        recorded.last(),
        Some(&(account.id, BackfillPolicy::Everything))
    );
    assert!(recorded.iter().all(|(id, _)| *id == account.id));
    assert_eq!(
        fake.backfill_policy(account.id).unwrap(),
        BackfillPolicy::Everything
    );
}

#[gpui::test]
fn two_accounts_with_one_colour_are_pointed_out(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let first = fake.add_imap_account("first@gmail.com");
    let mut second = fake.add_imap_account("second@gmail.com");
    second.color = Some(first.tag_color());
    fake.store.update_account(&second).unwrap();
    install_fake(&fake, cx, |_| {});
    let (settings, cx) = open_settings(Page::Accounts, cx);
    select(&settings, RowId::Account(second.id), cx);
    keys(cx, "enter");
    let hint = row(&settings, &RowId::AccountColorSuggest(second.id), cx)
        .expect("the clash is pointed out");
    assert!(hint.help.unwrap().contains("same colour"));
    select(&settings, RowId::AccountColorSuggest(second.id), cx);
    keys(cx, "enter");
    let accounts = fake.store.list_accounts().unwrap();
    let second = accounts.iter().find(|a| a.id == second.id).unwrap();
    assert!(accounts::color_clash(&second.tag_color(), Some(second.id), &accounts).is_none());
    assert!(rumomail_core::model::accounts_sharing_color(&accounts).is_empty());
    assert!(row(&settings, &RowId::AccountColorSuggest(second.id), cx).is_none());
}

// ---------------------------------------------------------------------------
// The shortcut editor
// ---------------------------------------------------------------------------

fn shortcut(action: &str) -> RowId {
    RowId::Shortcut(action.to_owned())
}

fn bound_keys(action: &str, cx: &mut VisualTestContext) -> Vec<String> {
    cx.update(|_, cx| {
        cx.key_bindings()
            .borrow()
            .bindings()
            .filter(|binding| binding.action().name() == action)
            .map(|binding| {
                binding
                    .keystrokes()
                    .iter()
                    .map(|k| k.unparse(gpui::OperatingSystem::Mac))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    })
}

#[gpui::test]
fn a_shortcut_is_recorded_checked_and_persisted(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().to_path_buf();
    let fake = Fake::new();
    fake.add_imap_account("ada@gmail.com");
    install_fake(&fake, cx, |config| config.paths.data_dir = data_dir.clone());
    let (settings, cx) = open_settings(Page::Shortcuts, cx);
    let archive = keymap::Archive.name();
    assert_eq!(bound_keys(archive, cx), ["e"]);

    // Enter starts recording; the keys pressed are recorded, not run.
    select(&settings, shortcut(archive), cx);
    keys(cx, "enter");
    assert_eq!(
        settings
            .read_with(cx, |s, _| s.recording().map(str::to_owned))
            .as_deref(),
        Some(archive)
    );
    keys(cx, "cmd-shift-e");
    assert_eq!(settings.read_with(cx, |s, _| s.page()), Page::Shortcuts);
    keys(cx, "enter");
    assert!(settings.read_with(cx, |s, _| s.recording().is_none()));

    // In the configuration, in GPUI's keymap, and in every hint.
    let saved = config(cx);
    let canonical = rumomail_core::keys::normalize_keys("cmd-shift-e").unwrap();
    assert_eq!(saved.keymap.get(archive), Some(&[canonical.clone()][..]));
    assert_eq!(bound_keys(archive, cx).len(), 1);
    assert_ne!(bound_keys(archive, cx), ["e"], "the old key is released");
    assert_eq!(
        keymap::hint::<keymap::Archive>(),
        keymap::display_keys("cmd-shift-e")
    );
    let Control::Keys {
        keys: shown,
        customized,
        recording,
    } = row(&settings, &shortcut(archive), cx).unwrap().control
    else {
        panic!("a shortcut row");
    };
    assert_eq!(shown, keymap::display_keys("cmd-shift-e"));
    assert!(customized && !recording);
    // Written to config.toml.
    cx.executor().run_until_parked();
    let text = std::fs::read_to_string(data_dir.join("config.toml")).expect("config.toml exists");
    assert!(text.contains("rumomail::Archive"), "{text}");

    // A key another action has is refused, naming the action.
    keys(cx, "enter");
    keys(cx, "#");
    keys(cx, "enter");
    let note = settings
        .read_with(cx, |s, _| s.shortcut_note().cloned())
        .unwrap();
    assert!(note.refused);
    assert!(note.message.contains("Move to Trash"), "{}", note.message);
    assert_eq!(config(cx).keymap.get(archive), Some(&[canonical][..]));

    // A sequence of keys: recorded one after the other.
    keys(cx, "enter");
    keys(cx, "g");
    keys(cx, "x");
    settings.update(cx, |settings, cx| settings.finish_recording(cx));
    cx.run_until_parked();
    assert_eq!(
        config(cx).keymap.get(archive),
        Some(&["g x".to_owned()][..])
    );
    assert_eq!(bound_keys(archive, cx), ["g x"]);
    assert_eq!(keymap::hint::<keymap::Archive>(), "g x");

    // Escape abandons a recording.
    keys(cx, "enter");
    keys(cx, "q");
    keys(cx, "escape");
    assert!(settings.read_with(cx, |s, _| s.recording().is_none()));
    assert_eq!(keymap::hint::<keymap::Archive>(), "g x");

    // shift-backspace leaves the action without a key; backspace restores
    // the default.
    keys(cx, "shift-backspace");
    assert!(bound_keys(archive, cx).is_empty());
    assert_eq!(keymap::hint::<keymap::Archive>(), "");
    keys(cx, "backspace");
    assert_eq!(bound_keys(archive, cx), ["e"]);
    assert_eq!(config(cx).keymap.get(archive), None);
    assert!(config(cx).keymap.is_empty());
}

/// The live sequence that bound "Next message" to `enter`: Return, a key,
/// then a Return that came after the recording had already ended by itself.
#[gpui::test]
fn enter_is_never_recorded_and_a_late_enter_does_not_record_again(cx: &mut TestAppContext) {
    use rumomail_app::ui::settings::more::{RECORD_PAUSE, RECORD_SETTLE};
    use std::time::Duration;
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().to_path_buf();
    let fake = Fake::new();
    fake.add_imap_account("ada@gmail.com");
    install_fake(&fake, cx, |config| config.paths.data_dir = data_dir.clone());
    let (settings, cx) = open_settings(Page::Shortcuts, cx);
    let next = keymap::NextMessage.name();
    let open = keymap::OpenSelected.name();
    let recording = |cx: &mut VisualTestContext| {
        settings.read_with(cx, |s, _| s.recording().map(str::to_owned))
    };
    assert_eq!(bound_keys(next, cx), ["n"]);
    let open_keys = bound_keys(open, cx);

    select(&settings, shortcut(next), cx);
    keys(cx, "enter");
    keys(cx, "y");
    assert_eq!(recording(cx).as_deref(), Some(next));
    // The pause runs out: bound, recording over.
    cx.executor()
        .advance_clock(RECORD_PAUSE + Duration::from_millis(50));
    cx.run_until_parked();
    assert_eq!(recording(cx), None);
    assert_eq!(bound_keys(next, cx), ["y"]);
    // The Return meant to finish it arrives a moment later: nothing starts.
    keys(cx, "enter");
    assert_eq!(recording(cx), None, "the late enter is swallowed");
    // And one more does start a recording (the wait ended with that key)…
    keys(cx, "enter");
    assert_eq!(recording(cx).as_deref(), Some(next));
    // …in which enter with nothing pressed changes nothing.
    keys(cx, "enter");
    assert_eq!(recording(cx), None);
    assert_eq!(bound_keys(next, cx), ["y"]);
    assert_eq!(bound_keys(open, cx), open_keys);
    assert_eq!(
        config(cx).keymap.get(next),
        Some(&["y".to_owned()][..]),
        "enter was not recorded"
    );

    // Without the pause: Return, key, Return ends it, and stays ended.
    keys(cx, "enter");
    keys(cx, "cmd-shift-y");
    keys(cx, "enter");
    assert_eq!(recording(cx), None);
    assert_eq!(bound_keys(next, cx).len(), 1);
    assert_ne!(bound_keys(next, cx), ["y"]);

    // A full sequence ends the recording by itself too, and the enter
    // typed out of habit after it is swallowed; later ones work again.
    keys(cx, "enter");
    for key in ["g", "x", "y", "z"]
        .iter()
        .take(rumomail_core::keys::MAX_SEQUENCE)
    {
        keys(cx, key);
    }
    assert_eq!(recording(cx), None);
    keys(cx, "enter");
    assert_eq!(recording(cx), None);
    cx.executor()
        .advance_clock(RECORD_SETTLE + Duration::from_millis(50));
    cx.run_until_parked();
    keys(cx, "enter");
    assert_eq!(recording(cx).as_deref(), Some(next));
    keys(cx, "escape");
    assert_eq!(recording(cx), None);

    keys(cx, "backspace");
    assert_eq!(bound_keys(next, cx), ["n"]);
    assert!(config(cx).keymap.is_empty());
}

#[gpui::test]
fn a_changed_shortcut_runs_and_help_and_palette_show_it(cx: &mut TestAppContext) {
    let provider = DemoProvider::with_size(12);
    install_demo(&provider, cx);
    hang_guard::arm();
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    let overlay = |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.overlay());

    // Give "Go to Outbox" another key through the editor's own entry point.
    keys(cx, "cmd-,");
    assert_eq!(overlay(cx), Some(OverlayKind::Settings));
    cx.update(|_, cx| {
        rumomail_app::ui::settings::prefs::update_config(cx, |config| {
            config
                .keymap
                .set(keymap::GoToOutbox.name(), vec!["g b".into()]);
        });
        let overrides = AppState::get(cx).config.keymap.clone();
        keymap::apply_overrides(&overrides, cx);
    });
    keys(cx, "escape");
    assert_eq!(overlay(cx), None);

    // The help overlay and the palette read the keymap in effect.
    let sections = rumomail_app::ui::help::build_sections();
    let outbox = sections
        .iter()
        .flat_map(|section| &section.rows)
        .find(|row| row.title == "Go to Outbox")
        .expect("listed in help");
    assert_eq!(outbox.keys, ["g b"]);
    let command = keymap::effective_commands()
        .into_iter()
        .find(|c| c.action == keymap::GoToOutbox.name())
        .unwrap();
    assert_eq!(command.display_keys(), "g b");

    // The new key works and the old one no longer does.
    let aux = |cx: &mut VisualTestContext| cx.update(|_, cx| MailViews::global(cx).read(cx).kind());
    keys(cx, "g o");
    assert_eq!(aux(cx), None);
    keys(cx, "g b");
    assert_eq!(aux(cx), Some(AuxKind::Outbox), "the Outbox is open");
    keys(cx, "g i");
    assert_eq!(aux(cx), None);

    // Put the default back for whatever shares this thread.
    cx.update(|_, cx| keymap::apply_overrides(&Default::default(), cx));
}

// ---------------------------------------------------------------------------
// Outbox and Contacts
// ---------------------------------------------------------------------------

#[gpui::test]
fn outbox_and_contacts_open_from_the_keyboard(cx: &mut TestAppContext) {
    let provider = DemoProvider::with_size(12);
    install_demo(&provider, cx);
    hang_guard::arm();
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    let overlay = |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.overlay());
    let aux = |cx: &mut VisualTestContext| cx.update(|_, cx| MailViews::global(cx).read(cx).kind());
    assert_eq!(overlay(cx), None);
    assert_eq!(aux(cx), None);
    // One surface each: the list pane, as from the sidebar rows.
    keys(cx, "g o");
    assert_eq!(aux(cx), Some(AuxKind::Outbox));
    assert_eq!(overlay(cx), None);
    keys(cx, "g c");
    assert_eq!(aux(cx), Some(AuxKind::Contacts));
    // Going anywhere else leaves the list.
    keys(cx, "g i");
    assert_eq!(aux(cx), None);

    // The palette's commands lead to Settings.
    let settle = |cx: &mut VisualTestContext, what: &str| {
        cx.run_until_parked();
        assert_eq!(overlay(cx), Some(OverlayKind::Settings), "{what}");
        keys(cx, "escape");
        if overlay(cx).is_some() {
            keys(cx, "escape");
        }
        assert_eq!(overlay(cx), None, "{what}");
    };
    cx.dispatch_action(keymap::ManageFilters);
    settle(cx, "filters");
    cx.dispatch_action(keymap::VacationResponder);
    settle(cx, "vacation responder");
    cx.dispatch_action(keymap::CustomizeShortcuts);
    settle(cx, "shortcuts");
    cx.dispatch_action(keymap::MailToKeep);
    settle(cx, "mail to keep");
}

// ---------------------------------------------------------------------------
// A4: the menu bar
// ---------------------------------------------------------------------------

/// Every menu item's key equivalent is the action's context-free binding in
/// the keymap in effect (none when it only has pane keys), before and after
/// the user rebinds a key.
#[gpui::test]
fn menu_key_equivalents_follow_the_keymap_and_rebinding(cx: &mut TestAppContext) {
    use rumomail_app::ui::help::menu;
    let provider = DemoProvider::with_size(5);
    install_demo(&provider, cx);

    let check = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let shortcuts = keymap::effective_shortcuts();
            let mut seen = 0;
            for spec in menu::menu_bar() {
                for (title, action) in spec.actions() {
                    let expected: Vec<String> = shortcuts
                        .iter()
                        .filter(|s| {
                            s.action == action.name() && s.context.is_none() && !s.keys.is_empty()
                        })
                        .map(|s| keymap::display_keys(&s.keys))
                        .collect();
                    let shown = menu::key_equivalent(action.as_ref(), cx);
                    match &shown {
                        Some(keys) => {
                            seen += 1;
                            assert!(
                                expected.contains(keys),
                                "{} > {title}: the menu shows {keys}, the keymap has {expected:?}",
                                spec.name
                            );
                        }
                        None => assert!(
                            expected.is_empty(),
                            "{} > {title}: the keymap has {expected:?} but the menu shows none",
                            spec.name
                        ),
                    }
                }
            }
            seen
        })
    };
    let seen = check(cx);
    assert!(seen >= 6, "the usual menu keys are there ({seen})");
    // The standard ones, by name.
    let shown = |action: Box<dyn gpui::Action>, cx: &mut TestAppContext| {
        cx.update(|cx| menu::key_equivalent(action.as_ref(), cx))
    };
    for (action, keys) in [
        (Box::new(keymap::HideApp) as Box<dyn gpui::Action>, "cmd-h"),
        (Box::new(keymap::Minimize), "cmd-m"),
        (Box::new(keymap::Quit), "cmd-q"),
    ] {
        assert_eq!(
            shown(action, cx),
            Some(keymap::display_keys(keys)),
            "{keys}"
        );
    }
    // The menus have the A4 shape.
    let names: Vec<&str> = menu::menu_bar().iter().map(|m| m.name).collect();
    assert_eq!(
        names,
        [
            "RumoMail", "File", "Edit", "View", "Message", "Mailbox", "Window", "Help"
        ]
    );
    let titles = |name: &str| -> Vec<&'static str> {
        menu::menu_bar()
            .into_iter()
            .find(|m| m.name == name)
            .unwrap()
            .actions()
            .map(|(title, _)| title)
            .collect()
    };
    for wanted in [
        "Reply",
        "Archive",
        "Snooze…",
        "Label…",
        "Move to…",
        "Mute",
        "Print…",
    ] {
        assert!(titles("Message").contains(&wanted), "Message > {wanted}");
    }
    for wanted in ["Check for New Mail", "Canvas", "Inbox", "New Label…"] {
        assert!(titles("Mailbox").contains(&wanted), "Mailbox > {wanted}");
    }
    assert_eq!(titles("Window"), ["Minimize", "Zoom", "Bring All to Front"]);
    let rumomail = titles("RumoMail");
    for wanted in [
        "About RumoMail",
        "Check for Updates…",
        "Settings…",
        "Hide RumoMail",
        "Hide Others",
        "Show All",
        "Quit RumoMail",
    ] {
        assert!(
            rumomail.contains(&wanted),
            "RumoMail > {wanted}: {rumomail:?}"
        );
    }

    // The user rebinds "Show / hide sidebar": the menu follows.
    cx.update(|cx| {
        let mut overrides = rumomail_core::keys::KeymapOverrides::default();
        overrides
            .bindings
            .insert("rumomail::ToggleSidebar".into(), vec!["cmd-shift-9".into()]);
        keymap::apply_overrides(&overrides, cx);
        menu::refresh(cx);
    });
    assert_eq!(
        shown(Box::new(keymap::ToggleSidebar), cx).as_deref(),
        Some(rumomail_app::keymap::display_keys("cmd-shift-9").as_str())
    );
    check(cx);
}

/// Updater wiring (the release/0.1 approach): "Check for Updates…" is in the
/// app menu and the palette, Settings shows the updater's state, and in the
/// demo (as in any unbundled run) the action explains why it is off instead
/// of doing nothing.
#[gpui::test]
fn check_for_updates_is_wired_to_the_menu_palette_settings_and_says_why_it_is_off(
    cx: &mut TestAppContext,
) {
    let provider = DemoProvider::with_size(4);
    install_demo(&provider, cx);
    cx.update(|cx| {
        rumomail_app::updates::install(
            &LaunchOptions {
                demo: true,
                ..LaunchOptions::default()
            },
            cx,
        )
    });
    let menus = rumomail_app::ui::help::menu::menus();
    let app_menu = &menus[0];
    assert!(
        app_menu.items.iter().any(|item| matches!(
            item,
            gpui::MenuItem::Action { name, action, .. }
                if name.as_ref() == "Check for Updates…"
                    && action.name() == keymap::CheckForUpdates.name()
        )),
        "the app menu has Check for Updates…"
    );
    assert!(
        keymap::effective_commands()
            .iter()
            .any(|c| c.action == keymap::CheckForUpdates.name()),
        "the palette lists it"
    );
    let status = cx.update(|cx| rumomail_app::updates::status_text(cx));
    assert_eq!(status.as_deref(), Some("Updates are off in the demo"));

    // Settings > General lists the updater's rows.
    {
        let (settings, vcx) = cx.add_window_view(Settings::new);
        vcx.run_until_parked();
        let rows = settings.read_with(vcx, |s, cx| s.rows(cx));
        for id in [
            RowId::UpdatesAutoCheck,
            RowId::UpdatesAutoDownload,
            RowId::UpdatesCheckNow,
        ] {
            assert!(rows.iter().any(|row| row.id == id), "{id:?}");
        }
        // The switches would do nothing here: dimmed and inert. "Check for
        // updates…" stays usable, to say why.
        for row in rows
            .iter()
            .filter(|row| matches!(row.id, RowId::UpdatesAutoCheck | RowId::UpdatesAutoDownload))
        {
            assert!(row.disabled, "{:?}", row.id);
            assert_eq!(row.activated(), None);
        }
        assert!(
            rows.iter()
                .any(|row| row.id == RowId::UpdatesCheckNow && !row.disabled)
        );
    }

    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    cx.dispatch_action(keymap::CheckForUpdates);
    cx.run_until_parked();
    let toasts: Vec<String> = shell.read_with(cx, |shell, cx| {
        shell
            .toasts()
            .read(cx)
            .messages()
            .iter()
            .map(ToString::to_string)
            .collect()
    });
    assert!(
        toasts
            .iter()
            .any(|t| t == "Updates unavailable: Updates are off in the demo"),
        "{toasts:?}"
    );
}

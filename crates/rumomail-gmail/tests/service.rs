//! `GmailService` end to end against the mock server: the OAuth browser
//! flow (driven programmatically through the loopback redirect), multiple
//! accounts, optimistic actions with undo, reading, attachments, labels,
//! composing, sending and account lifecycle.

mod common;

use common::*;
use rumomail_core::backend::{LabelSpec, TokenStore};
use rumomail_core::config::AppConfig;
use rumomail_core::mutation::{LabelDelta, MailAction, MutationState};
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::{
    Account, AccountId, Address, BodyBlock, CancelToken, ComposeMode, DraftAttachment, Error,
    LabelId, MessageId, ServiceEvent, SyncPhase, ThreadKey, Timestamp,
};
use rumomail_gmail::http::{Http, Method, Payload};
use rumomail_gmail::mock::{
    IncomingMail, MOCK_CLIENT_ID, MemoryStore, MockFile, MockGmail, SeedOptions,
};
use rumomail_gmail::oauth::{LoopbackListener, OAuthClient, Pkce};
use rumomail_gmail::{GmailService, MemoryTokenStore};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const OTHER: &str = "alex@northwind.example";
const WAIT: Duration = Duration::from_secs(20);

struct App {
    mock: MockGmail,
    store: Arc<MemoryStore>,
    tokens: Arc<MemoryTokenStore>,
    service: GmailService,
    config: AppConfig,
    _dir: tempfile::TempDir,
}

impl App {
    /// Two mock mailboxes; nothing signed in yet.
    fn new(threads: usize, tweak: impl FnOnce(&mut AppConfig)) -> App {
        let mock = MockGmail::start().unwrap();
        for (index, (email, name)) in [(EMAIL, NAME), (OTHER, "Alex at Northwind")]
            .iter()
            .enumerate()
        {
            if threads == 0 {
                mock.add_account(email, name);
            } else {
                mock.seed_account(
                    email,
                    name,
                    &SeedOptions {
                        seed: 11 + index as u64,
                        threads,
                        ..SeedOptions::default()
                    },
                );
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut config = app_config(&mock, dir.path());
        tweak(&mut config);
        let store = Arc::new(MemoryStore::new());
        let tokens = Arc::new(MemoryTokenStore::new());
        let service = GmailService::new(store.clone(), config.clone(), tokens.clone());
        service.set_tuning(fast_tuning());
        service.set_draft_upload_delay(Duration::from_millis(40));
        service.start().unwrap();
        App {
            mock,
            store,
            tokens,
            service,
            config,
            _dir: dir,
        }
    }

    fn sign_in(&self, email: &str) -> Account {
        let rx = self.service.subscribe();
        let flow = self.service.begin_add_account().unwrap();
        self.mock.approve(&flow.authorize_url, email).unwrap();
        wait_for_event(&rx, WAIT, |e| match e {
            ServiceEvent::AccountAdded { flow_id, account } if *flow_id == flow.flow_id => {
                Some(account.clone())
            }
            ServiceEvent::AuthFailed { message, .. } => panic!("sign-in failed: {message}"),
            _ => None,
        })
        .expect("the account is added")
    }

    fn wait_synced(&self, account: AccountId) {
        assert!(
            wait_until(Duration::from_secs(40), || {
                self.store.sync_state(account).unwrap().initial_sync_done
                    && self.service.sync_status(account).phase == SyncPhase::Idle
            }),
            "initial sync did not finish: {:?}",
            self.service.sync_status(account)
        );
    }

    /// Signed in to the first mailbox and fully synced.
    fn ready(threads: usize) -> (App, Account) {
        let app = App::new(threads, |_| {});
        let account = app.sign_in(EMAIL);
        app.wait_synced(account.id);
        (app, account)
    }

    fn inbox(&self, account: AccountId) -> Vec<String> {
        thread_ids(self.store.as_ref(), account, "INBOX")
    }

    fn key(&self, account: AccountId, thread: &str) -> ThreadKey {
        ThreadKey::new(account, thread)
    }

    /// Whether any / every message of the thread carries `label` on the server.
    fn server_any(&self, email: &str, thread: &str, label: &str) -> bool {
        self.mock
            .thread(email, thread)
            .iter()
            .any(|m| m.has_label(label))
    }

    fn outbox_empty(&self) -> bool {
        self.store
            .list_mutations(AccountScope::All)
            .unwrap()
            .is_empty()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.service.shutdown();
    }
}

fn query_of(url: &str) -> HashMap<String, String> {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

// ---------------------------------------------------------------------------
// OAuth
// ---------------------------------------------------------------------------

#[test]
fn oauth_sign_in_adds_the_account_and_starts_syncing() {
    let app = App::new(60, |_| {});
    let rx = app.service.subscribe();
    assert!(app.store.list_accounts().unwrap().is_empty());

    let flow = app.service.begin_add_account().unwrap();
    let query = query_of(&flow.authorize_url);
    assert!(
        flow.authorize_url
            .starts_with(&format!("{}/o/oauth2/v2/auth?", app.mock.base_url()))
    );
    assert_eq!(query["client_id"], MOCK_CLIENT_ID);
    assert_eq!(query["response_type"], "code");
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(
        query["code_challenge"].len(),
        43,
        "base64url(SHA-256) without padding"
    );
    assert_eq!(query["access_type"], "offline");
    assert!(query["state"].len() >= 20);
    let scopes: Vec<&str> = query["scope"].split(' ').collect();
    for scope in [
        "gmail.modify",
        "gmail.send",
        "userinfo.email",
        "userinfo.profile",
    ] {
        assert!(
            scopes.iter().any(|s| s.ends_with(scope)),
            "missing scope {scope}"
        );
    }
    let redirect = &query["redirect_uri"];
    assert!(
        redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"),
        "{redirect}"
    );

    // A forged callback (wrong state) is refused and does not end the flow.
    let http = Http::new();
    let forged = http
        .send(
            Method::Get,
            &format!("{redirect}?code=stolen&state=wrong"),
            None,
            Payload::None,
        )
        .unwrap();
    assert_eq!(forged.status, 400);
    let stray = http
        .send(
            Method::Get,
            &redirect.replace("/callback", "/other"),
            None,
            Payload::None,
        )
        .unwrap();
    assert_eq!(stray.status, 404);
    assert!(app.store.list_accounts().unwrap().is_empty());
    assert_eq!(app.mock.request_count("/token"), 0);

    // The user approves in the "browser"; the redirect reaches the app.
    app.mock.approve(&flow.authorize_url, EMAIL).unwrap();
    let account = wait_for_event(&rx, WAIT, |e| match e {
        ServiceEvent::AccountAdded { flow_id, account } if *flow_id == flow.flow_id => {
            Some(account.clone())
        }
        ServiceEvent::AuthFailed { message, .. } => panic!("sign-in failed: {message}"),
        _ => None,
    })
    .expect("AccountAdded");
    assert_eq!(account.email, EMAIL);
    assert_eq!(
        account.display_name, NAME,
        "the name comes from the userinfo endpoint"
    );
    assert!(account.authenticated);
    assert_eq!(app.store.list_accounts().unwrap(), vec![account.clone()]);

    // Tokens went to the token store (and nowhere else).
    let tokens = app.tokens.load(EMAIL).unwrap().expect("tokens saved");
    assert!(tokens.refresh_token.is_some());
    assert!(tokens.scope.contains("gmail.send"));
    assert!(tokens.expires_at > Timestamp::now());
    assert_eq!(app.mock.request_count("/token"), 1);
    assert!(!format!("{tokens:?}").contains(&tokens.access_token));
    assert!(app.store.get_setting("tokens").unwrap().is_none());

    // The worker started and downloads the mailbox.
    app.wait_synced(account.id);
    assert_eq!(app.inbox(account.id), app.mock.thread_ids(EMAIL, "INBOX"));
    assert!(!app.store.list_labels(account.id).unwrap().is_empty());

    // Signing in to the same account again re-authenticates it in place.
    let again = app.sign_in(EMAIL);
    assert_eq!(again.id, account.id);
    assert_eq!(app.store.list_accounts().unwrap().len(), 1);
    assert_ne!(
        app.tokens.load(EMAIL).unwrap().unwrap().access_token,
        tokens.access_token
    );
    app.wait_synced(account.id);
    assert_eq!(app.inbox(account.id), app.mock.thread_ids(EMAIL, "INBOX"));
}

#[test]
fn failed_sign_ins_are_reported_and_leave_nothing_behind() {
    let app = App::new(0, |_| {});
    let failure = |flow_id: u64, rx: &async_channel::Receiver<ServiceEvent>| {
        wait_for_event(rx, WAIT, |e| match e {
            ServiceEvent::AuthFailed {
                flow_id: id,
                message,
            } if *id == flow_id => Some(message.clone()),
            ServiceEvent::AccountAdded { .. } => panic!("unexpected sign-in"),
            _ => None,
        })
        .expect("AuthFailed")
    };

    // The user presses Cancel on the consent page.
    let rx = app.service.subscribe();
    let flow = app.service.begin_add_account().unwrap();
    app.mock.deny(&flow.authorize_url).unwrap();
    let message = failure(flow.flow_id, &rx);
    assert!(message.contains("denied"), "{message}");

    // The user closes the dialog in the app.
    let flow = app.service.begin_add_account().unwrap();
    app.service.cancel_add_account(flow.flow_id);
    assert!(failure(flow.flow_id, &rx).contains("cancelled"));
    // The listener is gone: the late redirect goes nowhere.
    assert!(app.mock.approve(&flow.authorize_url, EMAIL).is_err());

    // Nobody completes the flow.
    app.service.set_auth_timeout(Duration::from_millis(250));
    let flow = app.service.begin_add_account().unwrap();
    assert!(failure(flow.flow_id, &rx).contains("timed out"));
    app.service.set_auth_timeout(WAIT);

    // An account the server does not have.
    let flow = app.service.begin_add_account().unwrap();
    app.mock
        .approve(&flow.authorize_url, "stranger@example.com")
        .unwrap();
    assert!(failure(flow.flow_id, &rx).contains("denied"));

    assert!(app.store.list_accounts().unwrap().is_empty());
    assert!(app.tokens.load(EMAIL).unwrap().is_none());

    // Without a client id there is nothing to start; the message says so.
    let mut config = app.config.clone();
    config.google.client_id = None;
    let unconfigured = GmailService::new(app.store.clone(), config, app.tokens.clone());
    assert!(matches!(
        unconfigured.begin_add_account(),
        Err(Error::Config(_))
    ));
}

#[test]
fn the_token_endpoint_enforces_pkce_and_single_use_codes() {
    let mock = MockGmail::start().unwrap();
    mock.add_account(EMAIL, NAME);
    let oauth = OAuthClient::new(mock.google_config(), Http::new());
    let run = |verifier_for_exchange: Option<&str>| {
        let listener = LoopbackListener::bind().unwrap();
        let pkce = Pkce::generate();
        let url = oauth
            .authorize_url(&listener.redirect_uri(), "state-1", &pkce.challenge, None)
            .unwrap();
        let code = std::thread::scope(|scope| {
            scope.spawn(|| mock.approve(&url, EMAIL).unwrap());
            listener
                .wait_for_code("state-1", WAIT, &CancelToken::new())
                .unwrap()
        });
        let verifier = verifier_for_exchange.unwrap_or(&pkce.verifier).to_owned();
        let result = oauth.exchange_code(&code, &verifier, &listener.redirect_uri());
        (code, pkce.verifier, listener.redirect_uri(), result)
    };

    // Right verifier: tokens. The same code cannot be used twice.
    let (code, verifier, redirect, tokens) = run(None);
    let tokens = tokens.unwrap();
    assert!(tokens.refresh_token.is_some());
    assert!(matches!(
        oauth.exchange_code(&code, &verifier, &redirect),
        Err(Error::Auth(_))
    ));

    // Wrong verifier (an attacker who intercepted only the code): refused,
    // and the code is burnt.
    let (code, verifier, redirect, stolen) =
        run(Some("not-the-verifier-not-the-verifier-not-the-verifier"));
    assert!(matches!(stolen, Err(Error::Auth(_))));
    assert!(oauth.exchange_code(&code, &verifier, &redirect).is_err());

    // Refresh and revoke.
    let refresh = tokens.refresh_token.clone().unwrap();
    let refreshed = oauth.refresh(&refresh).unwrap();
    assert_ne!(refreshed.access_token, tokens.access_token);
    assert!(
        refreshed.refresh_token.is_none(),
        "Google does not rotate refresh tokens"
    );
    assert_eq!(
        oauth
            .userinfo(&refreshed.access_token)
            .unwrap()
            .email
            .as_deref(),
        Some(EMAIL)
    );
    oauth.revoke(&refresh).unwrap();
    assert!(matches!(
        oauth.refresh(&refresh),
        Err(Error::AuthRequired { .. })
    ));
    oauth.revoke(&refresh).unwrap(); // already revoked is fine
}

// ---------------------------------------------------------------------------
// Multiple accounts
// ---------------------------------------------------------------------------

#[test]
fn several_accounts_sync_side_by_side() {
    let app = App::new(40, |_| {});
    let first = app.sign_in(EMAIL);
    let second = app.sign_in(OTHER);
    assert_ne!(first.id, second.id);
    assert_eq!((first.position, second.position), (0, 1));
    assert_ne!(first.color_index, second.color_index);
    app.wait_synced(first.id);
    app.wait_synced(second.id);

    // Each account has its own mail; the unified inbox interleaves them.
    assert_eq!(app.inbox(first.id), app.mock.thread_ids(EMAIL, "INBOX"));
    assert_eq!(app.inbox(second.id), app.mock.thread_ids(OTHER, "INBOX"));
    let unified = app
        .store
        .list_threads(
            &ThreadQuery::inbox(AccountScope::All),
            &PageRequest::top(500),
        )
        .unwrap()
        .threads;
    assert_eq!(
        unified.len(),
        app.inbox(first.id).len() + app.inbox(second.id).len()
    );
    assert!(unified.windows(2).all(|w| w[0].last_date >= w[1].last_date));
    assert!(unified.iter().any(|t| t.key.account_id == first.id));
    assert!(unified.iter().any(|t| t.key.account_id == second.id));

    // One action across both accounts is routed to the right servers.
    let a = app.inbox(first.id)[0].clone();
    let b = app.inbox(second.id)[0].clone();
    let receipt = app
        .service
        .apply(&MailAction::Archive {
            threads: vec![app.key(first.id, &a), app.key(second.id, &b)],
        })
        .unwrap();
    assert_eq!(receipt.affected, 2);
    assert!(wait_until(WAIT, || !app.server_any(EMAIL, &a, "INBOX")
        && !app.server_any(OTHER, &b, "INBOX")));
    app.service.undo(&receipt).unwrap();
    assert!(wait_until(WAIT, || app.server_any(EMAIL, &a, "INBOX")
        && app.server_any(OTHER, &b, "INBOX")));

    // Mail sent from one account to the other arrives there.
    let rx = app.service.subscribe();
    let mut draft = app.service.new_draft(first.id).unwrap();
    draft.to = vec![Address::bare(OTHER)];
    draft.subject = "Between my accounts".into();
    draft.body = "Forwarding this to work.".into();
    app.service.send_draft(&draft).unwrap();
    let arrived = wait_for_event(&rx, WAIT, |e| match e {
        ServiceEvent::NewMail {
            account_id,
            message_ids,
        } if *account_id == second.id => Some(message_ids.clone()),
        _ => None,
    })
    .expect("the other account is notified");
    let message = app
        .store
        .get_message(second.id, &arrived[0])
        .unwrap()
        .unwrap();
    assert_eq!(message.subject, "Between my accounts");
    assert!(message.from.same_mailbox(EMAIL));
    assert!(wait_until(WAIT, || {
        thread_ids(app.store.as_ref(), first.id, "SENT")
            .iter()
            .any(|t| {
                app.store
                    .get_thread(&app.key(first.id, t))
                    .unwrap()
                    .unwrap()
                    .summary
                    .subject
                    == "Between my accounts"
            })
    }));

    // Removing one account leaves the other untouched.
    app.service.remove_account(first.id).unwrap();
    assert_eq!(app.store.list_accounts().unwrap().len(), 1);
    assert!(app.tokens.load(EMAIL).unwrap().is_none());
    assert!(
        !app.mock.has_refresh_token(EMAIL),
        "the token was revoked at the server"
    );
    assert!(app.tokens.load(OTHER).unwrap().is_some());
    assert!(app.inbox(first.id).is_empty());
    assert_eq!(app.inbox(second.id), app.mock.thread_ids(OTHER, "INBOX"));
    assert_eq!(app.service.sync_status(first.id).phase, SyncPhase::Stopped);
    app.service.remove_account(first.id).unwrap(); // idempotent
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

#[test]
fn actions_apply_instantly_reach_the_server_and_undo() {
    let (app, account) = App::ready(60);
    let id = account.id;
    let inbox = app.inbox(id);
    let summaries = list(app.store.as_ref(), id, "INBOX");

    // Archive: the list changes before any network round trip.
    let rx = app.service.subscribe();
    let target = inbox[0].clone();
    let receipt = app
        .service
        .apply(&MailAction::Archive {
            threads: vec![app.key(id, &target)],
        })
        .unwrap();
    assert_eq!(
        (receipt.description.as_str(), receipt.affected),
        ("Archived", 1)
    );
    assert!(!app.inbox(id).contains(&target));
    let changes = wait_for_event(&rx, WAIT, |e| match e {
        ServiceEvent::ThreadsChanged { changes } => Some(changes.clone()),
        _ => None,
    })
    .unwrap();
    assert_eq!(changes.threads_changed.len(), 1);
    assert!(changes.labels_changed.contains(&LabelId::new("INBOX")));
    assert!(wait_until(WAIT, || !app.server_any(EMAIL, &target, "INBOX")));
    app.service.undo(&receipt).unwrap();
    assert!(app.inbox(id).contains(&target));
    assert!(wait_until(WAIT, || app.server_any(EMAIL, &target, "INBOX")
        && app.outbox_empty()));

    // Archiving again is a no-op: nothing queued, nothing to undo.
    let archived = app
        .service
        .apply(&MailAction::Archive {
            threads: vec![app.key(id, &target)],
        })
        .unwrap();
    assert!(wait_until(WAIT, || app.outbox_empty()));
    let noop = app
        .service
        .apply(&MailAction::Archive {
            threads: vec![app.key(id, &target)],
        })
        .unwrap();
    assert_eq!((noop.affected, noop.undo.len()), (0, 0));
    assert!(app.outbox_empty());

    // Trash an archived thread, then undo: it must come back archived.
    let trashed = app
        .service
        .apply(&MailAction::Trash {
            threads: vec![app.key(id, &target)],
        })
        .unwrap();
    assert_eq!(trashed.affected, 1);
    assert!(thread_ids(app.store.as_ref(), id, "TRASH").contains(&target));
    assert!(wait_until(WAIT, || app.server_any(EMAIL, &target, "TRASH")));
    app.service.undo(&trashed).unwrap();
    assert!(wait_until(WAIT, || {
        app.outbox_empty()
            && !app.server_any(EMAIL, &target, "TRASH")
            && !app.server_any(EMAIL, &target, "INBOX")
    }));
    assert!(!app.inbox(id).contains(&target));
    assert!(!thread_ids(app.store.as_ref(), id, "TRASH").contains(&target));
    app.service.undo(&archived).unwrap();

    // Read state over several threads: undo only touches what changed.
    let unread: Vec<&str> = summaries
        .iter()
        .filter(|s| s.unread)
        .map(|s| s.key.thread_id.as_str())
        .take(2)
        .collect();
    let read: Vec<&str> = summaries
        .iter()
        .filter(|s| !s.unread)
        .map(|s| s.key.thread_id.as_str())
        .take(2)
        .collect();
    assert_eq!((unread.len(), read.len()), (2, 2));
    let all: Vec<ThreadKey> = unread.iter().chain(&read).map(|t| app.key(id, t)).collect();
    let marked = app
        .service
        .apply(&MailAction::SetRead {
            threads: all.clone(),
            read: true,
        })
        .unwrap();
    assert_eq!(marked.affected, 2);
    assert!(wait_until(WAIT, || unread
        .iter()
        .all(|t| !app.server_any(EMAIL, t, "UNREAD"))));
    app.service.undo(&marked).unwrap();
    assert!(wait_until(WAIT, || {
        unread.iter().all(|t| app.server_any(EMAIL, t, "UNREAD"))
            && read.iter().all(|t| !app.server_any(EMAIL, t, "UNREAD"))
    }));

    // Star marks only the newest message; unstar clears the thread.
    let multi = summaries
        .iter()
        .find(|s| s.message_count >= 2 && !s.starred)
        .expect("the seed has a conversation")
        .key
        .clone();
    let starred = app
        .service
        .apply(&MailAction::SetStarred {
            threads: vec![multi.clone()],
            starred: true,
        })
        .unwrap();
    assert_eq!(starred.affected, 1);
    assert!(
        app.store
            .get_thread(&multi)
            .unwrap()
            .unwrap()
            .summary
            .starred
    );
    assert!(wait_until(WAIT, || app.server_any(
        EMAIL,
        multi.thread_id.as_str(),
        "STARRED"
    )));
    let server = app.mock.thread(EMAIL, multi.thread_id.as_str());
    assert!(server.last().unwrap().has_label("STARRED"));
    assert_eq!(server.iter().filter(|m| m.has_label("STARRED")).count(), 1);
    app.service.undo(&starred).unwrap();
    assert!(wait_until(WAIT, || !app.server_any(
        EMAIL,
        multi.thread_id.as_str(),
        "STARRED"
    )));

    // Labels: add, move, spam.
    let work = app
        .store
        .list_labels(id)
        .unwrap()
        .into_iter()
        .find(|l| l.name == "Follow up")
        .unwrap();
    let plain = summaries
        .iter()
        .find(|s| !s.has_label(work.id.as_str()))
        .unwrap()
        .key
        .clone();
    let thread = plain.thread_id.as_str();
    let labelled = app
        .service
        .apply(&MailAction::ModifyLabels {
            threads: vec![plain.clone()],
            delta: LabelDelta {
                add: vec![work.id.clone()],
                remove: vec![],
            },
        })
        .unwrap();
    assert!(thread_ids(app.store.as_ref(), id, work.id.as_str()).contains(&thread.to_owned()));
    assert!(wait_until(WAIT, || app.server_any(
        EMAIL,
        thread,
        work.id.as_str()
    )));
    app.service.undo(&labelled).unwrap();
    assert!(wait_until(WAIT, || !app.server_any(
        EMAIL,
        thread,
        work.id.as_str()
    )));

    let moved = app
        .service
        .apply(&MailAction::Move {
            threads: vec![plain.clone()],
            from: Some(LabelId::new("INBOX")),
            to: work.id.clone(),
        })
        .unwrap();
    assert!(wait_until(WAIT, || app.server_any(
        EMAIL,
        thread,
        work.id.as_str()
    ) && !app
        .server_any(EMAIL, thread, "INBOX")));
    app.service.undo(&moved).unwrap();
    assert!(wait_until(WAIT, || !app.server_any(
        EMAIL,
        thread,
        work.id.as_str()
    ) && app
        .server_any(EMAIL, thread, "INBOX")));

    let spam = app
        .service
        .apply(&MailAction::MarkSpam {
            threads: vec![plain.clone()],
        })
        .unwrap();
    assert!(thread_ids(app.store.as_ref(), id, "SPAM").contains(&thread.to_owned()));
    assert!(!app.inbox(id).contains(&thread.to_owned()));
    assert!(wait_until(WAIT, || app.server_any(EMAIL, thread, "SPAM")));
    app.service.undo(&spam).unwrap();
    assert!(wait_until(WAIT, || app.outbox_empty()
        && !app.server_any(EMAIL, thread, "SPAM")
        && app.server_any(EMAIL, thread, "INBOX")));

    // After all that, cache and server agree.
    app.service.sync_now(Some(id));
    assert!(wait_until(WAIT, || app.inbox(id)
        == app.mock.thread_ids(EMAIL, "INBOX")));
    assert_eq!(app.service.sync_status(id).pending_mutations, 0);
}

#[test]
fn refused_changes_are_reported_reverted_and_dismissable() {
    let (app, account) = App::ready(20);
    let id = account.id;
    let thread = app.inbox(id)[0].clone();
    let rx = app.service.subscribe();
    // A label that was deleted on another device a moment ago.
    let ghost = app.mock.create_label(EMAIL, "Ghost");
    app.service.sync_now(Some(id));
    assert!(wait_until(WAIT, || app
        .store
        .get_label(id, &LabelId::new(ghost.clone()))
        .unwrap()
        .is_some()));
    app.mock.delete_label(EMAIL, &ghost);

    app.service
        .apply(&MailAction::ModifyLabels {
            threads: vec![app.key(id, &thread)],
            delta: LabelDelta {
                add: vec![LabelId::new(ghost.clone())],
                remove: vec![],
            },
        })
        .unwrap();
    let (mutation, message) = wait_for_event(&rx, WAIT, |e| match e {
        ServiceEvent::MutationFailed {
            mutation_id,
            message,
            ..
        } => Some((*mutation_id, message.clone())),
        _ => None,
    })
    .expect("the failure is surfaced");
    assert!(message.starts_with("Could not update labels"), "{message}");
    // The optimistic label is rolled back by reconciliation.
    assert!(wait_until(WAIT, || {
        !app.store
            .get_thread(&app.key(id, &thread))
            .unwrap()
            .unwrap()
            .summary
            .has_label(&ghost)
    }));
    let outbox = app.store.list_mutations(AccountScope::All).unwrap();
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0].state, MutationState::Failed);
    assert!(app.service.cancel_mutation(mutation).unwrap());
    assert!(!app.service.cancel_mutation(mutation).unwrap());
    assert!(app.outbox_empty());
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

#[test]
fn threads_bodies_attachments_and_remote_search() {
    let app = App::new(150, |config| {
        config.sync.initial_sync_threads = 30;
        config.sync.backfill = rumomail_core::syncpolicy::BackfillPolicy::Conversations(100);
        config.sync.page_size = 20;
    });
    let account = app.sign_in(EMAIL);
    let id = account.id;
    app.wait_synced(id);

    // Opening an older thread fetches its bodies on demand.
    let old = list(app.store.as_ref(), id, "ROMAIL_ALL")
        .into_iter()
        .rev()
        .map(|t| t.key)
        .find(|key| !app.store.messages_missing_body(key).unwrap().is_empty())
        .expect("only the newest inbox threads have bodies prefetched");
    let rx = app.service.subscribe();
    let detail = app.service.load_thread(&old).unwrap();
    assert!(detail.messages.iter().all(|m| m.body.is_some()));
    assert!(app.store.messages_missing_body(&old).unwrap().is_empty());
    let loaded = drain(&rx)
        .into_iter()
        .filter(|e| matches!(e, ServiceEvent::BodyLoaded { thread_id, .. } if *thread_id == old.thread_id))
        .count();
    assert_eq!(loaded, detail.messages.len());
    // Second open: served from the cache, no network.
    app.mock.clear_requests();
    app.service.load_thread(&old).unwrap();
    assert_eq!(app.mock.request_count("/messages/"), 0);

    // A thread that is not cached at all (older than the sync cap).
    let uncached = app
        .mock
        .thread_ids(EMAIL, "INBOX")
        .into_iter()
        .find(|t| app.store.get_thread(&app.key(id, t)).unwrap().is_none())
        .expect("the cap leaves older threads on the server");
    let fetched = app.service.load_thread(&app.key(id, &uncached)).unwrap();
    assert_eq!(
        fetched.messages.len(),
        app.mock.thread(EMAIL, &uncached).len()
    );
    assert!(fetched.messages.iter().all(|m| m.body.is_some()));
    assert!(matches!(
        app.service.load_thread(&app.key(id, "0000nope")),
        Err(Error::NotFound(_))
    ));

    // Hostile HTML is rendered as inert text.
    let (_, spam) = app.mock.deliver(
        EMAIL,
        IncomingMail::new(Address::new("Prize Dept", "win@lottery-claims.example"), "You won", "")
            .html_only(
                "<html><body><h2>Congratulations!</h2><script>alert('x')</script>\
                 <p onclick=\"steal()\">Click <a href=\"http://lottery-claims.example/claim\">https://your-bank.example/login</a> \
                 or <a href=\"javascript:alert(1)\">here</a>.</p>\
                 <img src=\"http://lottery-claims.example/track.gif\" width=\"1\" height=\"1\">\
                 <img src=\"https://lottery-claims.example/banner.png\" alt=\"Banner\">\
                 <iframe src=\"http://evil.example\"></iframe><form action=\"http://evil.example\"><input name=\"pw\"></form>\
                 </body></html>",
            ),
    );
    app.service.sync_now(Some(id));
    assert!(wait_until(WAIT, || app
        .store
        .get_thread(&app.key(id, &spam))
        .unwrap()
        .is_some()));
    let detail = app.service.load_thread(&app.key(id, &spam)).unwrap();
    let rendered = app
        .service
        .render_body(detail.messages[0].body.as_ref().unwrap());
    let text = rendered.to_plain_text();
    assert!(text.contains("Congratulations!"));
    assert!(
        !text.contains("alert") && !text.contains("steal") && !text.contains("evil.example"),
        "{text}"
    );
    assert!(rendered.blocked_remote_images >= 1);
    assert!(
        rendered
            .blocks
            .iter()
            .any(|b| matches!(b, BodyBlock::Heading { level: 2, .. }))
    );
    let links: Vec<String> = rendered
        .blocks
        .iter()
        .flat_map(|b| match b {
            BodyBlock::Paragraph { spans } | BodyBlock::Heading { spans, .. } => spans.clone(),
            _ => Vec::new(),
        })
        .filter_map(|s| s.link)
        .collect();
    assert_eq!(
        links
            .iter()
            .filter(|l| l.starts_with("http://lottery-claims.example/claim"))
            .count(),
        links.len()
    );
    assert!(!links.is_empty());
    assert!(
        text.contains("lottery-claims.example/claim"),
        "the real target of a disguised link is shown: {text}"
    );

    // Attachments: fetched on demand into the attachment directory under
    // a safe name, then served from disk.
    let payload: Vec<u8> = (0..30_000u32).map(|i| (i % 253) as u8).collect();
    let (message, thread) = app.mock.deliver(
        EMAIL,
        IncomingMail::new(sender(), "Files", "two files")
            .attach(MockFile::new(
                "../../../etc/evil report.pdf",
                "application/pdf",
                payload.clone(),
            ))
            .attach(MockFile::new("tiny.txt", "text/plain", b"hello".to_vec())),
    );
    app.service.sync_now(Some(id));
    assert!(wait_until(WAIT, || app
        .store
        .get_thread(&app.key(id, &thread))
        .unwrap()
        .is_some()));
    let message_id = MessageId::new(message);
    let parts = app
        .store
        .get_message(id, &message_id)
        .unwrap()
        .unwrap()
        .attachments;
    assert_eq!(parts.len(), 2);
    let cancel = CancelToken::new();
    let path = app
        .service
        .fetch_attachment(id, &message_id, &parts[0].part_id, &cancel)
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), payload);
    let root = app.config.paths.attachments_dir();
    assert!(path.starts_with(&root), "{path:?} escapes {root:?}");
    let name = path.file_name().unwrap().to_str().unwrap();
    assert!(
        name.ends_with("evil report.pdf") && !name.contains('/') && !name.starts_with('.'),
        "{name}"
    );
    assert!(
        !path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    );
    app.mock.clear_requests();
    assert_eq!(
        app.service
            .fetch_attachment(id, &message_id, &parts[0].part_id, &cancel)
            .unwrap(),
        path
    );
    assert!(
        app.mock.requests().is_empty(),
        "second open comes from disk"
    );
    let tiny = app
        .service
        .fetch_attachment(id, &message_id, &parts[1].part_id, &cancel)
        .unwrap();
    assert_eq!(std::fs::read(tiny).unwrap(), b"hello");
    assert!(matches!(
        app.service
            .fetch_attachment(id, &message_id, "9.9", &cancel),
        Err(Error::NotFound(_))
    ));
    cancel.cancel();
    assert!(matches!(
        app.service
            .fetch_attachment(id, &message_id, &parts[0].part_id, &cancel),
        Err(Error::Cancelled)
    ));

    // An attachment of a message known only by metadata.
    let with_file = app.mock.messages(EMAIL).into_iter().rev().find(|m| {
        !m.attachments.is_empty()
            && m.attachments[0].2.len() > 200
            && app
                .store
                .get_message(id, &MessageId::new(m.id.clone()))
                .unwrap()
                .is_some_and(|c| c.attachments.is_empty())
    });
    if let Some(remote) = with_file {
        let path = app
            .service
            .fetch_attachment(
                id,
                &MessageId::new(remote.id.clone()),
                "1",
                &CancelToken::new(),
            )
            .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), remote.attachments[0].2);
    }

    // Remote search reaches mail beyond the local cap and caches the hits.
    let before = app.store.stats().unwrap().threads;
    let (page, next) = app
        .service
        .search_remote(id, "from:parcelway", &PageRequest::top(5), None)
        .unwrap();
    assert!(!page.threads.is_empty() && page.threads.len() <= 5);
    assert!(
        page.threads
            .windows(2)
            .all(|w| w[0].last_date >= w[1].last_date)
    );
    assert!(
        page.threads
            .iter()
            .all(|t| t.participants.iter().any(|p| p.email.contains("parcelway")))
    );
    let total = app
        .mock
        .messages(EMAIL)
        .iter()
        .filter(|m| m.from.email.contains("parcelway") && !m.has_label("TRASH"))
        .count();
    if total > 5 {
        let (more, _) = app
            .service
            .search_remote(id, "from:parcelway", &PageRequest::top(5), next.as_deref())
            .unwrap();
        assert!(!more.threads.is_empty());
        assert!(
            more.threads
                .iter()
                .all(|t| !page.threads.iter().any(|p| p.key == t.key))
        );
    } else {
        assert!(next.is_none());
    }
    assert!(
        app.store.stats().unwrap().threads > before,
        "hits are cached for the list and reader"
    );
    let local = app
        .store
        .list_threads(
            &ThreadQuery::new(
                AccountScope::One(id),
                MailboxView::Search("from:parcelway".into()),
            ),
            &PageRequest::top(100),
        )
        .unwrap();
    assert!(local.threads.len() >= page.threads.len());
    assert!(
        app.service
            .search_remote(id, "   ", &PageRequest::top(5), None)
            .unwrap()
            .0
            .threads
            .is_empty()
    );
}

// ---------------------------------------------------------------------------
// Labels
// ---------------------------------------------------------------------------

#[test]
fn labels_can_be_created_renamed_and_deleted() {
    // With the workers running, label edits are instant locally and reach
    // Gmail on their own. (`tests/labels.rs` covers the offline paths.)
    let (app, account) = App::ready(20);
    let id = account.id;
    let rx = app.service.subscribe();
    let spec = |name: &str| LabelSpec {
        name: name.into(),
        color: None,
        show_in_sidebar: true,
    };

    let label = app.service.create_label(id, &spec("Clients")).unwrap();
    assert_eq!((label.name.as_str(), label.threads_total), ("Clients", 0));
    assert!(label.id.is_local());
    // Apply it right away, before Gmail has answered.
    let thread = app.inbox(id)[0].clone();
    app.service
        .apply(&MailAction::ModifyLabels {
            threads: vec![app.key(id, &thread)],
            delta: LabelDelta {
                add: vec![label.id.clone()],
                remove: vec![],
            },
        })
        .unwrap();
    let remote = wait_for_event(&rx, WAIT, |e| match e {
        ServiceEvent::LabelIdAssigned {
            local_id, label_id, ..
        } if *local_id == label.id => Some(label_id.clone()),
        ServiceEvent::MutationFailed { message, .. } => panic!("label failed: {message}"),
        _ => None,
    })
    .expect("LabelIdAssigned");
    assert!(
        app.mock
            .labels(EMAIL)
            .iter()
            .any(|(lid, name)| *lid == remote.as_str() && name == "Clients")
    );
    assert!(matches!(
        app.service.create_label(id, &spec("  ")),
        Err(Error::Invalid(_))
    ));
    assert!(
        matches!(
            app.service.create_label(id, &spec("Clients")),
            Err(Error::Invalid(_))
        ),
        "duplicate names are refused before anything is queued"
    );
    assert!(wait_until(WAIT, || app.server_any(
        EMAIL,
        &thread,
        remote.as_str()
    )));
    assert_eq!(
        app.store
            .get_label(id, &remote)
            .unwrap()
            .unwrap()
            .threads_total,
        1
    );

    let renamed = app
        .service
        .update_label(id, &remote, &spec("Clients/Active"))
        .unwrap();
    assert_eq!(
        (renamed.name.as_str(), renamed.threads_total),
        ("Clients/Active", 1)
    );
    assert!(wait_until(WAIT, || {
        app.mock
            .labels(EMAIL)
            .iter()
            .any(|(_, name)| name == "Clients/Active")
    }));

    app.service.delete_label(id, &remote).unwrap();
    assert!(app.store.get_label(id, &remote).unwrap().is_none());
    assert!(
        !app.store
            .get_thread(&app.key(id, &thread))
            .unwrap()
            .unwrap()
            .summary
            .has_label(remote.as_str())
    );
    assert!(wait_until(WAIT, || {
        !app.mock
            .labels(EMAIL)
            .iter()
            .any(|(lid, _)| *lid == remote.as_str())
    }));
    assert!(!app.server_any(EMAIL, &thread, remote.as_str()));
    app.service.delete_label(id, &remote).unwrap(); // already gone
    // The next sync does not resurrect it.
    app.service.sync_now(Some(id));
    std::thread::sleep(Duration::from_millis(300));
    assert!(app.store.get_label(id, &remote).unwrap().is_none());
    assert!(wait_until(WAIT, || app.outbox_empty()));
}

// ---------------------------------------------------------------------------
// Composing
// ---------------------------------------------------------------------------

#[test]
fn drafts_follow_the_composer_to_the_server() {
    let (app, account) = App::ready(0);
    let id = account.id;
    let mut with_signature = account.clone();
    with_signature.signature = "Alex Morgan\nNorthwind".into();
    app.service.update_account(&with_signature).unwrap();

    let rx = app.service.subscribe();
    let mut draft = app.service.new_draft(id).unwrap();
    assert!(draft.id.is_local());
    assert_eq!(draft.body, "\n\n-- \nAlex Morgan\nNorthwind");
    assert!(
        drain(&rx)
            .iter()
            .any(|e| matches!(e, ServiceEvent::DraftsChanged { .. }))
    );
    // An untouched compose window uploads nothing.
    app.service.save_draft(&draft).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(app.mock.drafts(EMAIL).is_empty());

    // Typing: every keystroke saves locally; uploads are coalesced.
    draft.to = vec![Address::new("Grace Okafor", "grace.okafor@example.org")];
    draft.subject = "Weekend".into();
    for text in [
        "Are",
        "Are you",
        "Are you around",
        "Are you around on Saturday?",
    ] {
        draft.body = format!("{text}\n\n-- \nAlex Morgan\nNorthwind");
        app.service.save_draft(&draft).unwrap();
    }
    assert!(wait_until(WAIT, || app.mock.drafts(EMAIL).len() == 1
        && app.outbox_empty()));
    let uploads = app
        .mock
        .requests()
        .iter()
        .filter(|r| r.path.contains("/drafts") && r.method != "GET")
        .count();
    assert!(uploads <= 2, "four saves became {uploads} uploads");
    assert!(
        app.mock.drafts(EMAIL)[0]
            .1
            .plain
            .as_deref()
            .unwrap()
            .starts_with("Are you around on Saturday?")
    );

    // The local draft got Gmail's id; the composer may keep using the old one.
    let stored = app.store.list_drafts(AccountScope::One(id)).unwrap();
    assert_eq!(stored.len(), 1);
    assert!(!stored[0].id.is_local());
    assert_eq!(stored[0].id.as_str(), app.mock.drafts(EMAIL)[0].0);
    draft.body = "Changed my mind, Sunday?".into();
    app.service.save_draft(&draft).unwrap(); // still carries the local id
    assert!(wait_until(WAIT, || {
        app.mock.drafts(EMAIL).first().is_some_and(|d| {
            d.1.plain
                .as_deref()
                .is_some_and(|p| p.starts_with("Changed my mind"))
        })
    }));
    assert_eq!(app.mock.drafts(EMAIL).len(), 1);
    assert_eq!(
        app.store.list_drafts(AccountScope::One(id)).unwrap().len(),
        1
    );
    // It appears in the Drafts view like any other thread.
    app.service.sync_now(Some(id));
    assert!(wait_until(WAIT, || thread_ids(
        app.store.as_ref(),
        id,
        "DRAFT"
    )
    .len()
        == 1));

    // Discarding removes it everywhere.
    app.service.discard_draft(id, &draft.id).unwrap();
    assert!(app.store.list_drafts(AccountScope::All).unwrap().is_empty());
    assert!(wait_until(WAIT, || app.mock.drafts(EMAIL).is_empty()
        && app.outbox_empty()));
    app.service.sync_now(Some(id));
    assert!(wait_until(WAIT, || thread_ids(
        app.store.as_ref(),
        id,
        "DRAFT"
    )
    .is_empty()));

    // Discarding a draft that never left the machine needs no server call.
    let scratch = app.service.new_draft(id).unwrap();
    app.mock.clear_requests();
    app.service.discard_draft(id, &scratch.id).unwrap();
    assert!(app.outbox_empty());
    assert_eq!(app.mock.request_count("/drafts"), 0);
}

#[test]
fn replies_forwards_and_sending() {
    let app = App::new(0, |config| config.sync.undo_send_secs = 1);
    let account = app.sign_in(EMAIL);
    let id = account.id;
    app.wait_synced(id);

    let mut incoming =
        IncomingMail::new(sender(), "Offsite agenda", "Here is the plan.\nThoughts?");
    incoming.to = vec![
        Address::new(NAME, EMAIL),
        Address::bare("marcus@northwind.example"),
    ];
    incoming.cc = vec![Address::new(
        "Sofia Lindqvist",
        "sofia.lindqvist@northwind.example",
    )];
    let (message, thread) = app.mock.deliver(EMAIL, incoming);
    app.service.sync_now(Some(id));
    let thread_key = app.key(id, &thread);
    assert!(wait_until(WAIT, || app
        .store
        .get_thread(&thread_key)
        .unwrap()
        .is_some()));
    let message = MessageId::new(message);
    let original = app.store.get_message(id, &message).unwrap().unwrap();
    let original_id = original.rfc822_message_id.clone().unwrap();

    // Reply: to the sender only.
    let reply = app
        .service
        .new_reply(&thread_key, &message, ComposeMode::Reply)
        .unwrap();
    assert_eq!(reply.to, vec![sender()]);
    assert!(reply.cc.is_empty());
    assert_eq!(reply.subject, "Re: Offsite agenda");
    assert_eq!(
        reply.thread_id.as_ref().map(|t| t.as_str()),
        Some(thread.as_str())
    );
    assert_eq!(reply.in_reply_to.as_deref(), Some(original_id.as_str()));
    assert_eq!(reply.references, vec![original_id.clone()]);
    let quoted = reply.quoted.clone().unwrap();
    assert!(
        quoted.contains("Priya Raman") && quoted.contains("wrote:"),
        "{quoted}"
    );
    assert!(
        quoted.ends_with("> Here is the plan.\n> Thoughts?"),
        "{quoted}"
    );
    // Uploaded and synced back, it is part of the conversation. Discarding
    // takes it out at once, before the server is asked.
    app.service.save_draft(&reply).unwrap();
    let messages = || {
        let thread = app.store.get_thread(&thread_key).unwrap().unwrap();
        thread.messages.len()
    };
    assert!(wait_until(WAIT, || !app.mock.drafts(EMAIL).is_empty()
        && app.outbox_empty()));
    app.service.sync_now(Some(id));
    assert!(wait_until(WAIT, || messages() == 2));
    app.service.discard_draft(id, &reply.id).unwrap();
    assert_eq!(messages(), 1);
    assert!(wait_until(WAIT, || app.mock.drafts(EMAIL).is_empty()
        && app.outbox_empty()));

    // Forward: new conversation, original quoted with its headers.
    let forward = app
        .service
        .new_reply(&thread_key, &message, ComposeMode::Forward)
        .unwrap();
    assert!(forward.to.is_empty() && forward.thread_id.is_none());
    assert_eq!(forward.subject, "Fwd: Offsite agenda");
    let block = forward.quoted.clone().unwrap();
    assert!(block.starts_with("---------- Forwarded message ---------\nFrom: \"Priya Raman\" <priya.raman@northwind.example>"));
    assert!(
        block.contains("Subject: Offsite agenda")
            && block.ends_with("Here is the plan.\nThoughts?")
    );
    app.service.discard_draft(id, &forward.id).unwrap();

    // Reply all: everyone else, never myself.
    let mut all = app
        .service
        .new_reply(&thread_key, &message, ComposeMode::ReplyAll)
        .unwrap();
    assert_eq!(all.to, vec![sender()]);
    let cc: Vec<&str> = all.cc.iter().map(|a| a.email.as_str()).collect();
    assert_eq!(
        cc,
        vec![
            "marcus@northwind.example",
            "sofia.lindqvist@northwind.example"
        ]
    );
    all.body = "Looks good to me.".into();

    // Validation happens before anything is queued.
    let mut invalid = all.clone();
    invalid.to.clear();
    invalid.cc.clear();
    assert!(
        matches!(app.service.send_draft(&invalid), Err(Error::Invalid(m)) if m.contains("recipient"))
    );
    let mut invalid = all.clone();
    invalid.to = vec![Address::bare("priya at northwind")];
    assert!(
        matches!(app.service.send_draft(&invalid), Err(Error::Invalid(m)) if m.contains("priya at northwind"))
    );
    let mut invalid = all.clone();
    invalid.attachments = vec![DraftAttachment {
        path: "/nonexistent/agenda.pdf".into(),
        filename: "agenda.pdf".into(),
        mime_type: "application/pdf".into(),
        size: 1,
    }];
    assert!(
        matches!(app.service.send_draft(&invalid), Err(Error::Invalid(m)) if m.contains("agenda.pdf"))
    );
    assert!(app.outbox_empty());

    // Send, then change my mind inside the undo window.
    let receipt = app.service.send_draft(&all).unwrap();
    assert!(receipt.sends_at > Timestamp::now().plus(Duration::from_millis(500)));
    assert!(app.service.undo_send(&receipt).unwrap());
    assert!(!app.service.undo_send(&receipt).unwrap());
    std::thread::sleep(Duration::from_millis(1400));
    assert_eq!(
        app.mock.thread(EMAIL, &thread).len(),
        1,
        "nothing left the outbox"
    );
    assert!(app.outbox_empty());
    let kept = app.store.list_drafts(AccountScope::One(id)).unwrap();
    assert_eq!(kept.len(), 1, "the draft is still there to edit");
    assert_eq!(kept[0].body, "Looks good to me.");

    // Send for real: not before the window ends, then promptly.
    let rx = app.service.subscribe();
    let started = std::time::Instant::now();
    let receipt = app.service.send_draft(&kept[0]).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        app.mock.thread(EMAIL, &thread).len(),
        1,
        "still inside the undo window"
    );
    let sent_id = wait_for_event(&rx, WAIT, |e| match e {
        ServiceEvent::MessageSent {
            draft_id,
            message_id,
            ..
        } if *draft_id == receipt.draft_id => Some(message_id.clone()),
        ServiceEvent::MutationFailed { message, .. } => panic!("send failed: {message}"),
        _ => None,
    })
    .expect("MessageSent");
    assert!(started.elapsed() >= Duration::from_millis(950));
    assert!(
        !app.service.undo_send(&receipt).unwrap(),
        "too late to undo"
    );

    let server = app.mock.thread(EMAIL, &thread);
    assert_eq!(server.len(), 2);
    let sent = &server[1];
    assert_eq!(sent.id, sent_id.as_str());
    assert!(sent.has_label("SENT"));
    assert_eq!(sent.subject, "Re: Offsite agenda");
    assert_eq!(sent.in_reply_to.as_deref(), Some(original_id.as_str()));
    assert_eq!(sent.references, vec![original_id]);
    assert_eq!(sent.to, vec![sender()]);
    assert_eq!(sent.cc.len(), 2);
    let text = sent.plain.clone().unwrap();
    assert!(
        text.starts_with("Looks good to me.\n\nOn ") && text.trim_end().ends_with("> Thoughts?"),
        "{text}"
    );
    assert!(app.mock.drafts(EMAIL).is_empty());

    // Locally the draft is gone and the conversation shows the reply.
    assert!(app.store.list_drafts(AccountScope::All).unwrap().is_empty());
    assert!(wait_until(WAIT, || app
        .store
        .get_thread(&thread_key)
        .unwrap()
        .unwrap()
        .summary
        .message_count
        == 2));
    let cached = app.store.get_thread(&thread_key).unwrap().unwrap();
    assert!(cached.messages[1].message.is_sent() && cached.messages[1].body.is_some());
    assert!(thread_ids(app.store.as_ref(), id, "SENT").contains(&thread));
    // Contacts learned from sent mail rank first in autocomplete.
    let suggestions = app
        .store
        .suggest_contacts(AccountScope::All, "pri", 5)
        .unwrap();
    assert_eq!(suggestions[0].email, "priya.raman@northwind.example");
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

#[test]
fn restart_reauthentication_and_shutdown() {
    let (app, account) = App::ready(30);
    let id = account.id;
    app.service.shutdown();
    assert_eq!(app.service.sync_status(id).phase, SyncPhase::Stopped);

    // "Restart": a new service over the same cache and token store picks
    // up with an incremental sync; no browser, no full download.
    let (_, while_closed) = app.mock.deliver(
        EMAIL,
        IncomingMail::new(sender(), "While the app was closed", "hi"),
    );
    app.mock.clear_requests();
    let service = GmailService::new(app.store.clone(), app.config.clone(), app.tokens.clone());
    service.set_tuning(fast_tuning());
    let rx = service.subscribe();
    service.start().unwrap();
    assert!(wait_until(WAIT, || app.inbox(id).first() == Some(&while_closed)));
    assert_eq!(app.mock.request_count("/threads$"), 0);
    assert_eq!(app.mock.request_count("/o/oauth2"), 0);
    assert!(
        wait_for_event(&rx, WAIT, |e| matches!(e, ServiceEvent::NewMail { .. })
            .then_some(()))
        .is_some()
    );

    // The refresh token dies (password change, access removed).
    app.mock.revoke_tokens(EMAIL);
    service.sync_now(Some(id));
    assert!(wait_until(WAIT, || !app
        .store
        .get_account(id)
        .unwrap()
        .unwrap()
        .authenticated));
    assert_eq!(service.sync_status(id).phase, SyncPhase::AuthRequired);
    assert!(
        wait_for_event(&rx, WAIT, |e| matches!(e, ServiceEvent::AccountsChanged)
            .then_some(()))
        .is_some()
    );
    // The cache stays readable and actions still queue.
    let thread = app.inbox(id)[0].clone();
    service
        .apply(&MailAction::Archive {
            threads: vec![app.key(id, &thread)],
        })
        .unwrap();
    assert!(!app.inbox(id).contains(&thread));
    assert!(app.server_any(EMAIL, &thread, "INBOX"));

    // Signing in again resumes sync and flushes what was queued.
    let flow = service.begin_add_account().unwrap();
    app.mock.approve(&flow.authorize_url, EMAIL).unwrap();
    let again = wait_for_event(&rx, WAIT, |e| match e {
        ServiceEvent::AccountAdded { account, .. } => Some(account.clone()),
        _ => None,
    })
    .unwrap();
    assert_eq!(again.id, id);
    assert!(app.store.get_account(id).unwrap().unwrap().authenticated);
    assert!(wait_until(WAIT, || !app.server_any(EMAIL, &thread, "INBOX")));
    let (_, later) = app
        .mock
        .deliver(EMAIL, IncomingMail::new(sender(), "Back online", "hi"));
    assert!(wait_until(WAIT, || app.inbox(id).first() == Some(&later)));

    // Shutdown is prompt and final.
    let started = std::time::Instant::now();
    service.shutdown();
    assert!(started.elapsed() < Duration::from_secs(4));
    app.mock.clear_requests();
    std::thread::sleep(Duration::from_millis(1300)); // longer than the poll interval
    assert!(app.mock.requests().is_empty());
    assert_eq!(service.sync_status(id).phase, SyncPhase::Stopped);
}

#[test]
fn demo_data_set_has_two_usable_accounts() {
    let mock = MockGmail::start().unwrap();
    let accounts = mock.seed_demo(120);
    assert_eq!(accounts.len(), 2);
    let dir = tempfile::tempdir().unwrap();
    let config = app_config(&mock, dir.path());
    let store = Arc::new(MemoryStore::new());
    let service = GmailService::new(store.clone(), config, Arc::new(MemoryTokenStore::new()));
    service.start().unwrap();
    let rx = service.subscribe();
    // With several mailboxes and no hint the consent page is an account
    // chooser; the demo queues the account each flow should pick.
    for (email, name) in &accounts {
        mock.queue_login(email);
        let flow = service.begin_add_account().unwrap();
        let page = Http::new()
            .send(Method::Get, &flow.authorize_url, None, Payload::None)
            .unwrap();
        assert!(page.is_success());
        let account = wait_for_event(&rx, WAIT, |e| match e {
            ServiceEvent::AccountAdded { account, .. } => Some(account.clone()),
            _ => None,
        })
        .unwrap();
        assert_eq!((&account.email, &account.display_name), (email, name));
    }
    let flow = service.begin_add_account().unwrap();
    let chooser = Http::new()
        .send(Method::Get, &flow.authorize_url, None, Payload::None)
        .unwrap();
    let html = String::from_utf8(chooser.body).unwrap();
    assert!(html.contains("Choose a demo account") && html.contains(&accounts[1].0));
    service.cancel_add_account(flow.flow_id);

    let ids: Vec<AccountId> = store
        .list_accounts()
        .unwrap()
        .iter()
        .map(|a| a.id)
        .collect();
    assert!(wait_until(Duration::from_secs(40), || {
        ids.iter()
            .all(|id| store.sync_state(*id).unwrap().initial_sync_done)
    }));
    for (id, (email, _)) in ids.iter().zip(&accounts) {
        assert_eq!(
            thread_ids(store.as_ref(), *id, "INBOX"),
            mock.thread_ids(email, "INBOX")
        );
        assert!(
            store
                .list_labels(*id)
                .unwrap()
                .iter()
                .any(|l| l.name == "Work")
        );
    }
    // The two mailboxes are not copies of each other.
    let subjects = |id: AccountId| -> Vec<String> {
        list(store.as_ref(), id, "INBOX")
            .into_iter()
            .map(|t| t.subject)
            .collect()
    };
    assert_ne!(subjects(ids[0]), subjects(ids[1]));
    service.shutdown();
}

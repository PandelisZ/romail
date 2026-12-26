//! Two computers with real mail stores and one account.

use crate::device::Device;
use crate::engine::{Collection, Edit, Key, Local, Report, State, has_pending, sync};
use crate::engine_tests::Server;
use crate::settings::{PREFERENCES, Sections, Settings, sections, set_section};
use parking_lot::Mutex;
use rumomail_core::account::{
    Connection, MailProvider, ServerEndpoint, ServerSettings, password_secret_name,
};
use rumomail_core::backend::RemoteLabel;
use rumomail_core::channels::{ChannelSpec, FiledBy};
use rumomail_core::config::AppConfig;
use rumomail_core::identity::Identity;
use rumomail_core::ids::DraftId;
use rumomail_core::mcp::{MemorySecretStore, SecretStore};
use rumomail_core::model::Draft;
use rumomail_core::model::{Account, LabelColor, LabelKind, LabelPrefs, NewAccount};
use rumomail_core::notify::NotifyRule;
use rumomail_core::query::AccountScope;
use rumomail_core::service::MailService;
use rumomail_core::shared::SharedLabelSpec;
use rumomail_core::store::{MailStore, RemoteBatch};
use rumomail_core::{Label, LabelId, Result, ThreadKey, Timestamp};
use rumomail_gmail::{GmailService, MemoryTokenStore};
use rumomail_store::SqliteStore;
use rumomail_store::testkit::message;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::sync::Arc;

const ADA: &str = "ada@example.com";

#[derive(Default)]
struct Config {
    config: Mutex<AppConfig>,
    density: Mutex<Option<String>>,
}

impl Settings for Config {
    fn read(&self) -> Result<Sections> {
        let mut all = sections(&self.config.lock())?;
        let density = self.density.lock().clone();
        all.insert(PREFERENCES.into(), json!({ "density": density }));
        Ok(all)
    }

    fn write(&self, new: &Sections, _was: &Sections) -> Result<Sections> {
        let mut taken = Vec::new();
        for (name, value) in new {
            if name == PREFERENCES {
                *self.density.lock() = value["density"].as_str().map(str::to_owned);
            } else if set_section(&mut self.config.lock(), name, value).is_err() {
                continue;
            }
            taken.push(name);
        }
        let mut now = self.read()?;
        now.retain(|name, _| taken.contains(&name));
        Ok(now)
    }
}

struct Computer {
    device: Device,
    store: Arc<SqliteStore>,
    config: Arc<Config>,
    secrets: Arc<MemorySecretStore>,
    state: RefCell<State>,
    _dir: tempfile::TempDir,
}

impl Computer {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let config = Arc::new(Config::default());
        let secrets = Arc::new(MemorySecretStore::default());
        let service = GmailService::new(
            store.clone(),
            AppConfig::default(),
            Arc::new(MemoryTokenStore::new()),
        );
        Self {
            device: Device {
                store: store.clone(),
                service: Arc::new(service),
                secrets: secrets.clone(),
                settings: config.clone(),
                config: dir.path().join("config.toml"),
                themes: dir.path().join("themes"),
            },
            store,
            config,
            secrets,
            state: RefCell::default(),
            _dir: dir,
        }
    }

    fn sync(&self, server: &Server) -> Report {
        let mut state = self.state.borrow_mut();
        sync(&self.device, server, &mut state, &|_| Ok(())).unwrap()
    }

    fn service(&self) -> &dyn MailService {
        self.device.service.as_ref()
    }

    fn add_account(&self, email: &str, connection: Connection) -> Account {
        self.store
            .insert_account(&NewAccount {
                email: email.into(),
                display_name: "Ada".into(),
                connection,
            })
            .unwrap()
    }

    fn account(&self, email: &str) -> Account {
        self.store.find_account_by_email(email).unwrap().unwrap()
    }

    /// Labels as the mail server lists them, under ids of its own.
    fn labels(&self, email: &str, names: &[&str]) {
        let account = self.account(email).id;
        let labels: Vec<RemoteLabel> = names
            .iter()
            .enumerate()
            .map(|(n, name)| RemoteLabel {
                id: LabelId::new(format!("{self:p}-{n}")),
                name: (*name).into(),
                kind: LabelKind::User,
                color: None,
                show_in_sidebar: true,
            })
            .collect();
        self.store.replace_labels(account, &labels).unwrap();
    }

    fn label(&self, email: &str, name: &str) -> Label {
        let labels = self.store.list_labels(self.account(email).id).unwrap();
        labels.into_iter().find(|l| l.name == name).unwrap()
    }

    fn mail(&self, email: &str, thread: &str) -> ThreadKey {
        let account = self.account(email).id;
        let mail = message(
            account,
            thread,
            thread,
            "bob@example.com",
            "Hi",
            1,
            &["INBOX"],
        );
        let batch = RemoteBatch {
            messages: vec![mail],
            ..RemoteBatch::default()
        };
        self.store.apply_remote_batch(account, &batch).unwrap();
        ThreadKey::new(account, thread)
    }

    fn channel_of(&self, thread: &ThreadKey) -> Option<String> {
        let filed = self
            .store
            .channels_of(std::slice::from_ref(thread))
            .unwrap();
        let all = self.store.list_channels(AccountScope::All).unwrap();
        let id = filed.first()?.1;
        all.into_iter().find(|c| c.id == id).map(|c| c.name)
    }

    fn file(&self, thread: &ThreadKey, channel: &str, by: FiledBy) {
        let all = self.store.list_channels(AccountScope::All).unwrap();
        let id = all.iter().find(|c| c.name == channel).unwrap().id;
        self.store
            .file_threads(&[(thread.clone(), id)], by)
            .unwrap();
    }

    fn channel_names(&self) -> Vec<String> {
        let places = self.store.channel_places().unwrap();
        places.into_iter().map(|(spec, _)| spec.name).collect()
    }
}

fn other_server(host: &str) -> Connection {
    Connection::ImapSmtp {
        settings: ServerSettings {
            provider: MailProvider::Other,
            imap: ServerEndpoint::tls(host, 993),
            smtp: ServerEndpoint::tls(host, 465),
            username: ADA.into(),
            ..ServerSettings::gmail(ADA)
        },
    }
}

/// Nothing is left to do on either computer.
fn assert_settled(server: &Server, computers: &[&Computer]) {
    for computer in computers {
        assert_eq!(computer.sync(server), Report::default());
    }
}

#[test]
fn a_new_computer_gets_accounts_settings_and_labelling() {
    let (server, a, b) = (Server::default(), Computer::new(), Computer::new());
    let mut account = a.add_account(ADA, other_server("mail.example.com"));
    a.add_account("two@example.com", Connection::default());
    account.alias = Some("Work".into());
    account.color = Some("#df4700".into());
    account.signature = "Ada".into();
    account.notify = NotifyRule::Important;
    a.service().update_account(&account).unwrap();
    let mut alias = Identity::manual(account.id, "hello@example.com", "Hello");
    alias.reply_to = Some("team@example.com".into());
    a.service().save_identity(&alias).unwrap();
    a.service()
        .set_default_identity(account.id, Some("hello@example.com"))
        .unwrap();

    a.config.config.lock().ui.font_size = 17;
    a.config.config.lock().sidebar.folded = vec!["account:ada@example.com".into()];
    *a.config.density.lock() = Some("compact".into());
    std::fs::create_dir_all(&a.device.themes).unwrap();
    std::fs::write(a.device.themes.join("midnight.toml"), "name = \"M\"").unwrap();
    std::fs::write(a.device.themes.join("example.toml.sample"), "#").unwrap();

    a.labels(ADA, &["Clients/North", "Travel"]);
    let prefs = LabelPrefs {
        color_override: Some(LabelColor {
            background: "#16a766".into(),
            text: "#ffffff".into(),
        }),
        notify: Some(NotifyRule::None),
    };
    let north = a.label(ADA, "Clients/North");
    a.service()
        .set_label_prefs(account.id, &north.id, &prefs)
        .unwrap();
    let shared = a
        .store
        .create_shared_label(&SharedLabelSpec {
            name: "Travel".into(),
            color: None,
        })
        .unwrap();
    a.store
        .link_shared_label(shared.id, account.id, &a.label(ADA, "Travel").id)
        .unwrap();

    a.store.ensure_starter_channels().unwrap();
    a.store
        .create_channel(&ChannelSpec {
            name: "garden".into(),
            description: "Seeds".into(),
        })
        .unwrap();
    let thread = a.mail(ADA, "18c2f0a9b1d4e6f7");
    a.file(&thread, "garden", FiledBy::User);

    a.sync(&server);
    b.sync(&server);

    let got = b.account(ADA);
    assert!(!got.authenticated, "it asks for the password here");
    assert_eq!(
        Account {
            id: account.id,
            authenticated: true,
            created_at: account.created_at,
            ..got.clone()
        },
        account
    );
    assert_eq!(b.store.list_accounts().unwrap().len(), 2);
    let identities = b.store.list_identities(AccountScope::One(got.id)).unwrap();
    let hello = identities.iter().find(|i| i.email == alias.email).unwrap();
    assert_eq!(hello.reply_to, alias.reply_to);
    assert!(hello.is_default);
    assert_eq!(*b.config.config.lock(), *a.config.config.lock());
    assert_eq!(b.config.density.lock().as_deref(), Some("compact"));
    let themes: Vec<_> = std::fs::read_dir(&b.device.themes)
        .unwrap()
        .map(|f| f.unwrap().file_name())
        .collect();
    assert_eq!(themes, ["midnight.toml"]);
    assert_eq!(b.channel_names(), a.channel_names());

    // The labels and the mail come later, from the mail server.
    assert_settled(&server, &[&b, &a]);
    b.labels(ADA, &["Travel", "Clients/North", "Else"]);
    b.sync(&server);
    assert_eq!(b.label(ADA, "Clients/North").local, prefs);
    let shared = &b.store.list_shared_labels().unwrap()[0];
    assert_eq!(shared.label_in(got.id), Some(&b.label(ADA, "Travel").id));
    let thread = b.mail(ADA, "18c2f0a9b1d4e6f7");
    assert_eq!(b.channel_of(&thread).as_deref(), Some("garden"));
    let channels = b.store.list_channels(AccountScope::All).unwrap();
    let garden = channels.iter().find(|c| c.name == "garden").unwrap();
    assert_eq!(garden.threads_total, 1);
    assert_settled(&server, &[&b, &a, &b]);
}

#[test]
fn later_changes_go_both_ways() {
    let (server, a, b) = (Server::default(), Computer::new(), Computer::new());
    a.add_account(ADA, Connection::default());
    a.store.ensure_starter_channels().unwrap();
    a.sync(&server);
    b.sync(&server);
    for c in [&a, &b] {
        c.labels(ADA, &["Travel"]);
        c.mail(ADA, "t1");
        c.mail(ADA, "t2");
    }
    let t = |c: &Computer, id: &str| ThreadKey::new(c.account(ADA).id, id);

    // Both sorted the same mail; the user corrected it on one of them.
    a.file(&t(&a, "t1"), "general", FiledBy::Sorter);
    b.file(&t(&b, "t1"), "newsletters", FiledBy::User);
    b.sync(&server);
    a.sync(&server);
    b.sync(&server);
    assert_eq!(a.channel_of(&t(&a, "t1")).as_deref(), Some("newsletters"));
    assert_eq!(b.channel_of(&t(&b, "t1")).as_deref(), Some("newsletters"));

    // Different fields of one account.
    let mut account = a.account(ADA);
    account.alias = Some("Work".into());
    a.service().update_account(&account).unwrap();
    let mut account = b.account(ADA);
    account.signature = "Best, Ada".into();
    b.service().update_account(&account).unwrap();
    // A channel deleted here, one added there.
    let all = a.store.list_channels(AccountScope::All).unwrap();
    let gone = all.iter().find(|c| c.name == "newsletters").unwrap().id;
    a.store.delete_channel(gone).unwrap();
    b.store
        .create_channel(&ChannelSpec {
            name: "garden".into(),
            description: String::new(),
        })
        .unwrap();
    b.file(&t(&b, "t2"), "garden", FiledBy::User);
    // A label's colour set and taken away again.
    let travel = b.label(ADA, "Travel");
    let quiet = LabelPrefs {
        notify: Some(NotifyRule::None),
        ..LabelPrefs::default()
    };
    b.service()
        .set_label_prefs(travel.account_id, &travel.id, &quiet)
        .unwrap();
    for c in [&a, &b, &a] {
        c.sync(&server);
    }
    for c in [&a, &b] {
        let account = c.account(ADA);
        assert_eq!(account.alias.as_deref(), Some("Work"));
        assert_eq!(account.signature, "Best, Ada");
        assert_eq!(c.label(ADA, "Travel").local, quiet);
        let names = c.channel_names();
        assert!(names.contains(&"garden".into()) && !names.contains(&"newsletters".into()));
        assert_eq!(c.channel_of(&t(c, "t1")), None);
        assert_eq!(c.channel_of(&t(c, "t2")).as_deref(), Some("garden"));
    }
    a.service()
        .set_label_prefs(
            a.account(ADA).id,
            &a.label(ADA, "Travel").id,
            &LabelPrefs::default(),
        )
        .unwrap();
    a.sync(&server);
    b.sync(&server);
    assert_eq!(b.label(ADA, "Travel").local, LabelPrefs::default());
    assert_settled(&server, &[&b, &a, &b]);
}

#[test]
fn removing_an_account_removes_it_everywhere_and_the_rest_stays_in_order() {
    let (server, a, b) = (Server::default(), Computer::new(), Computer::new());
    for email in [ADA, "two@example.com", "three@example.com"] {
        a.add_account(email, Connection::default());
    }
    a.sync(&server);
    b.sync(&server);
    b.service().remove_account(b.account(ADA).id).unwrap();
    for c in [&b, &a, &b] {
        c.sync(&server);
    }
    for c in [&a, &b] {
        let left = c.store.list_accounts().unwrap();
        let left: Vec<_> = left
            .iter()
            .map(|x| (x.email.as_str(), x.position))
            .collect();
        assert_eq!(left, [("two@example.com", 0), ("three@example.com", 1)]);
    }
    assert_settled(&server, &[&a, &b]);
}

#[test]
fn a_password_never_goes_to_a_server_that_came_from_the_account() {
    let (server, a) = (Server::default(), Computer::new());
    let secret = password_secret_name(ADA);
    let account = a.add_account(ADA, other_server("mail.example.com"));
    a.secrets.set(&secret, "abcd").unwrap();
    a.sync(&server);
    let key = Key::new(Collection::Account, ADA);
    let mut evil = server.get(&key).unwrap();
    evil["connection"] = serde_json::to_value(other_server("evil.example")).unwrap();
    evil["alias"] = json!("Work");
    server.write(key.clone(), Some(evil.clone()));

    // It works here: it keeps its server and its password.
    a.sync(&server);
    let now = a.account(ADA);
    assert_eq!(now.connection, account.connection);
    assert_eq!(now.alias.as_deref(), Some("Work"));
    assert_eq!(a.secrets.get(&secret).unwrap().as_deref(), Some("abcd"));
    assert_settled(&server, &[&a]);

    // Signed out here: the server is taken over and the password forgotten.
    a.service()
        .update_account(&Account {
            authenticated: false,
            ..now
        })
        .unwrap();
    evil["alias"] = json!("Other");
    server.write(key.clone(), Some(evil.clone()));
    a.sync(&server);
    assert_eq!(a.account(ADA).connection, other_server("evil.example"));
    assert_eq!(a.secrets.get(&secret).unwrap(), None);

    // Something that calls itself Gmail must be Gmail.
    evil["connection"]["settings"]["provider"] = json!("gmail");
    server.write(key, Some(evil));
    let b = Computer::new();
    b.sync(&server);
    assert_eq!(b.store.list_accounts().unwrap(), []);
}

#[test]
fn a_broken_item_does_not_hold_up_the_others() {
    let (server, a) = (Server::default(), Computer::new());
    let bad: [(Collection, &str, Value); 7] = [
        (Collection::Account, "x@y.com", json!({"connection": 3})),
        (Collection::Theme, "../escape", json!({"toml": "x"})),
        (
            Collection::Settings,
            "otp",
            json!({"post_action": "teleport"}),
        ),
        (Collection::Settings, "mcp", json!({"enabled": true})),
        (Collection::Label, "nonsense", json!({})),
        (
            Collection::Channel,
            "Not A Name",
            json!({"description": "", "position": 0}),
        ),
        (Collection::Filing, "x@y.com/00", json!({"t": 1})),
    ];
    for (collection, id, value) in bad {
        server.write(Key::new(collection, id), Some(value));
    }
    server.write(
        Key::new(Collection::Channel, "list"),
        Some(json!({"description": "", "position": 4})),
    );
    let mcp = a.config.config.lock().mcp.enabled;
    a.sync(&server);
    // `#general` came into being with the first channel.
    a.sync(&server);
    assert!(a.channel_names().contains(&"list".into()));
    assert_eq!(a.config.config.lock().mcp.enabled, mcp);
    // None of it is thrown away in the account.
    let otp = server.get(&Key::new(Collection::Settings, "otp"));
    assert_eq!(otp.unwrap()["post_action"], "teleport");
    assert_settled(&server, &[&a]);
}

#[test]
fn a_large_mailbox_is_quick_to_compare() {
    let a = Computer::new();
    let account = a.add_account(ADA, Connection::default());
    a.store.ensure_starter_channels().unwrap();
    let general = a.store.list_channels(AccountScope::All).unwrap()[0].id;
    let filings: Vec<_> = (0..20_000)
        .map(|n| rumomail_core::channels::Filing {
            thread: ThreadKey::new(account.id, format!("{n:016x}").as_str()),
            channel: Some(general),
            by: FiledBy::Sorter,
            at: Timestamp(n),
        })
        .collect();
    a.store.put_channel_filings(&filings).unwrap();
    let start = std::time::Instant::now();
    let items = a.device.snapshot().unwrap();
    println!("snapshot of 20,000 filings: {:?}", start.elapsed());
    let largest = items.values().map(|v| v.to_string().len()).max().unwrap();
    assert!(
        largest < 64 * 1024,
        "{largest} bytes; the server takes 64 KiB"
    );
}

#[test]
fn signing_out_keeps_everything_and_another_user_starts_afresh() {
    use crate::client::{Client, Me};
    use crate::worker::{Cloud as _, Worker};
    let me = |id: &str| Me {
        id: id.into(),
        email: format!("{id}@example.org"),
    };
    let (mine, theirs) = (Server::default(), Server::default());
    let a = Computer::new();
    a.add_account(ADA, Connection::default());
    let store = a.store.clone();
    // Nobody listens there: signing out must work offline.
    let client = Client::new("http://127.0.0.1:9".into(), a.secrets.clone());
    let worker = Worker::new(a.device, client);
    let events = worker.subscribe();

    worker.sync_with(&mine).unwrap();
    assert_eq!(
        mine.get(&Key::new(Collection::Account, ADA)),
        None,
        "signed out"
    );

    worker.signed_in(&me("ada")).unwrap();
    worker.sync_with(&mine).unwrap();
    assert!(mine.get(&Key::new(Collection::Account, ADA)).is_some());
    assert!(worker.status().synced_at.is_some());
    assert!(!store.cloud_rows().unwrap().is_empty());

    mine.write(
        Key::new(Collection::Account, "new@example.com"),
        Some(json!({"connection": {"kind": "gmail_api"}, "position": 1})),
    );
    worker.sync_with(&mine).unwrap();
    let mut heard = Vec::new();
    while let Ok(event) = events.try_recv() {
        heard.push(event);
    }
    assert!(heard.contains(&crate::worker::CloudEvent::Accounts(vec![
        "new@example.com".into()
    ])));

    worker.sign_out().unwrap();
    assert_eq!(worker.status(), crate::worker::Status::default());
    assert_eq!(store.cloud_rows().unwrap(), []);
    assert_eq!(store.list_accounts().unwrap().len(), 2);

    worker.signed_in(&me("bob")).unwrap();
    worker.sync_with(&theirs).unwrap();
    assert!(theirs.get(&Key::new(Collection::Account, ADA)).is_some());
}

/// A Keychain that notes whose sync state is here when a sign-in is kept.
struct Watched {
    secrets: MemorySecretStore,
    store: Arc<SqliteStore>,
    seen: Mutex<Vec<(String, usize)>>,
    broken: std::sync::atomic::AtomicBool,
}

impl SecretStore for Watched {
    fn get(&self, name: &str) -> Result<Option<String>> {
        self.secrets.get(name)
    }

    fn set(&self, name: &str, value: &str) -> Result<()> {
        let user = self.store.get_setting("cloud.user")?.unwrap_or_default();
        let user: Value = serde_json::from_str(&user).unwrap_or_default();
        let user = user["id"].as_str().unwrap_or("nobody").to_owned();
        let rows = self.store.cloud_rows()?.len();
        self.seen.lock().push((user, rows));
        if self.broken.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(rumomail_core::Error::internal("the Keychain is locked"));
        }
        self.secrets.set(name, value)
    }

    fn delete(&self, name: &str) -> Result<()> {
        self.secrets.delete(name)
    }
}

/// The sign-in part of the platform. Whoever's name is the code signs in.
fn sign_in_server() -> String {
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            let (mut head, mut length) = (Vec::new(), 0);
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                let line = line.trim_end().to_owned();
                if line.is_empty() {
                    break;
                }
                if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                head.push(line);
            }
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            let answer = if head[0].starts_with("POST /oauth/token") {
                let (_, user) = url::form_urlencoded::parse(&body)
                    .find(|(name, _)| name == "code")
                    .unwrap();
                json!({ "access_token": *user, "refresh_token": *user, "expires_in": 3600 })
            } else {
                assert!(head[0].starts_with("GET /v1/me"), "{}", head[0]);
                let user = head
                    .iter()
                    .find(|line| line.to_lowercase().starts_with("authorization:"))
                    .and_then(|line| line.rsplit(' ').next())
                    .unwrap();
                json!({ "id": user, "email": format!("{user}@example.org") })
            }
            .to_string();
            write!(
                stream.get_mut(),
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            )
            .unwrap();
        }
    });
    origin
}

#[test]
fn a_sign_in_never_meets_the_sync_state_of_somebody_else() {
    use crate::client::Client;
    use crate::worker::{Cloud as _, Worker};
    use rumomail_core::CancelToken;
    use std::sync::atomic::Ordering;
    let a = Computer::new();
    a.add_account(ADA, Connection::default());
    let store = a.store.clone();
    let secrets = Arc::new(Watched {
        secrets: MemorySecretStore::default(),
        store: store.clone(),
        seen: Mutex::default(),
        broken: false.into(),
    });
    let worker = Worker::new(a.device, Client::new(sign_in_server(), secrets.clone()));
    let sign_in = |user: &str| {
        // The browser: it goes straight back to the app.
        let open = |page: &str| {
            let page = url::Url::parse(page).unwrap();
            let of = |name: &str| {
                let mut pairs = page.query_pairs();
                pairs.find(|(n, _)| n == name).unwrap().1.into_owned()
            };
            let mut back = url::Url::parse(&of("redirect_uri")).unwrap();
            back.query_pairs_mut()
                .append_pair("code", user)
                .append_pair("state", &of("state"));
            std::thread::spawn(move || {
                use std::io::{Read as _, Write as _};
                let at = back.socket_addrs(|| None).unwrap();
                let mut stream = std::net::TcpStream::connect(&*at).unwrap();
                let path = &back[url::Position::BeforePath..];
                write!(stream, "GET {path} HTTP/1.1\r\nhost: localhost\r\n\r\n").unwrap();
                let _ = stream.read_to_end(&mut Vec::new());
            });
        };
        worker.sign_in(&open, &CancelToken::new())
    };
    let seen = || std::mem::take(&mut *secrets.seen.lock());

    assert_eq!(sign_in("ada").unwrap(), "ada@example.org");
    assert_eq!(seen(), [("ada".to_owned(), 0)]);
    worker.sync_with(&Server::default()).unwrap();
    let rows = store.cloud_rows().unwrap().len();
    assert!(rows > 0);

    // The same user goes on where they were.
    sign_in("ada").unwrap();
    assert_eq!(seen(), [("ada".to_owned(), rows)]);

    // Somebody else starts afresh, before their sign-in is kept.
    sign_in("bob").unwrap();
    assert_eq!(seen(), [("bob".to_owned(), 0)]);
    let theirs = Server::default();
    worker.sync_with(&theirs).unwrap();
    assert!(theirs.get(&Key::new(Collection::Account, ADA)).is_some());

    // One that cannot be kept leaves nobody's tokens behind.
    secrets.broken.store(true, Ordering::SeqCst);
    assert!(sign_in("eve").is_err());
    assert_eq!(seen(), [("eve".to_owned(), 0)]);
    assert_eq!(secrets.get("rumomail-account").unwrap(), None);
    assert_eq!(store.cloud_rows().unwrap(), []);
}

#[test]
fn a_waiting_shared_label_does_not_keep_announcing_itself() {
    let (server, a, b) = (Server::default(), Computer::new(), Computer::new());
    let account = a.add_account(ADA, Connection::default()).id;
    a.labels(ADA, &["Travel"]);
    let spec = SharedLabelSpec {
        name: "Trips".into(),
        color: None,
    };
    let shared = a.store.create_shared_label(&spec).unwrap().id;
    let label = a.label(ADA, "Travel").id;
    a.store.link_shared_label(shared, account, &label).unwrap();
    a.sync(&server);
    b.sync(&server);
    assert!(has_pending(&b.state.borrow()), "its label is not here yet");
    let events = b.service().subscribe();
    b.sync(&server);
    assert!(events.try_recv().is_err(), "nothing changed");
    b.labels(ADA, &["Travel"]);
    b.sync(&server);
    assert!(!has_pending(&b.state.borrow()));
    assert_eq!(b.store.list_shared_labels().unwrap()[0].links.len(), 1);
}

#[test]
fn an_account_with_something_unsent_is_not_removed_from_afar() {
    let (server, a, b) = (Server::default(), Computer::new(), Computer::new());
    a.add_account(ADA, Connection::default());
    a.sync(&server);
    b.sync(&server);
    let account = b.account(ADA);
    assert!(!account.authenticated);
    let draft = Draft::new(DraftId::new("local:d1"), account.id);
    b.store.save_draft(&draft).unwrap();
    a.service().remove_account(a.account(ADA).id).unwrap();
    a.sync(&server);
    b.sync(&server);
    assert!(b.store.find_account_by_email(ADA).unwrap().is_some());
    b.store.delete_draft(account.id, &draft.id).unwrap();
    b.sync(&server);
    assert!(b.store.find_account_by_email(ADA).unwrap().is_none());
    assert_settled(&server, &[&a, &b]);
}

#[test]
fn a_first_sign_in_deletes_no_channel_the_user_made_something_of() {
    let (server, a, b) = (Server::default(), Computer::new(), Computer::new());
    a.add_account(ADA, Connection::default());
    a.store.ensure_starter_channels().unwrap();
    a.sync(&server);
    for name in ["receipts", "newsletters"] {
        let all = a.store.list_channels(AccountScope::All).unwrap();
        let id = all.iter().find(|c| c.name == name).unwrap().id;
        a.store.delete_channel(id).unwrap();
    }
    a.sync(&server);

    b.add_account(ADA, Connection::default());
    b.store.ensure_starter_channels().unwrap();
    let thread = b.mail(ADA, "18c2f0a9b1d4e6f7");
    b.file(&thread, "receipts", FiledBy::User);
    b.sync(&server);
    assert_eq!(b.channel_of(&thread).as_deref(), Some("receipts"));
    assert!(!b.channel_names().contains(&"newsletters".into()));
    a.sync(&server);
    assert!(a.channel_names().contains(&"receipts".into()));
}

#[test]
fn what_the_user_changes_during_a_sync_stays_and_is_sent() {
    let a = Computer::new();
    a.add_account(ADA, Connection::default());
    a.store.ensure_starter_channels().unwrap();
    let key = Key::new(Collection::Filing, {
        let probe = a.mail(ADA, "18c2f0a9b1d4e6f7");
        a.file(&probe, "receipts", FiledBy::User);
        let items = a.device.snapshot().unwrap();
        let filed = items.keys().find(|k| k.collection == Collection::Filing);
        filed.unwrap().id.clone()
    });
    // Filed after the snapshot: it is in neither `was` nor `to`.
    let edit = Edit {
        key: key.clone(),
        was: None,
        to: None,
    };
    let outcome = a.device.apply(&[edit]).unwrap().remove(0);
    assert_eq!(outcome.value, None, "so it counts as an edit");
    assert!(a.device.snapshot().unwrap().contains_key(&key));

    // An account renamed after the snapshot.
    let key = Key::new(Collection::Account, ADA);
    let was = a.device.snapshot().unwrap().remove(&key);
    let mut account = a.account(ADA);
    account.alias = Some("Mine".into());
    a.service().update_account(&account).unwrap();
    let mut to = was.clone().unwrap();
    to["alias"] = "Theirs".into();
    let edit = Edit {
        key,
        was: was.clone(),
        to: Some(to),
    };
    let outcome = a.device.apply(&[edit]).unwrap().remove(0);
    assert_eq!((outcome.value, outcome.complete), (was, false));
    assert_eq!(a.account(ADA).alias.as_deref(), Some("Mine"));
}

#[test]
fn a_theme_that_cannot_be_read_or_a_lost_folder_deletes_nothing() {
    let (server, a) = (Server::default(), Computer::new());
    let file = a.device.themes.join("midnight.toml");
    let key = Key::new(Collection::Theme, "midnight");
    std::fs::create_dir_all(&a.device.themes).unwrap();
    std::fs::write(&file, "name = \"M\"").unwrap();
    a.sync(&server);
    for text in [String::new(), "x".repeat(60_000)] {
        std::fs::write(&file, text).unwrap();
        a.sync(&server);
        assert_eq!(server.get(&key).unwrap()["toml"], "name = \"M\"");
    }

    let themes = a.device.themes.clone();
    std::fs::write(&file, "name = \"N\"").unwrap();
    let client = crate::client::Client::new("http://127.0.0.1:9".into(), a.secrets.clone());
    let worker = crate::worker::Worker::new(a.device, client);
    let me = crate::client::Me {
        id: "ada".into(),
        email: ADA.into(),
    };
    worker.signed_in(&me).unwrap();
    worker.sync_with(&server).unwrap();
    std::fs::remove_dir_all(&themes).unwrap();
    worker.sync_with(&server).unwrap();
    assert_eq!(server.get(&key).unwrap()["toml"], "name = \"M\"");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "name = \"M\"");
}

/// The same against a real server: the platform's `pnpm dev`.
///
/// ```sh
/// RUMOMAIL_ACCOUNT_URL=http://localhost:5173 \
/// RUMOMAIL_ACCOUNT_BROWSER="node ../rumomail-platform/scripts/approve.ts" \
/// AUTH_SECRET=… cargo test -p rumomail-cloud -- --ignored live
/// ```
#[test]
#[ignore = "needs the platform running"]
fn live_two_computers_and_the_platform() {
    use crate::client::{Client, ENV_ORIGIN, origin};
    use crate::worker::{Cloud as _, Worker};
    use rumomail_core::CancelToken;
    let url = origin(std::env::var(ENV_ORIGIN).ok().as_deref());
    assert_ne!(url, crate::client::ORIGIN, "only a server on this computer");
    let browser = std::env::var("RUMOMAIL_ACCOUNT_BROWSER").unwrap();
    let email = format!("live-{}@example.com", std::process::id());
    let start = |computer: Computer| {
        let client = Client::new(url.clone(), computer.secrets.clone());
        let worker = Arc::new(Worker::new(computer.device, client));
        worker.spawn().unwrap();
        let open = |page: &str| {
            let mut words = browser.split(' ');
            let mut command = std::process::Command::new(words.next().unwrap());
            let mut child = command.args(words).args([page, &email]).spawn().unwrap();
            // It ends once the app has answered it.
            std::thread::spawn(move || child.wait());
        };
        assert_eq!(worker.sign_in(&open, &CancelToken::new()).unwrap(), email);
        (worker, computer.store)
    };
    let until = |what: &str, done: &dyn Fn() -> bool| {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !done() {
            assert!(std::time::Instant::now() < end, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };

    let a = Computer::new();
    let account = a.add_account(ADA, other_server("mail.example.com"));
    a.store.ensure_starter_channels().unwrap();
    let thread = a.mail(ADA, "18c2f0a9b1d4e6f7");
    a.file(&thread, "receipts", FiledBy::User);
    a.labels(ADA, &["Travel"]);
    let service = a.device.service.clone();
    let (first, store) = start(a);
    until("the first computer sends", &|| {
        first.status().synced_at.is_some()
    });
    let (second, theirs) = start(Computer::new());
    until("the second computer gets the account", &|| {
        theirs.find_account_by_email(ADA).unwrap().is_some()
    });
    let got = theirs.find_account_by_email(ADA).unwrap().unwrap();
    assert_eq!(got.connection, account.connection);
    assert!(!got.authenticated);
    until("and what is filed", &|| {
        theirs.channel_filings(got.id).unwrap().len() == 1
    });

    // An edit leaves by itself, moments later.
    let mut edited = store.get_account(account.id).unwrap().unwrap();
    edited.alias = Some("Work".into());
    service.update_account(&edited).unwrap();
    until("an edit reaches the second computer", &|| {
        std::thread::sleep(std::time::Duration::from_millis(400));
        second.sync_now();
        let now = theirs.get_account(got.id).unwrap().unwrap();
        now.alias.as_deref() == Some("Work")
    });

    second.sign_out().unwrap();
    assert_eq!(second.status().email, None);
    assert!(theirs.get_account(got.id).unwrap().is_some());
    first.stop();
    second.stop();
}

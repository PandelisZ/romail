//! This computer's side of the sync: the mail store, the settings and the
//! theme files, as items.

use crate::engine::{Collection, Items, Key, Local, Outcome};
use crate::settings::{Sections, Settings};
use rumomail_core::account::{Connection, ServerSettings, password_secret_name};
use rumomail_core::channels::{ChannelSpec, FiledBy, Filing, GENERAL, normalize_name};
use rumomail_core::identity::{Identity, IdentitySource, default_identity_key};
use rumomail_core::ids::{AccountId, ChannelId, ThreadId, ThreadKey};
use rumomail_core::labels::label_names_match;
use rumomail_core::mcp::SecretStore;
use rumomail_core::model::{Account, Label, LabelColor, LabelPrefs, NewAccount};
use rumomail_core::notify::NotifyRule;
use rumomail_core::query::AccountScope;
use rumomail_core::service::MailService;
use rumomail_core::shared::{SharedLabel, SharedLabelSpec};
use rumomail_core::store::{ChangeSet, MailStore};
use rumomail_core::time::Timestamp;
use rumomail_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Filings are kept in this many items per account, so that filing one
/// conversation does not send them all.
const BUCKETS: u8 = 64;

/// Largest theme file that syncs.
const THEME_MAX_BYTES: u64 = 48_000;

pub struct Device {
    pub store: Arc<dyn MailStore>,
    pub service: Arc<dyn MailService>,
    pub secrets: Arc<dyn SecretStore>,
    pub settings: Arc<dyn Settings>,
    /// Where custom themes are kept.
    pub themes: PathBuf,
}

/// An address the user added to an account.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SyncedIdentity {
    email: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    reply_to: Option<String>,
    #[serde(default)]
    signature: Option<String>,
}

/// `[background, text]`
type Colors = [String; 2];

#[derive(Serialize, Deserialize)]
struct SyncedLabel {
    #[serde(default)]
    color: Option<Colors>,
    #[serde(default)]
    notify: Option<NotifyRule>,
}

#[derive(Serialize, Deserialize)]
struct SyncedShared {
    name: String,
    #[serde(default)]
    color: Option<Colors>,
    position: u32,
    show_in_sidebar: bool,
    /// Account address to the name of its label.
    accounts: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct SyncedChannel {
    description: String,
    position: u32,
}

#[derive(Serialize, Deserialize)]
struct SyncedFiling {
    channel: String,
    by_user: bool,
    at: i64,
}

fn json(value: impl Serialize) -> Result<Value> {
    serde_json::to_value(value).map_err(Error::internal)
}

fn parse<T: for<'de> Deserialize<'de>>(value: &Value) -> Result<T> {
    T::deserialize(value).map_err(|e| Error::Invalid(e.to_string()))
}

fn colors(color: Option<&LabelColor>) -> Option<Colors> {
    color.map(|c| [c.background.clone(), c.text.clone()])
}

fn label_color(colors: Option<Colors>) -> Option<LabelColor> {
    colors.map(|[background, text]| LabelColor { background, text })
}

/// The item a conversation's filing is in.
fn bucket(email: &str, thread: &str) -> String {
    let byte = Sha256::digest(thread.as_bytes())[0] % BUCKETS;
    format!("{email}/{byte:02x}")
}

fn is_theme_id(id: &str) -> bool {
    let mut chars = id.chars();
    let word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    chars.next().is_some_and(word) && id.len() <= 64 && chars.all(|c| word(c) || "-_".contains(c))
}

impl Local for Device {
    fn snapshot(&self) -> Result<Items> {
        let mut items = Items::new();
        for (name, value) in self.settings.read()? {
            items.insert(Key::new(Collection::Settings, name), value);
        }
        self.themes_into(&mut items)?;

        let accounts = self.store.list_accounts()?;
        let mut names: BTreeMap<(AccountId, String), String> = BTreeMap::new();
        for account in &accounts {
            let key = Key::new(Collection::Account, account.email.clone());
            items.insert(key, self.account_value(account)?);
            for label in self.store.list_labels(account.id)? {
                if label.local != LabelPrefs::default() {
                    let value = SyncedLabel {
                        color: colors(label.local.color_override.as_ref()),
                        notify: label.local.notify,
                    };
                    let id = format!("{}/{}", account.email, label.name);
                    items.insert(Key::new(Collection::Label, id), json(value)?);
                }
                names.insert((account.id, label.id.as_str().to_owned()), label.name);
            }
        }

        let email = |id: AccountId| accounts.iter().find(|a| a.id == id).map(|a| &a.email);
        for shared in self.store.list_shared_labels()? {
            let linked = shared.links.iter().filter_map(|link| {
                let name = names.get(&(link.account_id, link.label_id.as_str().to_owned()))?;
                Some((email(link.account_id)?.clone(), name.clone()))
            });
            let value = SyncedShared {
                accounts: linked.collect(),
                color: colors(shared.color.as_ref()),
                position: shared.position,
                show_in_sidebar: shared.show_in_sidebar,
                name: shared.name.clone(),
            };
            let key = Key::new(Collection::SharedLabel, shared.name.trim().to_lowercase());
            items.insert(key, json(value)?);
        }

        for (spec, position) in self.store.channel_places()? {
            let value = SyncedChannel {
                description: spec.description,
                position,
            };
            items.insert(Key::new(Collection::Channel, spec.name), json(value)?);
        }
        let channels: BTreeMap<ChannelId, String> = self.channels()?;
        for account in &accounts {
            let mut buckets: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
            for filing in self.store.channel_filings(account.id)? {
                let Some(channel) = filing.channel.and_then(|c| channels.get(&c)) else {
                    continue;
                };
                let thread = filing.thread.thread_id.as_str();
                let value = SyncedFiling {
                    channel: channel.clone(),
                    by_user: filing.by == FiledBy::User,
                    at: filing.at.0.max(0),
                };
                buckets
                    .entry(bucket(&account.email, thread))
                    .or_default()
                    .insert(thread.to_owned(), json(value)?);
            }
            for (id, filings) in buckets {
                items.insert(Key::new(Collection::Filing, id), Value::Object(filings));
            }
        }
        Ok(items)
    }

    fn apply(&self, items: &[(Key, Option<Value>)]) -> Result<Vec<Outcome>> {
        let mut complete = vec![true; items.len()];
        let mut sections = Sections::new();
        let mut changes = Vec::new();
        for (ix, (key, value)) in items.iter().enumerate() {
            let id = key.id.as_str();
            let done = match (key.collection, value) {
                (Collection::Settings, Some(value)) => {
                    sections.insert(id.to_owned(), value.clone());
                    continue;
                }
                (Collection::Settings, None) => Ok(true),
                (Collection::Account, Some(value)) => self.put_account(id, value),
                (Collection::Account, None) => self.remove_account(id),
                (Collection::Theme, value) => self.put_theme(id, value.as_ref()),
                (Collection::Label, value) => self.put_label(id, value.as_ref()),
                (Collection::SharedLabel, Some(value)) => self.put_shared(value),
                (Collection::SharedLabel, None) => self.remove_shared(id),
                (Collection::Channel, Some(value)) => self.put_channel(id, value),
                (Collection::Channel, None) => self.remove_channel(id, &mut changes),
                (Collection::Filing, value) => self.put_filings(id, value.as_ref(), &mut changes),
            };
            complete[ix] = done.unwrap_or_else(|error| {
                // One item that cannot be used must not hold up the others.
                tracing::warn!(collection = ?key.collection, %error, "account sync: an item waits");
                false
            });
        }
        // Themes are there by now.
        let written = if sections.is_empty() {
            Sections::new()
        } else {
            self.settings.write(&sections)?
        };
        let touched =
            |wanted: &[Collection]| items.iter().any(|(k, _)| wanted.contains(&k.collection));
        if touched(&[Collection::Account]) {
            self.close_gaps()?;
        }
        if touched(&[Collection::SharedLabel]) {
            // Tells the app that shared labels changed.
            let all = self.store.list_shared_labels()?;
            let order: Vec<_> = all.iter().map(|s| s.id).collect();
            self.service.reorder_shared_labels(&order)?;
        }
        if touched(&[Collection::Channel, Collection::Filing]) {
            self.service.channels_changed(changes);
        }

        let mut now = self.snapshot()?;
        Ok(items
            .iter()
            .zip(complete)
            .map(|((key, _), complete)| {
                // The settings answered for themselves: a change the user made
                // since is an edit, not part of this.
                let own = now.remove(key);
                if key.collection != Collection::Settings {
                    return Outcome {
                        value: own,
                        complete,
                    };
                }
                let taken = written.get(&key.id).cloned();
                Outcome {
                    complete: taken.is_some() || !sections.contains_key(&key.id),
                    value: taken.or(own),
                }
            })
            .collect())
    }
}

impl Device {
    // ----- accounts ---------------------------------------------------------

    fn account_value(&self, account: &Account) -> Result<Value> {
        let mut value = json(account)?;
        let identities: Vec<SyncedIdentity> = self
            .store
            .list_identities(AccountScope::One(account.id))?
            .into_iter()
            .filter(|i| i.source == IdentitySource::Manual)
            .map(|i| SyncedIdentity {
                email: i.email,
                name: i.name,
                reply_to: i.reply_to,
                signature: i.signature,
            })
            .collect();
        let default = self.store.get_setting(&default_identity_key(account.id))?;
        if let Some(fields) = value.as_object_mut() {
            for local in ["id", "authenticated", "created_at"] {
                fields.remove(local);
            }
            fields.insert("identities".into(), json(identities)?);
            fields.insert("default_identity".into(), json(default)?);
        }
        Ok(value)
    }

    fn account(&self, email: &str) -> Result<Option<Account>> {
        self.store.find_account_by_email(email)
    }

    fn put_account(&self, email: &str, value: &Value) -> Result<bool> {
        let connection: Connection = parse(&value["connection"])?;
        if let Some(settings) = connection.settings() {
            settings.validate()?;
            // The app names a known provider without showing its servers, so
            // they have to be the provider's.
            let real = ServerSettings::for_provider(settings.provider, email);
            let hosts = |s: &ServerSettings| (s.imap.host.clone(), s.smtp.host.clone());
            if real.is_some_and(|real| hosts(&real) != hosts(settings)) {
                return Err(Error::Invalid(format!(
                    "these are not {}'s servers",
                    settings.provider.title()
                )));
            }
        }
        let account = match self.account(email)? {
            Some(account) => account,
            None => {
                self.secrets.delete(&password_secret_name(email))?;
                let mut account = self.store.insert_account(&NewAccount {
                    email: email.to_owned(),
                    display_name: value["display_name"].as_str().unwrap_or_default().into(),
                    connection: connection.clone(),
                })?;
                // Its password or sign-in is not here: the app asks for it.
                account.authenticated = false;
                account
            }
        };
        let mut merged = value.clone();
        let own = json(&account)?;
        for field in ["id", "email", "authenticated", "created_at"] {
            merged[field] = own[field].clone();
        }
        let mut merged: Account = parse(&merged)?;
        // Servers that came over the network are for an account that still
        // has to sign in here. One that works stays with its own: its stored
        // password must never go to a server somebody else named.
        if account.authenticated {
            merged.connection = account.connection.clone();
        } else if merged.connection != account.connection {
            self.secrets.delete(&password_secret_name(email))?;
        }
        self.service.update_account(&merged)?;
        self.put_identities(&merged, value)?;
        Ok(true)
    }

    fn put_identities(&self, account: &Account, value: &Value) -> Result<()> {
        if value.get("identities").is_none() {
            return Ok(());
        }
        let wanted: Vec<SyncedIdentity> = parse(&value["identities"])?;
        let mine: Vec<Identity> = self
            .store
            .list_identities(AccountScope::One(account.id))?
            .into_iter()
            .filter(|i| i.source == IdentitySource::Manual)
            .collect();
        for gone in mine
            .iter()
            .filter(|i| !wanted.iter().any(|w| w.email == i.email))
        {
            self.service.delete_identity(account.id, &gone.email)?;
        }
        for identity in wanted {
            let mut next = mine
                .iter()
                .find(|i| i.email == identity.email)
                .cloned()
                .unwrap_or_else(|| Identity::manual(account.id, &identity.email, &identity.name));
            next.name = identity.name;
            next.reply_to = identity.reply_to;
            next.signature = identity.signature;
            if !mine.contains(&next) {
                self.service.save_identity(&next)?;
            }
        }
        let default: Option<String> = parse(&value["default_identity"])?;
        if self.store.get_setting(&default_identity_key(account.id))? != default {
            self.service
                .set_default_identity(account.id, default.as_deref())?;
        }
        Ok(())
    }

    fn remove_account(&self, email: &str) -> Result<bool> {
        let Some(account) = self.account(email)? else {
            return Ok(true);
        };
        // Mail that is still to leave leaves first.
        let unsent = !self
            .store
            .list_mutations(AccountScope::One(account.id))?
            .is_empty();
        if unsent && account.authenticated {
            return Ok(false);
        }
        self.service.remove_account(account.id)?;
        Ok(true)
    }

    /// Accounts are numbered without gaps.
    fn close_gaps(&self) -> Result<()> {
        let mut accounts = self.store.list_accounts()?;
        accounts.sort_by(|a, b| (a.position, &a.email).cmp(&(b.position, &b.email)));
        for (position, mut account) in accounts.into_iter().enumerate() {
            if account.position != position as u32 {
                account.position = position as u32;
                self.service.update_account(&account)?;
            }
        }
        Ok(())
    }

    // ----- themes -----------------------------------------------------------

    fn themes_into(&self, items: &mut Items) -> Result<()> {
        let files = match std::fs::read_dir(&self.themes) {
            Ok(files) => files,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for file in files {
            let file = file?;
            let name = file.file_name();
            let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".toml")) else {
                continue;
            };
            let size = file.metadata()?.len();
            if !is_theme_id(id) || size == 0 || size > THEME_MAX_BYTES {
                continue;
            }
            let toml = std::fs::read_to_string(file.path())?;
            let mut value = Map::new();
            value.insert("toml".into(), toml.into());
            items.insert(Key::new(Collection::Theme, id), Value::Object(value));
        }
        Ok(())
    }

    fn put_theme(&self, id: &str, value: Option<&Value>) -> Result<bool> {
        if !is_theme_id(id) {
            return Err(Error::Invalid("not a theme's file name".into()));
        }
        let path = self.themes.join(format!("{id}.toml"));
        match value.and_then(|v| v["toml"].as_str()) {
            Some(toml) => {
                std::fs::create_dir_all(&self.themes)?;
                let temp = self.themes.join(format!("{id}.toml.tmp"));
                std::fs::write(&temp, toml)?;
                std::fs::rename(&temp, &path)?;
            }
            None if value.is_some() => return Err(Error::Invalid("a theme without text".into())),
            None => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            },
        }
        Ok(true)
    }

    // ----- labels -----------------------------------------------------------

    fn label(&self, account: AccountId, name: &str) -> Result<Option<Label>> {
        let labels = self.store.list_labels(account)?;
        let exact = labels.iter().find(|l| l.name == name);
        Ok(exact
            .or_else(|| labels.iter().find(|l| label_names_match(&l.name, name)))
            .cloned())
    }

    fn put_label(&self, id: &str, value: Option<&Value>) -> Result<bool> {
        let (email, name) = id
            .split_once('/')
            .ok_or_else(|| Error::Invalid("a label without an account".into()))?;
        let label = match self.account(email)? {
            Some(account) => self.label(account.id, name)?,
            None => None,
        };
        let Some(label) = label else {
            // It comes with the account's first download.
            return Ok(value.is_none());
        };
        let prefs = match value {
            Some(value) => {
                let value: SyncedLabel = parse(value)?;
                LabelPrefs {
                    color_override: label_color(value.color),
                    notify: value.notify,
                }
            }
            None => LabelPrefs::default(),
        };
        if label.local != prefs {
            self.service
                .set_label_prefs(label.account_id, &label.id, &prefs)?;
        }
        Ok(true)
    }

    fn shared(&self, name: &str) -> Result<Option<SharedLabel>> {
        let all = self.store.list_shared_labels()?;
        Ok(all.into_iter().find(|s| label_names_match(&s.name, name)))
    }

    /// Writes to the store, not through the service: that would create and
    /// rename labels on the mail server, which has them already.
    fn put_shared(&self, value: &Value) -> Result<bool> {
        let value: SyncedShared = parse(value)?;
        let color = label_color(value.color);
        let shared = match self.shared(&value.name)? {
            Some(shared) => shared,
            None => self.store.create_shared_label(&SharedLabelSpec {
                name: value.name.clone(),
                color: color.clone(),
            })?,
        };
        self.store.update_shared_label(&SharedLabel {
            name: value.name,
            color,
            position: value.position,
            show_in_sidebar: value.show_in_sidebar,
            ..shared.clone()
        })?;
        let mut complete = true;
        for account in self.store.list_accounts()? {
            let linked = shared.label_in(account.id);
            let Some(name) = value.accounts.get(&account.email) else {
                if linked.is_some() {
                    self.store.unlink_shared_label(shared.id, account.id)?;
                }
                continue;
            };
            match self.label(account.id, name)? {
                Some(label) if linked == Some(&label.id) => {}
                Some(label) => self
                    .store
                    .link_shared_label(shared.id, account.id, &label.id)?,
                None => complete = false,
            }
        }
        let here = self.store.list_accounts()?;
        let known = |email: &String| here.iter().any(|a| a.email == *email);
        Ok(complete && value.accounts.keys().all(known))
    }

    fn remove_shared(&self, name: &str) -> Result<bool> {
        if let Some(shared) = self.shared(name)? {
            self.service.delete_shared_label(shared.id, false)?;
        }
        Ok(true)
    }

    // ----- channels ---------------------------------------------------------

    fn channels(&self) -> Result<BTreeMap<ChannelId, String>> {
        let all = self.store.list_channels(AccountScope::All)?;
        Ok(all.into_iter().map(|c| (c.id, c.name)).collect())
    }

    fn channel(&self, name: &str) -> Result<Option<ChannelId>> {
        Ok(self
            .channels()?
            .into_iter()
            .find_map(|(id, n)| (n == name).then_some(id)))
    }

    fn put_channel(&self, name: &str, value: &Value) -> Result<bool> {
        if normalize_name(name).as_deref() != Some(name) {
            return Err(Error::Invalid("not a channel's name".into()));
        }
        let value: SyncedChannel = parse(value)?;
        let spec = ChannelSpec {
            name: name.to_owned(),
            description: value.description,
        };
        self.store.put_channel(&spec, value.position)?;
        Ok(true)
    }

    fn remove_channel(&self, name: &str, changes: &mut Vec<ChangeSet>) -> Result<bool> {
        if name != GENERAL
            && let Some(id) = self.channel(name)?
        {
            changes.extend(self.store.delete_channel(id)?);
        }
        Ok(true)
    }

    fn put_filings(
        &self,
        id: &str,
        value: Option<&Value>,
        changes: &mut Vec<ChangeSet>,
    ) -> Result<bool> {
        let email = id.split_once('/').map_or(id, |(email, _)| email);
        let Some(account) = self.account(email)? else {
            return Ok(value.is_none());
        };
        let mut wanted: BTreeMap<String, SyncedFiling> = match value {
            Some(value) => parse(value)?,
            None => BTreeMap::new(),
        };
        let channels: BTreeMap<String, ChannelId> = self
            .channels()?
            .into_iter()
            .map(|(id, name)| (name, id))
            .collect();
        let mut complete = true;
        let mut filings = Vec::new();
        for mine in self.store.channel_filings(account.id)? {
            let thread = mine.thread.thread_id.as_str().to_owned();
            if bucket(email, &thread) != id {
                continue;
            }
            match wanted.get(&thread) {
                Some(theirs)
                    if channels.get(&theirs.channel) == mine.channel.as_ref()
                        && theirs.by_user == (mine.by == FiledBy::User)
                        && theirs.at == mine.at.0 =>
                {
                    wanted.remove(&thread);
                }
                Some(_) => {}
                None => filings.push(Filing {
                    channel: None,
                    ..mine
                }),
            }
        }
        for (thread, filing) in wanted {
            let Some(channel) = channels.get(&filing.channel) else {
                complete = false;
                continue;
            };
            filings.push(Filing {
                thread: ThreadKey::new(account.id, ThreadId::new(thread)),
                channel: Some(*channel),
                by: if filing.by_user {
                    FiledBy::User
                } else {
                    FiledBy::Sorter
                },
                at: Timestamp(filing.at),
            });
        }
        if !filings.is_empty() {
            changes.extend(self.store.put_channel_filings(&filings)?);
        }
        Ok(complete)
    }
}

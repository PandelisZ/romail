//! This computer's side of the sync: the mail store, the settings and the
//! theme files, as items.

use crate::engine::{Collection, Edit, Items, Key, Local, Outcome};
use crate::settings::{Sections, Settings};
use rumomail_core::account::{Connection, ServerSettings, password_secret_name};
use rumomail_core::channels::{ChannelSpec, FiledBy, Filing, GENERAL, STARTERS, normalize_name};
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
const THEME_MAX_BYTES: usize = 48_000;

pub struct Device {
    pub store: Arc<dyn MailStore>,
    pub service: Arc<dyn MailService>,
    pub secrets: Arc<dyn SecretStore>,
    pub settings: Arc<dyn Settings>,
    /// `config.toml`. When it is gone, the defaults the app starts with are
    /// not the user's choice.
    pub config: PathBuf,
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
        for account in &accounts {
            let key = Key::new(Collection::Account, account.email.clone());
            items.insert(key, self.account_value(account)?);
            for label in self.store.list_labels(account.id)? {
                if let Some(value) = label_value(&label)? {
                    let id = format!("{}/{}", account.email, label.name);
                    items.insert(Key::new(Collection::Label, id), value);
                }
            }
        }
        for shared in self.store.list_shared_labels()? {
            let key = Key::new(Collection::SharedLabel, shared.name.trim().to_lowercase());
            items.insert(key, self.shared_value(&shared, &accounts)?);
        }
        for (spec, position) in self.store.channel_places()? {
            let value = SyncedChannel {
                description: spec.description,
                position,
            };
            items.insert(Key::new(Collection::Channel, spec.name), json(value)?);
        }
        let channels = self.channels()?;
        for account in &accounts {
            let mut buckets: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
            for filing in self.store.channel_filings(account.id)? {
                let Some(value) = filing_value(&filing, &channels)? else {
                    continue;
                };
                let thread = filing.thread.thread_id.as_str();
                buckets
                    .entry(bucket(&account.email, thread))
                    .or_default()
                    .insert(thread.to_owned(), value);
            }
            for (id, filings) in buckets {
                items.insert(Key::new(Collection::Filing, id), Value::Object(filings));
            }
        }
        Ok(items)
    }

    fn apply(&self, edits: &[Edit]) -> Result<Vec<Outcome>> {
        let touched =
            |wanted: &[Collection]| edits.iter().any(|e| wanted.contains(&e.key.collection));
        let shared_before = self.store.list_shared_labels()?;
        let channels_before = self.store.channel_places()?;
        let mut changes = Changes::default();
        let mut outcomes = Vec::new();
        for edit in edits {
            let done = self.apply_one(edit, &mut changes);
            outcomes.push(done.unwrap_or_else(|error| {
                // One item that cannot be used must not hold up the others.
                tracing::warn!(collection = ?edit.key.collection, %error, "account sync: an item waits");
                Applied::Read(false)
            }));
        }
        // Themes are there by now.
        let (mut new, mut old) = (Sections::new(), Sections::new());
        for edit in edits
            .iter()
            .filter(|e| e.key.collection == Collection::Settings)
        {
            if let Some(to) = &edit.to {
                new.insert(edit.key.id.clone(), to.clone());
                old.extend(edit.was.clone().map(|was| (edit.key.id.clone(), was)));
            }
        }
        let written = if new.is_empty() {
            Sections::new()
        } else {
            self.settings.write(&new, &old)?
        };
        if touched(&[Collection::Account]) {
            self.close_gaps()?;
        }
        // Nothing is announced that did not change: whoever hears of a change
        // syncs again.
        if touched(&[Collection::SharedLabel]) {
            self.order_shared(edits, &shared_before)?;
        }
        if changes.filed
            || !changes.sets.is_empty()
            || self.store.channel_places()? != channels_before
        {
            self.service.channels_changed(changes.sets);
        }

        edits
            .iter()
            .zip(outcomes)
            .map(|(edit, applied)| {
                let (value, complete) = match applied {
                    Applied::As(value, complete) => (value, complete),
                    Applied::Changed => (edit.was.clone(), false),
                    Applied::Read(complete) => (self.current(&edit.key)?, complete),
                    Applied::Settings => match written.get(&edit.key.id) {
                        Some(taken) => (Some(taken.clone()), true),
                        None => (edit.was.clone(), edit.to.is_none()),
                    },
                };
                Ok(Outcome { value, complete })
            })
            .collect()
    }

    /// Only a channel, which may be one every new setup starts with, and only
    /// while it is as it came: a channel the user described or filed mail in
    /// may be the only copy.
    fn expendable(&self, key: &Key, copy: &Value) -> Result<bool> {
        let id = key.id.as_str();
        let starter = |(name, about): &(&str, &str)| *name == id && copy["description"] == *about;
        if key.collection != Collection::Channel || !STARTERS.iter().any(starter) {
            return Ok(false);
        }
        let channel = self.channel(id)?;
        for account in self.store.list_accounts()? {
            let filings = self.store.channel_filings(account.id)?;
            if filings
                .iter()
                .any(|f| f.by == FiledBy::User && f.channel == channel)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// How one edit went.
enum Applied {
    /// This device's copy is now this; whether that is all of it.
    As(Option<Value>, bool),
    /// Its copy is to be read when all are done; whether that is all of it.
    Read(bool),
    /// The user changed the item since the snapshot: it waits.
    Changed,
    /// The settings are written together.
    Settings,
}

/// What the app has to be told of.
#[derive(Default)]
struct Changes {
    sets: Vec<ChangeSet>,
    filed: bool,
}

fn label_value(label: &Label) -> Result<Option<Value>> {
    if label.local == LabelPrefs::default() {
        return Ok(None);
    }
    let value = SyncedLabel {
        color: colors(label.local.color_override.as_ref()),
        notify: label.local.notify,
    };
    json(value).map(Some)
}

fn filing_value(filing: &Filing, channels: &BTreeMap<ChannelId, String>) -> Result<Option<Value>> {
    let Some(channel) = filing.channel.and_then(|c| channels.get(&c)) else {
        return Ok(None);
    };
    let value = SyncedFiling {
        channel: channel.clone(),
        by_user: filing.by == FiledBy::User,
        at: filing.at.0.max(0),
    };
    json(value).map(Some)
}

/// The same but for its place in the list, which moves when others do.
fn same_shared(a: Option<&Value>, b: Option<&Value>) -> bool {
    let placeless = |value: Option<&Value>| {
        let mut value = value.cloned();
        if let Some(fields) = value.as_mut().and_then(Value::as_object_mut) {
            fields.remove("position");
        }
        value
    };
    placeless(a) == placeless(b)
}

impl Device {
    fn apply_one(&self, edit: &Edit, changes: &mut Changes) -> Result<Applied> {
        let (key, id) = (&edit.key, edit.key.id.as_str());
        match key.collection {
            Collection::Settings => return Ok(Applied::Settings),
            // These check conversation by conversation.
            Collection::Filing => return self.put_filings(edit, changes),
            _ => {}
        }
        let now = self.current(key)?;
        let as_it_was = match key.collection {
            Collection::SharedLabel => same_shared(now.as_ref(), edit.was.as_ref()),
            // It comes with the first channel.
            Collection::Channel if id == GENERAL && edit.was.is_none() => true,
            _ => now == edit.was,
        };
        if !as_it_was && now != edit.to {
            return Ok(Applied::Changed);
        }
        let complete = match (key.collection, &edit.to) {
            (Collection::Account, Some(value)) => self.put_account(id, value)?,
            (Collection::Account, None) => self.remove_account(id)?,
            (Collection::Theme, value) => self.put_theme(id, value.as_ref())?,
            (Collection::Label, value) => self.put_label(id, value.as_ref())?,
            (Collection::SharedLabel, Some(value)) => self.put_shared(value)?,
            (Collection::SharedLabel, None) => self.remove_shared(id)?,
            (Collection::Channel, Some(value)) => self.put_channel(id, value)?,
            (Collection::Channel, None) => self.remove_channel(id, &mut changes.sets)?,
            (Collection::Settings | Collection::Filing, _) => true,
        };
        Ok(match key.collection {
            // Their places settle when all are done.
            Collection::Account | Collection::SharedLabel => Applied::Read(complete),
            _ => Applied::As(self.current(key)?, complete),
        })
    }

    /// This device's copy of one item, as in a snapshot.
    fn current(&self, key: &Key) -> Result<Option<Value>> {
        let id = key.id.as_str();
        match key.collection {
            Collection::Account => match self.account(id)? {
                Some(account) => self.account_value(&account).map(Some),
                None => Ok(None),
            },
            Collection::Theme if is_theme_id(id) => self.theme(id),
            Collection::Label => {
                let Some((email, name)) = id.split_once('/') else {
                    return Ok(None);
                };
                let Some(account) = self.account(email)? else {
                    return Ok(None);
                };
                let labels = self.store.list_labels(account.id)?;
                match labels.iter().find(|l| l.name == name) {
                    Some(label) => label_value(label),
                    None => Ok(None),
                }
            }
            Collection::SharedLabel => {
                let all = self.store.list_shared_labels()?;
                match all.iter().find(|s| s.name.trim().to_lowercase() == id) {
                    Some(shared) => self
                        .shared_value(shared, &self.store.list_accounts()?)
                        .map(Some),
                    None => Ok(None),
                }
            }
            Collection::Channel => {
                let all = self.store.channel_places()?;
                let own = all.into_iter().find(|(spec, _)| spec.name == id);
                own.map(|(spec, position)| {
                    json(SyncedChannel {
                        description: spec.description,
                        position,
                    })
                })
                .transpose()
            }
            Collection::Theme | Collection::Settings | Collection::Filing => Ok(None),
        }
    }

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
        // What is only on this computer goes nowhere: mail still to leave
        // leaves first, and a draft is sent or discarded by the user.
        let scope = AccountScope::One(account.id);
        let unsent = !self.store.list_mutations(scope)?.is_empty();
        if unsent
            || self
                .store
                .list_drafts(scope)?
                .iter()
                .any(|d| d.id.is_local())
        {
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
            if is_theme_id(id)
                && let Some(value) = self.theme(id)?
            {
                items.insert(Key::new(Collection::Theme, id), value);
            }
        }
        Ok(())
    }

    /// A theme file. `null` if it is there and can't be synced: too large, not
    /// text, or empty because it is being written.
    fn theme(&self, id: &str) -> Result<Option<Value>> {
        let bytes = match std::fs::read(self.themes.join(format!("{id}.toml"))) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let usable = !bytes.is_empty() && bytes.len() <= THEME_MAX_BYTES;
        Ok(Some(match String::from_utf8(bytes) {
            Ok(toml) if usable => serde_json::json!({ "toml": toml }),
            _ => Value::Null,
        }))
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

    fn shared_value(&self, shared: &SharedLabel, accounts: &[Account]) -> Result<Value> {
        let mut linked = BTreeMap::new();
        for link in &shared.links {
            let Some(account) = accounts.iter().find(|a| a.id == link.account_id) else {
                continue;
            };
            let labels = self.store.list_labels(account.id)?;
            if let Some(label) = labels.into_iter().find(|l| l.id == link.label_id) {
                linked.insert(account.email.clone(), label.name);
            }
        }
        json(SyncedShared {
            accounts: linked,
            color: colors(shared.color.as_ref()),
            position: shared.position,
            show_in_sidebar: shared.show_in_sidebar,
            name: shared.name.clone(),
        })
    }

    /// Put the shared labels where the account has them, and tell the app if
    /// any of them changed.
    fn order_shared(&self, edits: &[Edit], before: &[SharedLabel]) -> Result<()> {
        let mut all = self.store.list_shared_labels()?;
        if all == before {
            return Ok(());
        }
        let place = |shared: &SharedLabel| {
            let id = shared.name.trim().to_lowercase();
            let edit = edits
                .iter()
                .find(|e| e.key.collection == Collection::SharedLabel && e.key.id == id);
            let place = edit.and_then(|e| e.to.as_ref()?["position"].as_u64());
            place.unwrap_or(shared.position.into())
        };
        all.sort_by_key(|shared| (place(shared), shared.position));
        let order: Vec<_> = all.iter().map(|s| s.id).collect();
        self.service.reorder_shared_labels(&order)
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

    /// Conversation by conversation: one that was filed here since the snapshot
    /// is an edit, and stays.
    fn put_filings(&self, edit: &Edit, changes: &mut Changes) -> Result<Applied> {
        let id = edit.key.id.as_str();
        let email = id.split_once('/').map_or(id, |(email, _)| email);
        let Some(account) = self.account(email)? else {
            return Ok(Applied::As(None, edit.to.is_none()));
        };
        let wanted: BTreeMap<String, SyncedFiling> = match &edit.to {
            Some(value) => parse(value)?,
            None => BTreeMap::new(),
        };
        let names = self.channels()?;
        let ids: BTreeMap<&str, ChannelId> =
            names.iter().map(|(id, n)| (n.as_str(), *id)).collect();
        // What each conversation is filed as now.
        let mut mine: BTreeMap<String, Value> = BTreeMap::new();
        for filing in self.store.channel_filings(account.id)? {
            let thread = filing.thread.thread_id.as_str();
            if bucket(email, thread) == id
                && let Some(value) = filing_value(&filing, &names)?
            {
                mine.insert(thread.to_owned(), value);
            }
        }
        let was = |thread: &str| edit.was.as_ref().and_then(|was| was.get(thread));

        let mut complete = true;
        let mut applied = Map::new();
        let mut filings = Vec::new();
        for (thread, filing) in &wanted {
            let Some(channel) = ids.get(filing.channel.as_str()) else {
                complete = false;
                continue;
            };
            let value = json(filing)?;
            let now = mine.get(thread);
            if now == was(thread) && now != Some(&value) {
                filings.push(Filing {
                    thread: ThreadKey::new(account.id, ThreadId::new(thread.as_str())),
                    channel: Some(*channel),
                    by: if filing.by_user {
                        FiledBy::User
                    } else {
                        FiledBy::Sorter
                    },
                    at: Timestamp(filing.at),
                });
            }
            applied.insert(thread.clone(), value);
        }
        for (thread, now) in &mine {
            if !wanted.contains_key(thread) && was(thread) == Some(now) {
                filings.push(Filing {
                    thread: ThreadKey::new(account.id, ThreadId::new(thread.as_str())),
                    channel: None,
                    by: FiledBy::Sorter,
                    at: Timestamp(0),
                });
            }
        }
        if !filings.is_empty() {
            changes.filed = true;
            changes
                .sets
                .extend(self.store.put_channel_filings(&filings)?);
        }
        let applied = (!applied.is_empty()).then_some(Value::Object(applied));
        Ok(Applied::As(applied, complete))
    }
}

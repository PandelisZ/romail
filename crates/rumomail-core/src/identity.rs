//! Sender identities ("send as" addresses) and the one answer to "is this
//! address me?".
//!
//! Every account has at least one identity: its primary address. Gmail API
//! accounts add the send-as aliases Gmail reports
//! (`users.settings.sendAs.list`, imported read-only); any account can have
//! identities the user adds by hand (address, name, reply-to, optional
//! signature). The composer's From picker lists them all, and a reply starts
//! from the identity the original was addressed to ([`reply_identity`]).
//!
//! [`Me`] is built from every account and every identity. Anything that asks
//! "is this mine?" (thread participants shown as "me", Sent and Waiting
//! detection, reply-all, contacts, learning signals, the MCP tools) asks it,
//! so an alias counts as the user everywhere.
//!
//! Plus-addressing: `ada+news@example.com` is the user when
//! `ada@example.com` is one of their addresses and the tagged form is not an
//! identity of its own.

use crate::contacts::normalize_email;
use crate::ids::AccountId;
use crate::model::{Account, Address, Message};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Where an identity came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentitySource {
    /// The account's own address (never stored as a row unless Gmail
    /// reports it).
    Primary,
    /// Imported from Gmail's send-as list; read-only in RumoMail.
    Gmail,
    /// Added by the user in Settings › Accounts.
    #[default]
    Manual,
}

impl IdentitySource {
    /// Stable code for the store.
    pub fn code(self) -> i64 {
        match self {
            IdentitySource::Primary => 0,
            IdentitySource::Gmail => 1,
            IdentitySource::Manual => 2,
        }
    }

    pub fn from_code(code: i64) -> Self {
        match code {
            0 => IdentitySource::Primary,
            1 => IdentitySource::Gmail,
            _ => IdentitySource::Manual,
        }
    }
}

/// One address the user can send as.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub account_id: AccountId,
    /// The address, lower-cased and trimmed. Unique per account.
    pub email: String,
    /// Display name for the From header; empty = the account's name.
    #[serde(default)]
    pub name: String,
    /// Address for the `Reply-To` header, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// Plain-text signature for mail from this identity; `None` = the
    /// account's signature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    pub source: IdentitySource,
    /// The identity new mail of the account starts from. Exactly one per
    /// account after [`resolve_identities`].
    #[serde(default)]
    pub is_default: bool,
    /// False for a Gmail alias whose verification is still pending (Gmail
    /// would rewrite the From header): listed, but marked.
    #[serde(default = "yes")]
    pub verified: bool,
    /// Order within the account (after the primary address).
    #[serde(default)]
    pub position: u32,
}

fn yes() -> bool {
    true
}

impl Identity {
    /// A manual identity, ready to save.
    pub fn manual(account_id: AccountId, email: &str, name: &str) -> Self {
        Self {
            account_id,
            email: normalize_email(email),
            name: name.trim().to_owned(),
            source: IdentitySource::Manual,
            verified: true,
            ..Self::default()
        }
    }

    /// The account's primary address as an identity.
    pub fn primary(account: &Account) -> Self {
        Self {
            account_id: account.id,
            email: normalize_email(&account.email),
            name: String::new(),
            reply_to: None,
            signature: None,
            source: IdentitySource::Primary,
            is_default: false,
            verified: true,
            position: 0,
        }
    }

    /// Whether this is the account's own address.
    pub fn is_primary_of(&self, account: &Account) -> bool {
        self.account_id == account.id && self.email.eq_ignore_ascii_case(account.email.trim())
    }

    /// Only identities the user added can be edited or removed.
    pub fn is_editable(&self) -> bool {
        self.source == IdentitySource::Manual
    }

    /// The display name, falling back to the account's.
    pub fn display_name<'a>(&'a self, account: Option<&'a Account>) -> &'a str {
        let own = self.name.trim();
        if !own.is_empty() {
            return own;
        }
        account.map_or("", |a| a.display_name.trim())
    }

    /// The `From` address.
    pub fn from_address(&self, account: Option<&Account>) -> Address {
        Address::new(self.display_name(account), self.email.clone())
    }

    /// The `Reply-To` address, if set and plausible.
    pub fn reply_to_address(&self) -> Option<Address> {
        self.reply_to
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .and_then(Address::parse)
    }

    /// The signature to use, given the account's.
    pub fn signature_or<'a>(&'a self, account_signature: &'a str) -> &'a str {
        self.signature.as_deref().unwrap_or(account_signature)
    }

    /// Check what a user typed before saving.
    pub fn validate(&self) -> crate::Result<()> {
        if Address::parse(&self.email).is_none_or(|a| a.email != self.email) {
            return Err(crate::Error::Invalid(format!(
                "\"{}\" is not an email address",
                self.email
            )));
        }
        if let Some(reply_to) = self.reply_to.as_deref().map(str::trim)
            && !reply_to.is_empty()
            && Address::parse(reply_to).is_none()
        {
            return Err(crate::Error::Invalid(format!(
                "\"{reply_to}\" is not a valid reply-to address"
            )));
        }
        Ok(())
    }
}

/// An identity as a mail server reports it (Gmail `SendAs`), before it is
/// stored.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteIdentity {
    pub email: String,
    pub name: String,
    pub reply_to: Option<String>,
    pub is_primary: bool,
    pub is_default: bool,
    pub verified: bool,
}

/// The settings key holding the user's own choice of default identity for
/// an account (an address; absent = the server's default, else the primary).
pub fn default_identity_key(account: AccountId) -> String {
    format!("identity.default.{}", account.0)
}

/// The full, ordered identity list of `account`: the primary address first
/// (from a stored row when Gmail reported one, else synthesised), then the
/// stored identities by position, with exactly one default:
/// `local_default` when it names one of them, else a stored default, else
/// the primary address.
pub fn resolve_identities(
    account: &Account,
    stored: &[Identity],
    local_default: Option<&str>,
) -> Vec<Identity> {
    let primary_email = normalize_email(&account.email);
    let mut out: Vec<Identity> = Vec::with_capacity(stored.len() + 1);
    let mut primary = stored
        .iter()
        .find(|i| i.account_id == account.id && i.email == primary_email)
        .cloned()
        .unwrap_or_else(|| Identity::primary(account));
    primary.verified = true;
    out.push(primary);
    let mut rest: Vec<&Identity> = stored
        .iter()
        .filter(|i| i.account_id == account.id && i.email != primary_email)
        .collect();
    rest.sort_by(|a, b| (a.position, &a.email).cmp(&(b.position, &b.email)));
    let mut seen = vec![primary_email];
    for identity in rest {
        if seen.contains(&identity.email) {
            continue;
        }
        seen.push(identity.email.clone());
        out.push(identity.clone());
    }
    let local = local_default
        .map(normalize_email)
        .and_then(|email| out.iter().position(|i| i.email == email));
    let chosen = local
        .or_else(|| {
            // A manual default (set before the local choice existed) wins
            // over Gmail's.
            out.iter()
                .position(|i| i.is_default && i.source == IdentitySource::Manual)
        })
        .or_else(|| out.iter().position(|i| i.is_default))
        .unwrap_or(0);
    for (index, identity) in out.iter_mut().enumerate() {
        identity.is_default = index == chosen;
    }
    out
}

/// In-memory identity storage with the store's rules, for the stores that
/// keep everything in memory (test and demo providers). `SqliteStore`
/// implements the same rules in SQL.
pub mod memory {
    use super::*;

    /// Insert or update a manual identity; imported ones are refused.
    pub fn save(list: &mut Vec<Identity>, identity: &Identity) -> crate::Result<()> {
        identity.validate()?;
        let mut identity = identity.clone();
        identity.email = normalize_email(&identity.email);
        match list
            .iter_mut()
            .find(|i| i.account_id == identity.account_id && i.email == identity.email)
        {
            Some(old) if old.source == IdentitySource::Gmail => Err(crate::Error::Invalid(
                "this address comes from Gmail's \"Send mail as\" settings; change it there".into(),
            )),
            Some(old) => {
                old.name = identity.name.trim().to_owned();
                old.reply_to = identity.reply_to;
                old.signature = identity.signature;
                Ok(())
            }
            None => {
                identity.source = IdentitySource::Manual;
                identity.is_default = false;
                identity.position = list
                    .iter()
                    .filter(|i| i.account_id == identity.account_id)
                    .map(|i| i.position + 1)
                    .max()
                    .unwrap_or(1)
                    .max(1);
                list.push(identity);
                Ok(())
            }
        }
    }

    /// Remove a manual identity; whether one was removed.
    pub fn delete(list: &mut Vec<Identity>, account: AccountId, email: &str) -> bool {
        let email = normalize_email(email);
        let before = list.len();
        list.retain(|i| {
            !(i.account_id == account && i.email == email && i.source == IdentitySource::Manual)
        });
        list.len() != before
    }

    /// Make the account's imported identities what the server reported;
    /// whether anything changed.
    pub fn replace_remote(
        list: &mut Vec<Identity>,
        account: AccountId,
        remote: &[RemoteIdentity],
    ) -> bool {
        let before = list.clone();
        list.retain(|i| !(i.account_id == account && i.source == IdentitySource::Gmail));
        for (index, r) in remote.iter().enumerate() {
            let email = normalize_email(&r.email);
            if email.is_empty()
                || list
                    .iter()
                    .any(|i| i.account_id == account && i.email == email)
            {
                continue;
            }
            list.push(Identity {
                account_id: account,
                email,
                name: r.name.trim().to_owned(),
                reply_to: r.reply_to.clone().filter(|v| !v.trim().is_empty()),
                signature: None,
                source: IdentitySource::Gmail,
                is_default: r.is_default,
                verified: r.verified || r.is_primary,
                position: if r.is_primary { 0 } else { index as u32 + 1 },
            });
        }
        *list != before
    }
}

/// `user+tag@domain` -> `user@domain`; `None` without a tag.
pub fn strip_plus_tag(email: &str) -> Option<String> {
    let email = normalize_email(email);
    let (local, domain) = email.rsplit_once('@')?;
    let (base, _tag) = local.split_once('+')?;
    if base.is_empty() || domain.is_empty() {
        return None;
    }
    Some(format!("{base}@{domain}"))
}

/// Headers in which receiving servers record the envelope recipient.
pub const ENVELOPE_HEADERS: [&str; 3] = ["Delivered-To", "X-Original-To", "Envelope-To"];

/// The addresses in one raw envelope header value (`a@b`, `<a@b>`, several
/// separated by commas), lower-cased; appended to `out` without repeats.
pub fn push_envelope_addresses(raw: &str, out: &mut Vec<String>) {
    for part in raw.split([',', ';']) {
        let candidate = match (part.find('<'), part.rfind('>')) {
            (Some(open), Some(close)) if open < close => &part[open + 1..close],
            _ => part,
        };
        let email =
            normalize_email(candidate.trim_matches(|c: char| c.is_whitespace() || c == '"'));
        if email.is_empty() || email.contains(char::is_whitespace) {
            continue;
        }
        if Address::parse(&email).is_some() && !out.contains(&email) {
            out.push(email);
        }
    }
}

/// Every address of the user, across accounts: the answer to "is this me?".
///
/// Cheap to clone (one map); build it once per refresh of the accounts and
/// identities and share it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Me {
    /// Normalised address -> the account it belongs to (the first account
    /// listing it, in sidebar order).
    addresses: HashMap<String, AccountId>,
}

impl Me {
    /// From the accounts and every account's identities.
    pub fn new(accounts: &[Account], identities: &[Identity]) -> Self {
        let mut me = Me::default();
        for account in accounts {
            me.insert(&account.email, account.id);
        }
        for identity in identities {
            me.insert(&identity.email, identity.account_id);
        }
        me
    }

    /// From bare addresses (tests, callers that only know addresses).
    pub fn from_emails<'a>(emails: impl IntoIterator<Item = (&'a str, AccountId)>) -> Self {
        let mut me = Me::default();
        for (email, account) in emails {
            me.insert(email, account);
        }
        me
    }

    /// One address (the single-account case).
    pub fn single(email: &str) -> Self {
        Self::from_emails([(email, AccountId(0))])
    }

    fn insert(&mut self, email: &str, account: AccountId) {
        let email = normalize_email(email);
        if !email.is_empty() {
            self.addresses.entry(email).or_insert(account);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.addresses.is_empty()
    }

    /// Whether `email` is one of the user's addresses (case-insensitive;
    /// `user+tag@` counts when `user@` is theirs).
    pub fn is_me(&self, email: &str) -> bool {
        self.account_of(email).is_some()
    }

    /// The account an address of the user's belongs to.
    pub fn account_of(&self, email: &str) -> Option<AccountId> {
        let email = normalize_email(email);
        if email.is_empty() {
            return None;
        }
        if let Some(account) = self.addresses.get(&email) {
            return Some(*account);
        }
        strip_plus_tag(&email).and_then(|base| self.addresses.get(&base).copied())
    }

    /// Whether `address` is the user.
    pub fn is_me_address(&self, address: &Address) -> bool {
        self.is_me(&address.email)
    }

    /// Every address, sorted (stable output for prompts and tools).
    pub fn emails(&self) -> Vec<String> {
        let mut out: Vec<String> = self.addresses.keys().cloned().collect();
        out.sort();
        out
    }
}

/// The identity a reply to (or forward of) `message`, held by `account`,
/// starts from.
///
/// 1. A message the user sent: the identity it was sent from.
/// 2. Otherwise the first of `To`, then `Cc`, then `Delivered-To` /
///    `X-Original-To` that is exactly one of the identities
///    (case-insensitive), preferring `account`'s own identities.
/// 3. Then the same order again, matching `user+tag@` to `user@`.
/// 4. Otherwise `account`'s default identity.
///
/// `identities` is every account's resolved list ([`resolve_identities`]).
/// `None` only when `account` has no identities at all.
pub fn reply_identity<'a>(
    identities: &'a [Identity],
    account: AccountId,
    message: &Message,
) -> Option<&'a Identity> {
    let exact = |email: &str| -> Option<&'a Identity> {
        let email = normalize_email(email);
        identities
            .iter()
            .filter(|i| i.email == email)
            .min_by_key(|i| i.account_id != account)
    };
    let tagged = |email: &str| -> Option<&'a Identity> {
        strip_plus_tag(email).and_then(|base| exact(&base))
    };
    if let Some(identity) = exact(&message.from.email) {
        return Some(identity);
    }
    let addressed: Vec<&str> = message
        .to
        .iter()
        .chain(&message.cc)
        .map(|a| a.email.as_str())
        .chain(message.delivered_to.iter().map(String::as_str))
        .collect();
    addressed
        .iter()
        .find_map(|email| exact(email))
        .or_else(|| addressed.iter().find_map(|email| tagged(email)))
        .or_else(|| {
            identities
                .iter()
                .find(|i| i.account_id == account && i.is_default)
        })
        .or_else(|| identities.iter().find(|i| i.account_id == account))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Account;

    fn account(id: i64, email: &str) -> Account {
        Account {
            id: AccountId(id),
            email: email.into(),
            display_name: format!("User {id}"),
            position: id as u32,
            color_index: 0,
            alias: None,
            color: None,
            notify: Default::default(),
            signature: String::new(),
            authenticated: true,
            created_at: crate::Timestamp::ZERO,
            connection: Default::default(),
        }
    }

    fn gmail(account: i64, email: &str, default: bool) -> Identity {
        Identity {
            account_id: AccountId(account),
            email: email.into(),
            source: IdentitySource::Gmail,
            is_default: default,
            verified: true,
            ..Identity::default()
        }
    }

    fn message(from: &str, to: &[&str], cc: &[&str], delivered: &[&str]) -> Message {
        Message {
            account_id: AccountId(1),
            id: crate::MessageId::new("m"),
            thread_id: crate::ThreadId::new("t"),
            from: Address::bare(from),
            to: to.iter().map(|e| Address::bare(*e)).collect(),
            cc: cc.iter().map(|e| Address::bare(*e)).collect(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: String::new(),
            snippet: String::new(),
            date: crate::Timestamp::ZERO,
            label_ids: Vec::new(),
            size_estimate: 0,
            rfc822_message_id: None,
            in_reply_to: None,
            references: Vec::new(),
            attachments: Vec::new(),
            history_id: None,
            unsubscribe: None,
            delivered_to: delivered.iter().map(|e| e.to_string()).collect(),
        }
    }

    fn all() -> Vec<Identity> {
        let a = account(1, "ada@work.example");
        let b = account(2, "ada@home.example");
        let mut out = resolve_identities(
            &a,
            &[
                gmail(1, "ada@work.example", false),
                gmail(1, "sales@work.example", false),
                Identity::manual(AccountId(1), "ada@alias.example", "Ada (alias)"),
            ],
            None,
        );
        out.extend(resolve_identities(
            &b,
            &[Identity::manual(AccountId(2), "hello@home.example", "")],
            Some("hello@home.example"),
        ));
        out
    }

    #[test]
    fn the_primary_comes_first_and_exactly_one_default_is_chosen() {
        let a = account(1, "Ada@Work.example");
        let list = resolve_identities(
            &a,
            &[
                gmail(1, "sales@work.example", true),
                Identity::manual(AccountId(1), "zed@work.example", ""),
            ],
            None,
        );
        assert_eq!(list[0].email, "ada@work.example");
        assert_eq!(list[0].source, IdentitySource::Primary);
        assert_eq!(list.iter().filter(|i| i.is_default).count(), 1, "{list:?}");
        assert!(list[1].is_default, "Gmail's default is kept");
        // The local choice wins.
        let list = resolve_identities(
            &a,
            &[gmail(1, "sales@work.example", true)],
            Some("ADA@work.example"),
        );
        assert!(list[0].is_default && !list[1].is_default);
        // Nothing stored: the primary is the default.
        let list = resolve_identities(&a, &[], None);
        assert_eq!(list.len(), 1);
        assert!(list[0].is_default);
    }

    #[test]
    fn me_knows_every_alias_and_plus_tags() {
        let accounts = [
            account(1, "ada@work.example"),
            account(2, "ada@home.example"),
        ];
        let me = Me::new(&accounts, &all());
        assert!(me.is_me("ADA@work.example "));
        assert!(me.is_me("sales@work.example"));
        assert!(me.is_me("hello@home.example"));
        assert!(me.is_me("ada+news@home.example"));
        assert!(!me.is_me("bob@work.example"));
        assert!(!me.is_me(""));
        assert_eq!(me.account_of("hello@home.example"), Some(AccountId(2)));
        assert_eq!(strip_plus_tag("a+b+c@x.org").as_deref(), Some("a@x.org"));
        assert_eq!(strip_plus_tag("+b@x.org"), None);
        assert_eq!(strip_plus_tag("ab@x.org"), None);
    }

    #[test]
    fn a_reply_starts_from_the_identity_the_original_was_addressed_to() {
        let ids = all();
        let pick = |m: &Message| reply_identity(&ids, AccountId(1), m).map(|i| i.email.clone());
        // Exact To.
        let m = message("bob@x.org", &["Sales@work.example"], &[], &[]);
        assert_eq!(pick(&m).as_deref(), Some("sales@work.example"));
        // To beats Cc; Cc used when To has none.
        let m = message(
            "bob@x.org",
            &["team@x.org", "ada@alias.example"],
            &["sales@work.example"],
            &[],
        );
        assert_eq!(pick(&m).as_deref(), Some("ada@alias.example"));
        let m = message("bob@x.org", &["team@x.org"], &["sales@work.example"], &[]);
        assert_eq!(pick(&m).as_deref(), Some("sales@work.example"));
        // Delivered-To when the visible headers name a list.
        let m = message("bob@x.org", &["list@x.org"], &[], &["ada@alias.example"]);
        assert_eq!(pick(&m).as_deref(), Some("ada@alias.example"));
        // Plus-addressing, only when nothing matches exactly.
        let m = message("bob@x.org", &["sales+q4@work.example"], &[], &[]);
        assert_eq!(pick(&m).as_deref(), Some("sales@work.example"));
        let m = message(
            "bob@x.org",
            &["sales+q4@work.example"],
            &[],
            &["ada@alias.example"],
        );
        assert_eq!(pick(&m).as_deref(), Some("ada@alias.example"));
        // Another account's identity.
        let m = message("bob@x.org", &["hello@home.example"], &[], &[]);
        let picked = reply_identity(&ids, AccountId(1), &m).unwrap();
        assert_eq!(picked.account_id, AccountId(2));
        // My own sent message: the identity it was sent from.
        let m = message("sales@work.example", &["bob@x.org"], &[], &[]);
        assert_eq!(pick(&m).as_deref(), Some("sales@work.example"));
        // Fallback: the account's default.
        let m = message("bob@x.org", &["someone@else.org"], &[], &[]);
        assert_eq!(pick(&m).as_deref(), Some("ada@work.example"));
        let picked = reply_identity(&ids, AccountId(2), &m).unwrap();
        assert_eq!(picked.email, "hello@home.example", "the local default");
    }

    #[test]
    fn envelope_headers_are_read_leniently() {
        let mut out = Vec::new();
        push_envelope_addresses("Ada@Alias.example", &mut out);
        push_envelope_addresses(" <ada@alias.example>, other@x.org ", &mut out);
        push_envelope_addresses("not an address", &mut out);
        assert_eq!(out, vec!["ada@alias.example", "other@x.org"]);
    }

    #[test]
    fn identities_validate_what_was_typed() {
        let mut i = Identity::manual(AccountId(1), "Ada@Example.com", " Ada ");
        assert_eq!(i.email, "ada@example.com");
        assert_eq!(i.name, "Ada");
        assert!(i.validate().is_ok());
        i.reply_to = Some("not an address".into());
        assert!(i.validate().is_err());
        i.reply_to = Some("Replies <r@example.com>".into());
        assert!(i.validate().is_ok());
        assert_eq!(i.reply_to_address().unwrap().email, "r@example.com");
        let bad = Identity::manual(AccountId(1), "nope", "");
        assert!(bad.validate().is_err());
    }
}

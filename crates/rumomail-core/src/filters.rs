//! Gmail server-side settings RumoMail manages: **filters**
//! (`users.settings.filters`) and the **vacation responder**
//! (`users.settings.vacation`), plus **blocked senders**.
//!
//! ## Availability
//!
//! Filters and the vacation responder exist only on **Gmail API** accounts
//! (`Capabilities::server_filters`, `vacation_responder`), and need the OAuth
//! scope [`crate::config::GMAIL_SETTINGS_SCOPE`] (`gmail.settings.basic`).
//!
//! * IMAP accounts: `MailService` methods answer `Error::Unsupported`; the
//!   UI and MCP check `Capabilities::availability` first and show its
//!   explanation instead of the feature.
//! * Gmail API accounts authorised before the scope was requested:
//!   `Capabilities::needs_reauthorization` is set, calls answer
//!   `Error::MissingScope`, and the UI offers "Re-authorise"
//!   (`MailService::begin_reauthorize`) in place of the feature.
//!
//! ## Flow
//!
//! * The server is the source of truth. `MailService::refresh_mail_settings`
//!   **[network]** downloads both into the store (`MailStore::replace_filters`,
//!   `MailStore::put_vacation`); the worker also does it once after sign-in
//!   and when the settings screen opens.
//! * Edits are optimistic and queued like everything else:
//!   `Mutation::CreateFilter { filter_id: "local:…", spec }`,
//!   `Mutation::DeleteFilter`, `Mutation::UpdateVacation`. Gmail has no
//!   "update filter": editing is delete + create (the service queues both).
//! * **Block sender** works on every account as a local rule
//!   ([`BlockedSender`]); where filters exist it is also a Gmail filter
//!   ([`FilterSpec::block_sender`]).
//!
//! A filter only affects mail that arrives after it exists; Gmail does not
//! apply it to existing conversations.

use crate::error::{Error, Result};
use crate::ids::{AccountId, FilterId, LabelId};
use crate::model::{Address, system_labels};
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

/// Gmail's `Filter.criteria`. Empty strings are treated as absent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterCriteria {
    /// Sender (address, name or domain; Gmail matches loosely).
    pub from: Option<String>,
    /// Any recipient (To, Cc, Bcc).
    pub to: Option<String>,
    /// Words in the subject.
    pub subject: Option<String>,
    /// "Has the words": a Gmail search query.
    pub query: Option<String>,
    /// "Doesn't have": a Gmail search query that must not match.
    pub negated_query: Option<String>,
    pub has_attachment: bool,
    pub exclude_chats: bool,
    /// Size condition, bytes.
    pub size: Option<FilterSize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FilterSize {
    pub comparison: SizeComparison,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizeComparison {
    Larger,
    Smaller,
}

impl FilterCriteria {
    pub fn is_empty(&self) -> bool {
        let blank = |v: &Option<String>| v.as_deref().is_none_or(|s| s.trim().is_empty());
        blank(&self.from)
            && blank(&self.to)
            && blank(&self.subject)
            && blank(&self.query)
            && blank(&self.negated_query)
            && !self.has_attachment
            && self.size.is_none()
    }
}

/// Gmail's `Filter.action`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterAction {
    /// Labels to add. System ids express the usual choices: `STARRED`
    /// (star it), `IMPORTANT`, `TRASH` (delete it), a category id.
    pub add_label_ids: Vec<LabelId>,
    /// Labels to remove: `INBOX` (skip the Inbox), `UNREAD` (mark as read),
    /// `SPAM` (never send to spam), `IMPORTANT` (never mark important).
    pub remove_label_ids: Vec<LabelId>,
    /// Forward to this address. **Read-only in RumoMail**: shown for filters
    /// made elsewhere; creating one needs a verified forwarding address and
    /// a wider scope, so [`FilterSpec::validate`] refuses it.
    pub forward: Option<String>,
}

impl FilterAction {
    pub fn is_empty(&self) -> bool {
        self.add_label_ids.is_empty() && self.remove_label_ids.is_empty() && self.forward.is_none()
    }
}

/// What the user enters to create a filter (and what a queued
/// `Mutation::CreateFilter` carries).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FilterSpec {
    pub criteria: FilterCriteria,
    pub action: FilterAction,
}

impl FilterSpec {
    /// Check a filter before queueing it. `Error::Invalid` (user-presentable)
    /// when it has no criteria, no action, a forward action, or a label on
    /// both sides.
    pub fn validate(&self) -> Result<()> {
        if self.criteria.is_empty() {
            return Err(Error::Invalid(
                "A filter needs at least one condition.".into(),
            ));
        }
        if self.action.forward.is_some() {
            return Err(Error::Invalid(
                "Forwarding filters can only be created in Gmail's own settings.".into(),
            ));
        }
        if self.action.is_empty() {
            return Err(Error::Invalid("A filter needs at least one action.".into()));
        }
        if let Some(both) = self
            .action
            .add_label_ids
            .iter()
            .find(|l| self.action.remove_label_ids.contains(l))
        {
            return Err(Error::Invalid(format!(
                "The filter both adds and removes the label {both}."
            )));
        }
        Ok(())
    }

    /// The filter behind "Block sender": mail from exactly this address goes
    /// straight to Trash. (Gmail's own Block button sends to Spam, which the
    /// filter API does not allow as an action; Trash keeps the mail
    /// recoverable for 30 days and out of every view.) `Error::Invalid` if
    /// `email` is not an address.
    pub fn block_sender(email: &str) -> Result<FilterSpec> {
        let address = Address::parse(email)
            .ok_or_else(|| Error::Invalid(format!("\"{email}\" is not an e-mail address.")))?;
        Ok(FilterSpec {
            criteria: FilterCriteria {
                from: Some(address.email.trim().to_ascii_lowercase()),
                ..FilterCriteria::default()
            },
            action: FilterAction {
                add_label_ids: vec![LabelId::new(system_labels::TRASH)],
                remove_label_ids: Vec::new(),
                forward: None,
            },
        })
    }

    /// The address this filter blocks, if it has exactly the shape
    /// [`FilterSpec::block_sender`] produces (so a hand-made "from X, delete
    /// it" filter counts as a block too).
    pub fn blocked_sender(&self) -> Option<&str> {
        let c = &self.criteria;
        let only_from = FilterCriteria {
            from: c.from.clone(),
            ..FilterCriteria::default()
        };
        let trash_only = self.action.add_label_ids.len() == 1
            && self.action.add_label_ids[0].as_str() == system_labels::TRASH
            && self.action.forward.is_none();
        match c.from.as_deref() {
            Some(from) if *c == only_from && trash_only && from.contains('@') => Some(from),
            _ => None,
        }
    }

    /// Replace label id `from` by `to` in the action. Returns whether
    /// anything changed (`Mutation::rebind_label`).
    pub fn rebind_label(&mut self, from: &LabelId, to: &LabelId) -> bool {
        let mut changed = false;
        for id in self
            .action
            .add_label_ids
            .iter_mut()
            .chain(self.action.remove_label_ids.iter_mut())
        {
            if id == from {
                *id = to.clone();
                changed = true;
            }
        }
        changed
    }
}

/// A filter in the cache.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    pub account_id: AccountId,
    pub id: FilterId,
    #[serde(flatten)]
    pub spec: FilterSpec,
}

/// A filter as the server describes it (`MailBackend::list_filters`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFilter {
    pub id: FilterId,
    #[serde(flatten)]
    pub spec: FilterSpec,
}

/// Gmail's `VacationSettings`. RumoMail edits the plain-text response only;
/// an HTML response set elsewhere is shown as text and replaced on save.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VacationSettings {
    pub enabled: bool,
    pub subject: String,
    /// Plain text, `\n` line endings.
    pub body: String,
    /// Only answer people in the user's contacts.
    pub contacts_only: bool,
    /// Only answer people in the user's own domain (Workspace accounts).
    pub domain_only: bool,
    /// First day the responder is active; `None` = from now.
    pub start: Option<Timestamp>,
    /// End of the last active day; `None` = until switched off.
    pub end: Option<Timestamp>,
}

impl VacationSettings {
    /// Check before queueing. An enabled responder needs a subject or a
    /// body, and `end` must be after `start`.
    pub fn validate(&self) -> Result<()> {
        if self.enabled && self.subject.trim().is_empty() && self.body.trim().is_empty() {
            return Err(Error::Invalid(
                "Write a subject or a message for the automatic reply.".into(),
            ));
        }
        if let (Some(start), Some(end)) = (self.start, self.end)
            && end <= start
        {
            return Err(Error::Invalid(
                "The last day must be after the first day.".into(),
            ));
        }
        Ok(())
    }

    /// Whether the responder answers mail arriving at `now`.
    pub fn active_at(&self, now: Timestamp) -> bool {
        self.enabled && self.start.is_none_or(|s| now >= s) && self.end.is_none_or(|e| now < e)
    }
}

/// A sender the user blocked in one account.
///
/// Blocking always creates this **local rule**: the sync worker moves newly
/// arrived mail from the address to Trash (through the outbox) and does not
/// announce it. On accounts whose backend has server-side filters
/// (`Capabilities::server_filters`) the service additionally queues the
/// Gmail filter [`FilterSpec::block_sender`], so the block also works while
/// RumoMail is not running, and records its id here. On IMAP accounts the
/// local rule is all there is, and the UI says so
/// (`Feature::ServerFilters` availability).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedSender {
    pub account_id: AccountId,
    /// Lower-cased address.
    pub email: String,
    pub created_at: Timestamp,
    /// The Gmail filter enforcing the block on the server, if any (may be
    /// `local:` while its creation is queued).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_id: Option<FilterId>,
}

impl BlockedSender {
    /// `Error::Invalid` if `email` is not an address.
    pub fn new(account_id: AccountId, email: &str, now: Timestamp) -> Result<Self> {
        let address = Address::parse(email)
            .ok_or_else(|| Error::Invalid(format!("\"{email}\" is not an e-mail address.")))?;
        Ok(Self {
            account_id,
            email: address.email.trim().to_ascii_lowercase(),
            created_at: now,
            filter_id: None,
        })
    }

    /// Whether the block is enforced by the server too.
    pub fn on_server(&self) -> bool {
        self.filter_id.as_ref().is_some_and(|id| !id.is_local())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation() {
        let mut spec = FilterSpec::default();
        assert!(spec.validate().is_err(), "no criteria");
        spec.criteria.from = Some("news@example.com".into());
        assert!(spec.validate().is_err(), "no action");
        spec.action.remove_label_ids = vec![LabelId::new("INBOX")];
        assert!(spec.validate().is_ok());
        spec.action.add_label_ids = vec![LabelId::new("INBOX")];
        assert!(spec.validate().is_err(), "adds and removes INBOX");
        spec.action.add_label_ids = vec![LabelId::new("Label_1")];
        spec.action.forward = Some("x@example.com".into());
        assert!(spec.validate().is_err(), "forwarding is read-only");
        // Whitespace is not a condition; an attachment flag is.
        let blank = FilterCriteria {
            query: Some("  ".into()),
            ..FilterCriteria::default()
        };
        assert!(blank.is_empty());
        let attach = FilterCriteria {
            has_attachment: true,
            ..FilterCriteria::default()
        };
        assert!(!attach.is_empty());
    }

    #[test]
    fn block_sender_shape_round_trips() {
        let spec = FilterSpec::block_sender("  Spammer <LOUD@Example.com> ").unwrap();
        assert_eq!(spec.criteria.from.as_deref(), Some("loud@example.com"));
        assert_eq!(spec.blocked_sender(), Some("loud@example.com"));
        assert!(spec.validate().is_ok());
        assert!(FilterSpec::block_sender("not an address").is_err());

        // Other filters are not blocks.
        let mut other = spec.clone();
        other.criteria.subject = Some("sale".into());
        assert_eq!(other.blocked_sender(), None);
        let mut archive = spec.clone();
        archive.action.add_label_ids = vec![LabelId::new("Label_1")];
        assert_eq!(archive.blocked_sender(), None);
        let mut domain = spec;
        domain.criteria.from = Some("example.com".into());
        assert_eq!(domain.blocked_sender(), None);
    }

    #[test]
    fn json_shape_is_pinned_and_labels_rebind() {
        let mut spec = FilterSpec {
            criteria: FilterCriteria {
                from: Some("a@b.c".into()),
                size: Some(FilterSize {
                    comparison: SizeComparison::Larger,
                    bytes: 1024,
                }),
                ..FilterCriteria::default()
            },
            action: FilterAction {
                add_label_ids: vec![LabelId::new("local:1")],
                remove_label_ids: vec![LabelId::new("INBOX")],
                forward: None,
            },
        };
        let filter = Filter {
            account_id: AccountId(2),
            id: FilterId::new("local:f1"),
            spec: spec.clone(),
        };
        assert!(filter.id.is_local());
        let json = serde_json::to_string(&filter).unwrap();
        assert_eq!(
            json,
            concat!(
                r#"{"account_id":2,"id":"local:f1","criteria":{"from":"a@b.c","to":null,"#,
                r#""subject":null,"query":null,"negated_query":null,"has_attachment":false,"#,
                r#""exclude_chats":false,"size":{"comparison":"larger","bytes":1024}},"#,
                r#""action":{"add_label_ids":["local:1"],"remove_label_ids":["INBOX"],"forward":null}}"#
            )
        );
        assert_eq!(serde_json::from_str::<Filter>(&json).unwrap(), filter);
        // Missing fields default.
        let sparse: FilterSpec =
            serde_json::from_str(r#"{"criteria":{"from":"x@y.z"},"action":{}}"#).unwrap();
        assert_eq!(sparse.criteria.from.as_deref(), Some("x@y.z"));

        assert!(spec.rebind_label(&LabelId::new("local:1"), &LabelId::new("Label_9")));
        assert_eq!(spec.action.add_label_ids, vec![LabelId::new("Label_9")]);
        assert!(!spec.rebind_label(&LabelId::new("local:1"), &LabelId::new("Label_9")));
    }

    #[test]
    fn vacation_rules() {
        let mut v = VacationSettings::default();
        assert!(v.validate().is_ok(), "a disabled responder may be empty");
        v.enabled = true;
        assert!(v.validate().is_err());
        v.subject = "Away".into();
        assert!(v.validate().is_ok());
        v.start = Some(Timestamp(100));
        v.end = Some(Timestamp(100));
        assert!(v.validate().is_err());
        v.end = Some(Timestamp(200));
        assert!(v.validate().is_ok());
        assert!(!v.active_at(Timestamp(99)));
        assert!(v.active_at(Timestamp(100)));
        assert!(!v.active_at(Timestamp(200)));
        v.enabled = false;
        assert!(!v.active_at(Timestamp(150)));
        let json = serde_json::to_string(&v).unwrap();
        assert_eq!(serde_json::from_str::<VacationSettings>(&json).unwrap(), v);
        let mut blocked =
            BlockedSender::new(AccountId(1), " Loud <LOUD@Example.com>", Timestamp(5)).unwrap();
        assert_eq!(blocked.email, "loud@example.com");
        assert!(!blocked.on_server());
        blocked.filter_id = Some(FilterId::new("local:f"));
        assert!(!blocked.on_server(), "still queued");
        blocked.filter_id = Some(FilterId::new("ANe1"));
        assert!(blocked.on_server());
        assert!(BlockedSender::new(AccountId(1), "nope", Timestamp(5)).is_err());
    }
}

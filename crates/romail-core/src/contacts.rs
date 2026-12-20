//! Contacts derived from mail.
//!
//! Romail has no address book of its own and reads none: a contact is a
//! correspondent seen in cached mail, aggregated **by address across
//! accounts**. The store maintains the per-account rows on message upsert
//! (the `contacts` table that already feeds composer autocomplete) and
//! answers `MailStore::list_contacts` / `get_contact` from them.
//!
//! Ranking ([`Contact::score`]) is by how much the user writes *to* someone,
//! then how much they hear from them, with a recency boost, so the people
//! the user actually corresponds with come first and bulk senders sink.
//!
//! **VIPs (A18).** The user can mark a contact a VIP ([`Contact::vip`]):
//! mail from the address always produces a notification. The flag is
//! local (`MailStore::set_vip`, `MailService::set_vip`) and keyed by the
//! normalised address ([`normalize_email`]), so it covers every account.
//!
//! A contact's conversations are an ordinary list view:
//! [`Contact::thread_query`] (`MailboxView::Contact`), so the per-contact
//! list reuses the thread list, paging and keyboard handling unchanged.

use crate::ids::AccountId;
use crate::query::{AccountScope, MailboxView, ThreadQuery};
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

/// One correspondent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    /// Lower-cased address: the contact's identity.
    pub email: String,
    /// The most recently seen non-empty display name.
    pub name: Option<String>,
    /// Messages the user sent to this address (To/Cc/Bcc of sent mail).
    pub sent_count: u32,
    /// Messages received from this address.
    pub received_count: u32,
    /// Date of the newest message exchanged.
    pub last_seen: Timestamp,
    /// Accounts in which this correspondent appears.
    pub accounts: Vec<AccountId>,
    /// **(A18)** The user marked this person a VIP: new mail from the
    /// address is always announced, whatever the notification rules say
    /// ([`crate::notify::should_notify_sender`]). Kept on this Mac only, per
    /// address across accounts (`MailStore::set_vip`).
    #[serde(default)]
    pub vip: bool,
}

impl Contact {
    /// Name if known, else the address.
    pub fn display(&self) -> &str {
        match self.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name,
            _ => &self.email,
        }
    }

    /// Up to two initials for the avatar.
    pub fn initials(&self) -> String {
        let source = self.display();
        let mut letters: Vec<char> = source
            .split(|c: char| c.is_whitespace() || c == '.' || c == '_' || c == '-')
            .filter_map(|word| word.chars().find(|c| c.is_alphanumeric()))
            .take(2)
            .collect();
        if letters.is_empty() {
            letters.extend(source.chars().find(|c| c.is_alphanumeric()));
        }
        letters.into_iter().flat_map(char::to_uppercase).collect()
    }

    /// Frequency rank, higher first. Sent mail counts four times as much as
    /// received mail; contact within the last 30 days doubles the score and
    /// within the last year adds half.
    pub fn score(&self, now: Timestamp) -> u64 {
        const DAY_MS: i64 = 86_400_000;
        let base = u64::from(self.sent_count) * 4 + u64::from(self.received_count);
        let age_days = (now.as_millis() - self.last_seen.as_millis()).max(0) / DAY_MS;
        match age_days {
            0..=30 => base * 2,
            31..=365 => base + base / 2,
            _ => base,
        }
    }

    /// Whether this looks like a machine sender (`no-reply@`, `notifications@`
    /// …) the user never wrote to; the contacts view hides these unless
    /// asked.
    pub fn is_automated(&self) -> bool {
        if self.sent_count > 0 {
            return false;
        }
        let local = self.email.split('@').next().unwrap_or("");
        let compact: String = local
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        [
            "noreply",
            "donotreply",
            "notification",
            "notifications",
            "mailer",
            "mailerdaemon",
            "bounce",
            "bounces",
            "newsletter",
            "news",
            "updates",
            "alerts",
            "info",
            "support",
            "billing",
            "receipts",
            "postmaster",
        ]
        .iter()
        .any(|bot| {
            compact == *bot || compact.starts_with("noreply") || compact.starts_with("donotreply")
        })
    }

    /// The conversations with this contact, as a list query.
    pub fn thread_query(&self, scope: AccountScope) -> ThreadQuery {
        ThreadQuery::new(scope, MailboxView::Contact(self.email.clone()))
    }
}

/// The one normal form of a contact address: trimmed, lower-cased (the
/// identity of [`Contact::email`] and of a VIP).
pub fn normalize_email(email: &str) -> String {
    email.trim().to_lowercase()
}

/// How `MailStore::list_contacts` orders its result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactOrder {
    /// By [`Contact::score`].
    #[default]
    Frequency,
    /// Newest contact first.
    Recent,
    /// By display name, case-insensitively.
    Name,
}

/// Parameters of `MailStore::list_contacts`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactQuery {
    pub scope: AccountScope,
    /// Case-insensitive match on a word prefix of the name or address;
    /// empty = everyone.
    pub filter: String,
    pub order: ContactOrder,
    /// Include senders for which [`Contact::is_automated`] holds.
    pub include_automated: bool,
    /// Clamped to 1..=500.
    pub limit: u32,
    pub offset: u32,
}

impl ContactQuery {
    pub fn top(scope: AccountScope, limit: u32) -> Self {
        Self {
            scope,
            filter: String::new(),
            order: ContactOrder::Frequency,
            include_automated: false,
            limit,
            offset: 0,
        }
    }
}

/// Sort contacts in place by `order` (ties: newest first, then address), the
/// rule every `MailStore` implementation must reproduce.
pub fn sort_contacts(contacts: &mut [Contact], order: ContactOrder, now: Timestamp) {
    contacts.sort_by(|a, b| {
        let primary = match order {
            ContactOrder::Frequency => b.score(now).cmp(&a.score(now)),
            ContactOrder::Recent => b.last_seen.cmp(&a.last_seen),
            ContactOrder::Name => a.display().to_lowercase().cmp(&b.display().to_lowercase()),
        };
        primary
            .then(b.last_seen.cmp(&a.last_seen))
            .then(a.email.cmp(&b.email))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(email: &str, name: Option<&str>, sent: u32, received: u32, last: i64) -> Contact {
        Contact {
            email: email.into(),
            name: name.map(Into::into),
            sent_count: sent,
            received_count: received,
            last_seen: Timestamp::from_secs(last),
            accounts: vec![AccountId(1)],
            vip: false,
        }
    }

    #[test]
    fn display_and_initials() {
        let c = contact("ada@example.com", Some("Ada King Lovelace"), 1, 1, 0);
        assert_eq!(c.display(), "Ada King Lovelace");
        assert_eq!(c.initials(), "AK");
        let c = contact("grace.hopper@example.com", Some("  "), 0, 1, 0);
        assert_eq!(c.display(), "grace.hopper@example.com");
        assert_eq!(c.initials(), "GH");
        assert_eq!(contact("x@y.z", Some("émile"), 0, 0, 0).initials(), "É");
        assert_eq!(contact("@", None, 0, 0, 0).initials(), "");
    }

    #[test]
    fn people_i_write_to_outrank_bulk_senders() {
        let now = Timestamp::from_secs(1_000 * 86_400);
        let day = |n: i64| (1_000 - n) * 86_400;
        let mut list = vec![
            contact("news@shop.example", Some("Shop"), 0, 300, day(1)),
            contact("ada@example.com", Some("Ada"), 60, 50, day(2)),
            contact("old@example.com", Some("Old Friend"), 60, 50, day(800)),
            contact("bob@example.com", Some("bob"), 2, 3, day(1)),
        ];
        sort_contacts(&mut list, ContactOrder::Frequency, now);
        let order: Vec<&str> = list.iter().map(|c| c.email.as_str()).collect();
        // 300 received in the last month still outranks everyone…
        assert_eq!(
            order,
            [
                "news@shop.example",
                "ada@example.com",
                "old@example.com",
                "bob@example.com"
            ]
        );
        assert_eq!(list[1].score(now), (60 * 4 + 50) * 2);
        assert_eq!(list[2].score(now), 60 * 4 + 50);
        // …which is why the contacts view hides machine senders by default.
        assert!(list[0].email == "news@shop.example" && list[0].is_automated());
        assert!(!list[1].is_automated());

        sort_contacts(&mut list, ContactOrder::Name, now);
        let names: Vec<&str> = list.iter().map(Contact::display).collect();
        assert_eq!(names, ["Ada", "bob", "Old Friend", "Shop"]);
        sort_contacts(&mut list, ContactOrder::Recent, now);
        assert_eq!(list[0].email, "bob@example.com", "tie broken by address");
        assert_eq!(list[3].email, "old@example.com");
    }

    #[test]
    fn automated_senders() {
        for email in [
            "no-reply@x.example",
            "noreply+abc@x.example",
            "do_not_reply@x.example",
            "notifications@github.example",
            "MAILER-DAEMON@x.example",
            "info@x.example",
        ] {
            assert!(contact(email, None, 0, 5, 0).is_automated(), "{email}");
        }
        assert!(!contact("informatics@x.example", None, 0, 5, 0).is_automated());
        assert!(!contact("ada@x.example", None, 0, 5, 0).is_automated());
        // Someone the user wrote to is a person, whatever the address says.
        assert!(!contact("support@x.example", None, 1, 5, 0).is_automated());
    }

    #[test]
    fn thread_query_is_a_search() {
        let c = contact("ada@example.com", None, 0, 0, 0);
        let q = c.thread_query(AccountScope::All);
        assert_eq!(q.view, MailboxView::Contact("ada@example.com".into()));
        let top = ContactQuery::top(AccountScope::All, 50);
        assert_eq!(top.order, ContactOrder::Frequency);
        assert!(!top.include_automated);
    }
}

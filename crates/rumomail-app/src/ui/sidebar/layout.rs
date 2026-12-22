//! Which sidebar entries are shown, and in what order (`[sidebar]` in
//! `config.toml`, [`SidebarConfig`]).
//!
//! Entries are named by stable keys ([`CANVAS`], [`ALL_ACCOUNTS`],
//! [`account_key`] and the [`ENTRIES`] of the Mailboxes section), never by
//! their titles. The Mailboxes section is reordered through the config's
//! `order`; accounts are reordered by their position in the store (so
//! `cmd-1`…`cmd-9` follow the sidebar); the Canvas and "All accounts" keep
//! their places. Any entry can be hidden except the last one shown of the
//! Mailboxes section and the last account row: something always stays.
//!
//! Hidden entries stay reachable: their go-to shortcuts still open them,
//! the "Show hidden" row at the end of the Mailboxes section brings them
//! back into the list (dimmed), and Settings › Sidebar lists them all.

use super::SideView;
use crate::ui::components::IconName;
use rumomail_core::config::SidebarConfig;
use rumomail_core::system_labels;

/// The Canvas row.
pub const CANVAS: &str = "canvas";
/// The "All accounts" row.
pub const ALL_ACCOUNTS: &str = "all_accounts";
/// The offer to set channels up (`Hide` in its menu takes it away).
pub const CHANNELS: &str = "channels";
/// The Inbox: kept when a hand-edited config hides every mailbox.
pub const INBOX: &str = "inbox";

/// What an entry of the Mailboxes section shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// A system mailbox (label id).
    Mailbox(&'static str),
    /// A view that is not a label.
    View(SideView),
}

/// The Mailboxes section in its default order: (key, entry).
pub const ENTRIES: [(&str, Entry); 12] = [
    (INBOX, Entry::Mailbox(system_labels::INBOX)),
    ("starred", Entry::Mailbox(system_labels::STARRED)),
    ("drafts", Entry::Mailbox(system_labels::DRAFT)),
    ("sent", Entry::Mailbox(system_labels::SENT)),
    ("all_mail", Entry::Mailbox(system_labels::ALL_MAIL)),
    ("spam", Entry::Mailbox(system_labels::SPAM)),
    ("trash", Entry::Mailbox(system_labels::TRASH)),
    ("snoozed", Entry::View(SideView::Snoozed)),
    ("waiting", Entry::View(SideView::Waiting)),
    ("scheduled", Entry::View(SideView::Scheduled)),
    ("outbox", Entry::View(SideView::Outbox)),
    ("contacts", Entry::View(SideView::Contacts)),
];

/// The keys of [`ENTRIES`], in default order.
pub fn mailbox_keys() -> [&'static str; 12] {
    ENTRIES.map(|(key, _)| key)
}

/// The key of an account row: its address, which (unlike the store's id)
/// survives removing and adding the account again.
pub fn account_key(email: &str) -> String {
    format!("account:{}", email.trim().to_lowercase())
}

pub fn entry(key: &str) -> Option<Entry> {
    ENTRIES.iter().find(|(k, _)| *k == key).map(|(_, e)| *e)
}

pub fn mailbox_key(id: &str) -> Option<&'static str> {
    ENTRIES
        .iter()
        .find(|(_, e)| matches!(e, Entry::Mailbox(m) if *m == id))
        .map(|(k, _)| *k)
}

pub fn view_key(view: SideView) -> &'static str {
    ENTRIES
        .iter()
        .find(|(_, e)| *e == Entry::View(view))
        .map(|(k, _)| *k)
        .unwrap_or_default()
}

/// Whether `key` belongs to the Mailboxes section.
pub fn is_mailbox_key(key: &str) -> bool {
    entry(key).is_some()
}

/// Whether `key` is an account row or "All accounts".
pub fn is_scope_key(key: &str) -> bool {
    key == ALL_ACCOUNTS || key.starts_with("account:")
}

/// The Mailboxes section in the user's order.
pub fn arranged_mailboxes(config: &SidebarConfig) -> Vec<String> {
    config.arranged(&mailbox_keys())
}

/// Whether the entry is left out of the sidebar. A config (edited by hand)
/// that hides every mailbox still shows the Inbox.
pub fn is_hidden(config: &SidebarConfig, key: &str) -> bool {
    config.is_hidden(key) && !(key == INBOX && mailbox_keys().iter().all(|k| config.is_hidden(k)))
}

/// Whether hiding `key` would leave something in its section: never the
/// last mailbox shown, never the last account row shown (`scope_keys`: the
/// account rows that exist now, "All accounts" included). The Canvas can
/// always be hidden.
pub fn can_hide(config: &SidebarConfig, key: &str, scope_keys: &[String]) -> bool {
    if is_hidden(config, key) {
        return false;
    }
    if is_mailbox_key(key) {
        return mailbox_keys()
            .iter()
            .any(|k| *k != key && !is_hidden(config, k));
    }
    if is_scope_key(key) {
        return scope_keys.iter().any(|k| k != key && !is_hidden(config, k));
    }
    true
}

/// The go-to action of an entry, for the shortcut its menu shows.
pub fn go_to_action(key: &str) -> Option<&'static str> {
    Some(match key {
        CANVAS => "rumomail::GoToCanvas",
        INBOX => "rumomail::GoToInbox",
        "starred" => "rumomail::GoToStarred",
        "drafts" => "rumomail::GoToDrafts",
        "sent" => "rumomail::GoToSent",
        "all_mail" => "rumomail::GoToAllMail",
        "trash" => "rumomail::GoToTrash",
        "snoozed" => "rumomail::GoToSnoozed",
        "waiting" => "rumomail::GoToWaiting",
        "outbox" => "rumomail::GoToOutbox",
        "contacts" => "rumomail::GoToContacts",
        _ => return None,
    })
}

/// The title and icon of a Mailboxes entry (Settings › Sidebar).
pub fn entry_title(entry: Entry) -> (&'static str, IconName) {
    match entry {
        Entry::Mailbox(id) => (
            rumomail_core::system_label_display_name(id).unwrap_or(id),
            super::MAILBOXES
                .iter()
                .find(|(m, _)| *m == id)
                .map_or(IconName::Inbox, |(_, icon)| *icon),
        ),
        Entry::View(view) => view_title(view),
    }
}

/// The title and icon of a view row.
pub fn view_title(view: SideView) -> (&'static str, IconName) {
    match view {
        SideView::Snoozed => ("Snoozed", IconName::Clock),
        SideView::Waiting => ("Waiting", IconName::Hourglass),
        SideView::Scheduled => ("Scheduled", IconName::Send),
        SideView::Outbox => ("Outbox", IconName::Refresh),
        SideView::Contacts => ("Contacts", IconName::User),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hide(keys: &[&str]) -> SidebarConfig {
        let mut config = SidebarConfig::default();
        for key in keys {
            config.set_hidden(key, true);
        }
        config
    }

    #[test]
    fn keys_are_stable_and_cover_every_mailbox_and_view() {
        assert_eq!(mailbox_key(system_labels::INBOX), Some("inbox"));
        assert_eq!(mailbox_key(system_labels::ALL_MAIL), Some("all_mail"));
        assert_eq!(view_key(SideView::Waiting), "waiting");
        for (id, _) in super::super::MAILBOXES {
            assert!(mailbox_key(id).is_some(), "{id}");
        }
        for view in SideView::ALL {
            assert!(!view_key(view).is_empty(), "{view:?}");
        }
        assert_eq!(account_key(" Ada@Example.com "), "account:ada@example.com");
        assert!(is_scope_key(&account_key("a@b.c")) && is_scope_key(ALL_ACCOUNTS));
        assert!(!is_scope_key(CANVAS) && !is_mailbox_key(CANVAS));
    }

    /// Never everything: the last mailbox shown and the last account row
    /// cannot be hidden; a config that hides every mailbox keeps the Inbox.
    #[test]
    fn the_last_entry_of_a_section_cannot_be_hidden() {
        let scopes = vec![account_key("a@x.org")];
        assert!(can_hide(&SidebarConfig::default(), INBOX, &scopes));
        let all_but_trash: Vec<&str> = mailbox_keys()
            .into_iter()
            .filter(|k| *k != "trash")
            .collect();
        let config = hide(&all_but_trash);
        assert!(!can_hide(&config, "trash", &scopes), "the last one stays");
        assert!(!can_hide(&config, INBOX, &scopes), "already hidden");
        assert!(!is_hidden(&config, "trash"));

        // Hand-edited: everything hidden, the Inbox is shown anyway.
        let everything = hide(&mailbox_keys());
        assert!(!is_hidden(&everything, INBOX));
        assert!(is_hidden(&everything, "trash"));

        // One account: its row stays; the Canvas can go.
        assert!(!can_hide(&SidebarConfig::default(), &scopes[0], &scopes));
        let two = vec![ALL_ACCOUNTS.to_owned(), account_key("a@x.org")];
        assert!(can_hide(&SidebarConfig::default(), ALL_ACCOUNTS, &two));
        assert!(!can_hide(&hide(&[ALL_ACCOUNTS]), &two[1], &two));
        assert!(can_hide(&SidebarConfig::default(), CANVAS, &scopes));
    }
}

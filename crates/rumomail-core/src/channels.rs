//! Channels: the Inbox sorted into rooms, like `#newsletters` and `#general`.
//!
//! * A channel is **local to this Mac**. Filing writes no Gmail label and
//!   never moves mail: the Inbox still lists everything, and a channel lists
//!   the Inbox conversations filed in it (archiving one clears it from both).
//! * A conversation is in **at most one** channel, and stays there: a reply
//!   lands where its conversation already is.
//! * New conversations are filed by a small model (`rumomail-learn`'s
//!   sorter through Roder), from each channel's name, description and the
//!   mail the user put there. Mail with a one-time code is never sent to it.
//! * What the **user** files wins: the sorter never moves it, and it becomes
//!   an example for the mail that follows.

use crate::ids::{ChannelId, ThreadKey};
use serde::{Deserialize, Serialize};

/// Longest channel name (characters).
pub const NAME_MAX_CHARS: usize = 40;
/// Longest channel description (characters).
pub const DESCRIPTION_MAX_CHARS: usize = 300;

/// The channel mail goes to when nothing else fits. It always exists.
pub const GENERAL: &str = "general";

/// The channels a new setup starts with: name and what belongs there. The
/// first is the fallback.
pub const STARTERS: [(&str, &str); 4] = [
    (
        GENERAL,
        "Mail from people, and anything that fits no other channel",
    ),
    (
        "newsletters",
        "Newsletters, digests, blog posts, product news and promotions",
    ),
    (
        "receipts",
        "Receipts, invoices, orders, deliveries, bookings and payments",
    ),
    (
        "notifications",
        "Automated notices from apps and services: alerts, activity, security, reminders",
    ),
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub id: ChannelId,
    /// Without the `#`.
    pub name: String,
    /// What belongs here, for the sorter (may be empty).
    pub description: String,
    /// `#general`: takes what fits nowhere else; cannot be renamed or deleted.
    pub fallback: bool,
    /// Inbox conversations filed here, computed by the store.
    pub threads_total: u32,
    pub threads_unread: u32,
}

impl Channel {
    /// `#newsletters`
    pub fn title(&self) -> String {
        format!("#{}", self.name)
    }
}

/// Input for creating or editing a channel.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelSpec {
    pub name: String,
    pub description: String,
}

/// Who put a conversation in its channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FiledBy {
    User,
    Sorter,
}

/// A conversation the user filed: what the sorter learns from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelExample {
    pub channel: ChannelId,
    pub thread: ThreadKey,
}

/// A channel as the model sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelBrief {
    pub name: String,
    pub description: String,
    /// Mail the user put here. **Untrusted content.**
    pub examples: Vec<MailBrief>,
}

/// A mail as the model sees it. **Untrusted content.**
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailBrief {
    pub from: String,
    pub subject: String,
    pub snippet: String,
    /// It carries `List-Unsubscribe`.
    pub bulk: bool,
}

/// `[channels]`
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelsConfig {
    /// Sort the Inbox into channels. Off until the user sets channels up:
    /// sorting sends the sender, subject and first line of new mail to the
    /// model provider Roder is signed in to.
    pub enabled: bool,
    /// Roder model reference; `None` = `gpt-6-luna` at the user's provider.
    pub model: Option<String>,
}

/// A name as channels spell it: lower case, words joined with `-`, no `#`.
/// `"# Trips & Travel"` is `"trips-travel"`. `None` when nothing is left.
pub fn normalize_name(name: &str) -> Option<String> {
    let mut out = String::new();
    let mut gap = false;
    for c in name.chars() {
        if c.is_alphanumeric() || c == '_' {
            if gap && !out.is_empty() {
                out.push('-');
            }
            gap = false;
            out.extend(c.to_lowercase());
        } else {
            gap = true;
        }
    }
    let out: String = out.chars().take(NAME_MAX_CHARS).collect();
    let out = out.trim_end_matches('-');
    (!out.is_empty()).then(|| out.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_spelled_like_channels() {
        for (typed, name) in [
            ("#Newsletters", "newsletters"),
            ("  Trips & Travel ", "trips-travel"),
            ("Été 2026", "été-2026"),
            ("side_project", "side_project"),
            ("-a--b-", "a-b"),
        ] {
            assert_eq!(normalize_name(typed).as_deref(), Some(name), "{typed}");
        }
        assert_eq!(normalize_name(" #!? "), None);
        assert_eq!(
            normalize_name(&"x".repeat(90)).unwrap().chars().count(),
            NAME_MAX_CHARS
        );
        for (name, _) in STARTERS {
            assert_eq!(normalize_name(name).as_deref(), Some(name));
        }
    }

    #[test]
    fn sorting_is_off_until_set_up() {
        assert!(!crate::config::AppConfig::default().channels.enabled);
    }
}

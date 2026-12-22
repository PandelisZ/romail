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
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Longest channel name (characters).
pub const NAME_MAX_CHARS: usize = 40;
/// Longest channel description (characters).
pub const DESCRIPTION_MAX_CHARS: usize = 300;

/// Most text of one mail the sorter is sent, in [`tokens`].
pub const TEXT_MAX_TOKENS: usize = 20_000;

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
    /// What the sorter gathered about this channel from the mail the user put
    /// there (empty until they do).
    #[serde(default)]
    pub learned: String,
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
    /// What the model gathered about this channel from the mail the user put
    /// there ([`crate::ai::AiTask::LearnChannels`]). **Untrusted content.**
    #[serde(default)]
    pub learned: String,
    /// Mail the user put here. **Untrusted content.**
    pub examples: Vec<MailBrief>,
}

/// A mail as the model sees it. **Untrusted content.**
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailBrief {
    pub from: String,
    pub subject: String,
    /// Its text ([`mail_text`]), or only its first line.
    pub text: String,
    /// It carries `List-Unsubscribe`.
    pub bulk: bool,
}

/// `[channels]`
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelsConfig {
    /// Sort the Inbox into channels. Off until the user sets channels up:
    /// sorting sends the sender, subject and text of new mail to the model
    /// provider Roder is signed in to.
    pub enabled: bool,
    /// The user agreed to send the text. RumoMail 0.4.0 asked only for the
    /// first line, which is all that is sent while this is off.
    pub read_text: bool,
    /// Sort only conversations with mail since then; `None` = all of the
    /// Inbox (while `read_text` is off, only its newest conversations).
    pub since: Option<Timestamp>,
    /// Roder model reference; `None` = `gpt-6-luna` at the user's provider.
    pub model: Option<String>,
}

/// About how many tokens `text` is, rather too many than too few: three ASCII
/// characters, or one of any other script, to a token.
pub fn tokens(text: &str) -> usize {
    let ascii = text.bytes().filter(u8::is_ascii).count();
    ascii.div_ceil(3) + text.chars().filter(|c| !c.is_ascii()).count()
}

/// The start of `text`, at most `max` [`tokens`] long.
pub fn cut_tokens(text: &str, max: usize) -> &str {
    let mut thirds = 0;
    for (at, c) in text.char_indices() {
        thirds += if c.is_ascii() { 1 } else { 3 };
        if thirds > max * 3 {
            return &text[..at];
        }
    }
    text
}

/// What the sorter is sent of a mail's plain text: no quoted replies, and of
/// a web address only the site (the rest is long, says little and may sign
/// somebody in); at most [`TEXT_MAX_TOKENS`].
pub fn mail_text(plain: &str) -> String {
    let mut out = String::new();
    for line in plain.lines().filter(|l| !l.trim_start().starts_with('>')) {
        let mut rest = line;
        while let Some(at) = ["https://", "http://"]
            .iter()
            .filter_map(|scheme| rest.find(scheme))
            .min()
        {
            let address = &rest[at..];
            let end = address
                .find(|c: char| c.is_whitespace() || "<>\"')]".contains(c))
                .unwrap_or(address.len());
            out.push_str(&rest[..at]);
            let site = address[..end].split_once("://").map_or("", |(_, s)| s);
            let site = site.split(['/', '?', '#']).next().unwrap_or_default();
            out.push_str(site.rsplit('@').next().unwrap_or_default());
            rest = &address[end..];
        }
        out.push_str(rest);
        out.push('\n');
    }
    cut_tokens(out.trim(), TEXT_MAX_TOKENS).to_owned()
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

/// Which of the mails the user filed help with this new mail: `filed` (newest
/// first) by index, best first. For every new mail the most alike, by sender
/// and by words few of the mails share, then the newest of each channel, so
/// that every channel shows what it is for.
pub fn choose_examples(
    filed: &[(ChannelId, MailBrief)],
    mail: &[MailBrief],
    limit: usize,
) -> Vec<usize> {
    let words: Vec<HashSet<String>> = filed.iter().map(|(_, m)| topic_words(m)).collect();
    let mut shared: HashMap<&str, usize> = HashMap::new();
    for word in words.iter().flatten() {
        *shared.entry(word).or_default() += 1;
    }
    let weight = |word: &str| {
        let seen = shared.get(word).copied().unwrap_or(0);
        ((1 + filed.len()) as f32 / (1 + seen) as f32).ln()
    };
    let total = |words: &HashSet<String>| words.iter().map(|w| weight(w)).sum::<f32>().max(1.0);
    let totals: Vec<f32> = words.iter().map(total).collect();

    // The best match of every mail comes before any second best.
    let mut ranked: Vec<(usize, f32, usize)> = Vec::new();
    for new in mail {
        let new_words = topic_words(new);
        let new_total = total(&new_words);
        let mut alike: Vec<(f32, usize)> = filed
            .iter()
            .enumerate()
            .filter_map(|(ix, (_, old))| {
                let common: f32 = words[ix].intersection(&new_words).map(|w| weight(w)).sum();
                let score = common / (totals[ix] * new_total).sqrt() + same_sender(old, new);
                (score >= ALIKE).then_some((score, ix))
            })
            .collect();
        alike.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        let best = alike.into_iter().take(ALIKE_PER_MAIL).enumerate();
        ranked.extend(best.map(|(rank, (score, ix))| (rank, score, ix)));
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.total_cmp(&a.1)));

    let mut newest: HashMap<ChannelId, usize> = HashMap::new();
    let newest = filed.iter().enumerate().filter_map(|(ix, (channel, _))| {
        let count = newest.entry(*channel).or_default();
        *count += 1;
        (*count <= NEWEST_PER_CHANNEL).then_some(ix)
    });
    let mut chosen = Vec::new();
    for ix in newest.chain(ranked.into_iter().map(|(_, _, ix)| ix)) {
        if chosen.len() < limit && !chosen.contains(&ix) {
            chosen.push(ix);
        }
    }
    chosen
}

/// How alike two mails must be, how many are taken for each new mail, and how
/// many of a channel's newest are always shown.
const ALIKE: f32 = 0.12;
const ALIKE_PER_MAIL: usize = 3;
const NEWEST_PER_CHANNEL: usize = 3;

fn topic_words(mail: &MailBrief) -> HashSet<String> {
    let text: String = mail.text.chars().take(400).collect();
    format!("{} {text}", mail.subject)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 2 && !w.chars().all(|c| c.is_numeric()))
        .map(str::to_lowercase)
        .collect()
}

/// 1 for the same address, a half for the same organisation's domain.
fn same_sender(a: &MailBrief, b: &MailBrief) -> f32 {
    let address = |m: &MailBrief| {
        let from = m.from.rsplit('<').next().unwrap_or_default();
        from.trim_end_matches('>').trim().to_lowercase()
    };
    let (a, b) = (address(a), address(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let domain = |a: &str| a.rsplit('@').next().map(str::to_owned);
    let shared = domain(&a).filter(|d| !PERSONAL.contains(&d.as_str()));
    if shared.is_some() && shared == domain(&b) {
        0.5
    } else {
        0.0
    }
}

/// Domains whose addresses have nothing to do with each other.
const PERSONAL: [&str; 10] = [
    "gmail.com",
    "googlemail.com",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "yahoo.com",
    "icloud.com",
    "me.com",
    "proton.me",
    "gmx.de",
];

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
    fn mail_text_leaves_out_quotes_and_link_addresses() {
        assert_eq!(
            mail_text(
                "Sign in (https://me:pw@app.example/in?token=s3cret), or\n\
                 http://news.example#top now.\n> quoted https://old.example/x\nBye\n"
            ),
            "Sign in (app.example), or\nnews.example now.\nBye"
        );
    }

    #[test]
    fn mail_text_is_capped() {
        for text in ["word ".repeat(50_000), "\u{65e5}".repeat(50_000)] {
            let cut = mail_text(&text);
            assert!(tokens(&cut) <= TEXT_MAX_TOKENS);
            assert!(tokens(&cut) > TEXT_MAX_TOKENS - 10);
        }
        assert_eq!(cut_tokens("short", 20), "short");
    }

    #[test]
    fn sorting_is_off_until_set_up() {
        let config = crate::config::AppConfig::default().channels;
        assert!(!config.enabled && !config.read_text);
    }
}

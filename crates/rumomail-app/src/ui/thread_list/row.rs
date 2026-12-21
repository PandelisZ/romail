//! Display data for one list row, computed once when a page arrives.
//!
//! `render` only clones [`SharedString`]s (reference counts) and reads
//! flags: no formatting, no label lookups and no allocation proportional to
//! the row's content happen per frame.

use crate::format;
use crate::theme::hex_color;
use gpui::{Hsla, SharedString};
use rumomail_core::identity::Me;
use rumomail_core::query::MailboxView;
use rumomail_core::shared::SharedLabel;
use rumomail_core::{Account, Address, Label, ThreadSummary, Timestamp};
use smallvec::SmallVec;

/// Label chips drawn on a row; further labels are summarised as `+N`.
pub const MAX_CHIPS: usize = 2;

#[derive(Clone, Debug, PartialEq)]
pub struct ChipDisplay {
    /// Leaf name of a nested label, or the shared label's name.
    pub text: SharedString,
    /// Full path, shown on hover.
    pub tooltip: SharedString,
    pub color: Option<Hsla>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RowDisplay {
    pub who: SharedString,
    /// Whose picture the row shows ([`avatar_person`]): the name its
    /// initials are made from and the address its picture is looked up by
    /// (empty when the thread has no sender at all).
    pub avatar_name: SharedString,
    pub avatar_email: SharedString,
    /// Message count when the thread has more than one message, else empty.
    pub count: SharedString,
    pub subject: SharedString,
    pub snippet: SharedString,
    pub date: SharedString,
    /// The day section the row is filed under ([`super::days`]): by its
    /// sort date, against the same clock as `date`.
    pub day: Option<super::days::DayGroup>,
    /// Account alias and colour; `None` outside unified and merged views.
    pub account: Option<(SharedString, Hsla)>,
    pub chips: SmallVec<[ChipDisplay; MAX_CHIPS]>,
    /// `+2` when labels were left out, else empty.
    pub more_chips: SharedString,
    pub unread: bool,
    pub starred: bool,
    pub important: bool,
    pub has_attachments: bool,
    pub has_draft: bool,
    /// `until Tue 08:00` while the thread is snoozed with a wake time this
    /// Mac knows, `snoozed` when only the label says so, else empty.
    pub snoozed: SharedString,
    /// The thread came back from a snooze and is at the top because of it.
    pub resurfaced: bool,
    pub muted: bool,
    /// The row's accessible name (A20): state words (unread, starred),
    /// then who and the subject. Prepared here so that drawing a row costs
    /// one reference count for it.
    pub spoken: SharedString,
    /// The row's accessible description (A20): count, snippet, date, flags.
    pub description: SharedString,
}

impl RowDisplay {
    /// A20: the accessible name: state words, then who and what
    /// ("Unread, Starred, Maya, Ada, Quarterly numbers"). The selected state
    /// is AccessKit's `selected` property, not a word.
    fn speak(&self) -> SharedString {
        let mut parts: Vec<&str> = Vec::with_capacity(6);
        if self.unread {
            parts.push("Unread");
        }
        if self.starred {
            parts.push("Starred");
        }
        if self.important {
            parts.push("Important");
        }
        parts.push(&self.who);
        parts.push(&self.subject);
        parts.join(", ").into()
    }

    /// A20: the accessible description: the message count, the snippet
    /// (without the subject when it repeats it), the date, then flags,
    /// labels and the account.
    fn describe(&self) -> SharedString {
        let mut parts: Vec<&str> = Vec::with_capacity(12);
        let count = (!self.count.is_empty()).then(|| format!("{} messages", self.count));
        if let Some(count) = &count {
            parts.push(count);
        }
        let snippet = strip_leading_subject(&self.snippet, &self.subject);
        if !snippet.is_empty() {
            parts.push(snippet);
        }
        parts.push(&self.date);
        if self.has_attachments {
            parts.push("Has attachments");
        }
        if self.has_draft {
            parts.push("Has a draft");
        }
        let snoozed = (!self.snoozed.is_empty()).then(|| format!("Snoozed {}", self.snoozed));
        if let Some(snoozed) = &snoozed {
            parts.push(snoozed);
        }
        if self.resurfaced {
            parts.push("Back from snooze");
        }
        if self.muted {
            parts.push("Muted");
        }
        let labels = (!self.chips.is_empty()).then(|| {
            let names: Vec<&str> = self
                .chips
                .iter()
                .map(|chip| chip.tooltip.as_ref())
                .collect();
            let more = if self.more_chips.is_empty() {
                String::new()
            } else {
                format!(" and {} more", self.more_chips.trim_start_matches('+'))
            };
            format!("Labels: {}{more}", names.join(", "))
        });
        if let Some(labels) = &labels {
            parts.push(labels);
        }
        let account = self
            .account
            .as_ref()
            .map(|(tag, _)| format!("Account {tag}"));
        if let Some(account) = &account {
            parts.push(account);
        }
        parts.retain(|p| !p.is_empty());
        parts.join(", ").into()
    }
}

/// The snippet without a leading copy of the subject (many messages start
/// their text with it), trimmed of the separator that followed.
pub fn strip_leading_subject<'a>(snippet: &'a str, subject: &str) -> &'a str {
    let subject = subject.trim();
    if subject.is_empty() {
        return snippet;
    }
    match snippet.get(..subject.len()) {
        Some(head) if head.eq_ignore_ascii_case(subject) => snippet[subject.len()..]
            .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '-' | '—' | ':' | '.')),
        _ => snippet,
    }
}

/// Whose picture a row shows. `participants` are the thread's distinct
/// senders, oldest first, so the last one that is not the user is the
/// newest other party to join the conversation (and the name the sender
/// column ends with). When the user is the only sender (Sent), it is
/// `recipient`, the person the newest message went to; without one, the
/// user.
pub fn avatar_person<'a>(
    participants: &'a [Address],
    me: Option<&Me>,
    recipient: Option<&'a Address>,
) -> Option<&'a Address> {
    participants
        .iter()
        .rev()
        .find(|p| !me.is_some_and(|me| me.is_me(&p.email)))
        .or(recipient)
        .or(participants.last())
}

/// What a row is drawn against. Borrowed from the mailbox while a page is
/// being prepared.
pub struct RowContext<'a> {
    pub now: Timestamp,
    /// The view spans accounts: show whose mail each row is.
    pub show_account: bool,
    pub view: &'a MailboxView,
    pub shared: &'a [SharedLabel],
    /// Every address of the user (shown as "me"); `None` = the row's
    /// account address only.
    pub me: Option<&'a Me>,
}

/// Collapse whitespace runs (snippets and subjects arrive with newlines and
/// would otherwise break the single-line layout).
/// A snippet without the quoted mail of a reply: the text before the
/// "On … wrote:" line, or, when the snippet starts with that line, what
/// follows it. A sent reply otherwise shows the header of the mail it
/// answers instead of what was written.
pub fn without_quote_header(snippet: &str) -> &str {
    const MAX_HEADER: usize = 160;
    const WROTE: &str = " wrote:";
    let Some(end) = snippet.find(WROTE) else {
        return snippet;
    };
    // The "On " that starts the attribution: the last one before "wrote:"
    // at the start of the text or after white space.
    let head = &snippet[..end];
    let start = head
        .rmatch_indices("On ")
        .map(|(at, _)| at)
        .find(|at| *at == 0 || head[..*at].ends_with(char::is_whitespace));
    let Some(start) = start else {
        return snippet;
    };
    if end - start > MAX_HEADER {
        return snippet;
    }
    let before = snippet[..start].trim_end();
    if !before.is_empty() {
        return before;
    }
    let after =
        snippet[end + WROTE.len()..].trim_start_matches(|c: char| c == '>' || c.is_whitespace());
    if after.is_empty() { snippet } else { after }
}

pub fn one_line(text: &str) -> SharedString {
    if !text.contains(['\n', '\r', '\t']) && !text.contains("  ") {
        return SharedString::from(text.to_owned());
    }
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out.into()
}

/// The user-label chips of a thread, in label order. System labels are
/// skipped, as is the label `view` already shows. A label linked to a shared
/// label is drawn with the shared label's name and colour (one name and one
/// colour across accounts); a nested label shows its leaf, with the full
/// path as the tooltip.
pub fn label_chips(
    thread: &ThreadSummary,
    labels: &[Label],
    view: Option<&MailboxView>,
    shared_labels: &[SharedLabel],
) -> Vec<ChipDisplay> {
    let viewed_shared = match view {
        Some(MailboxView::SharedLabel(id)) => shared_labels.iter().find(|s| s.id == *id),
        _ => None,
    };
    let mut chips: Vec<ChipDisplay> = Vec::new();
    for id in &thread.label_ids {
        let Some(label) = labels.iter().find(|label| &label.id == id) else {
            continue;
        };
        if label.is_system() {
            continue;
        }
        // Snoozed and Muted have their own markers; their carrier labels
        // are not shown as chips.
        if rumomail_core::labels::ReservedLabel::is_reserved_name(&label.name) {
            continue;
        }
        if matches!(view, Some(MailboxView::Label(viewed)) if viewed == id) {
            continue;
        }
        let shared = shared_labels
            .iter()
            .find(|s| s.links_label(thread.key.account_id, id));
        if let (Some(shared), Some(viewed)) = (shared, viewed_shared)
            && shared.id == viewed.id
        {
            continue;
        }
        let own_color = label
            .effective_color()
            .and_then(|color| hex_color(&color.background));
        let chip = match shared {
            Some(shared) => ChipDisplay {
                text: shared.name.clone().into(),
                tooltip: format!("Shared label: {}", shared.name).into(),
                color: shared
                    .color
                    .as_ref()
                    .and_then(|color| hex_color(&color.background))
                    .or(own_color),
            },
            None => ChipDisplay {
                text: label.leaf_name().to_owned().into(),
                tooltip: label.name.clone().into(),
                color: own_color,
            },
        };
        if !chips
            .iter()
            .any(|existing| existing.tooltip == chip.tooltip)
        {
            chips.push(chip);
        }
    }
    chips
}

impl RowDisplay {
    /// `account` and `labels` belong to the thread's account; `recipient`
    /// is who the newest message went to, when known (see
    /// [`avatar_person`]).
    pub fn build(
        thread: &ThreadSummary,
        account: Option<&Account>,
        account_color: Option<Hsla>,
        labels: &[Label],
        recipient: Option<&Address>,
        cx: &RowContext<'_>,
    ) -> Self {
        let own = account.map(|a| Me::single(&a.email));
        let me = cx.me.or(own.as_ref());
        let who = format::participants(&thread.participants, 0, me);
        let (avatar_name, avatar_email) = match avatar_person(&thread.participants, me, recipient) {
            Some(person) => (
                SharedString::from(person.display().trim().to_owned()),
                SharedString::from(person.email.trim().to_owned()),
            ),
            None => (SharedString::default(), SharedString::default()),
        };
        let count = if thread.message_count > 1 {
            thread.message_count.to_string()
        } else {
            String::new()
        };
        let subject = if thread.subject.trim().is_empty() {
            SharedString::from("(no subject)")
        } else {
            one_line(&thread.subject)
        };
        let mut all = label_chips(thread, labels, Some(cx.view), cx.shared);
        let more = all.len().saturating_sub(MAX_CHIPS);
        all.truncate(MAX_CHIPS);
        let chips: SmallVec<[ChipDisplay; MAX_CHIPS]> = all.into_iter().collect();
        let mut row = Self {
            who: who.into(),
            avatar_name,
            avatar_email,
            count: count.into(),
            subject,
            snippet: one_line(without_quote_header(&thread.snippet)),
            date: format::list_date(thread.last_date, cx.now).into(),
            day: super::days::DayGroup::of(thread.sort_date(), cx.now),
            account: match (cx.show_account, account, account_color) {
                (true, Some(account), Some(color)) => {
                    Some((account.tag().to_owned().into(), color))
                }
                _ => None,
            },
            chips,
            more_chips: if more > 0 {
                format!("+{more}").into()
            } else {
                SharedString::default()
            },
            unread: thread.unread,
            starred: thread.starred,
            important: thread.important,
            has_attachments: thread.has_attachments,
            has_draft: thread.has_draft,
            snoozed: match thread.local.snoozed_until {
                Some(at) => format!("until {}", super::snooze::format_when(at, cx.now)).into(),
                None if matches!(
                    cx.view,
                    MailboxView::Reserved(rumomail_core::labels::ReservedLabel::Snoozed)
                ) =>
                {
                    "snoozed".into()
                }
                None => SharedString::default(),
            },
            resurfaced: thread
                .local
                .resurfaced_at
                .is_some_and(|at| at >= thread.last_date),
            muted: thread.local.muted,
            spoken: SharedString::default(),
            description: SharedString::default(),
        };
        row.spoken = row.speak();
        row.description = row.describe();
        row
    }
}

#[cfg(test)]
mod a20_tests {
    use super::strip_leading_subject;

    #[test]
    fn the_description_does_not_repeat_the_subject() {
        assert_eq!(
            strip_leading_subject("Quarterly numbers - here they are", "Quarterly numbers"),
            "here they are"
        );
        assert_eq!(
            strip_leading_subject("quarterly numbers: attached", "Quarterly Numbers"),
            "attached"
        );
        assert_eq!(
            strip_leading_subject("Hello there", "Quarterly"),
            "Hello there"
        );
        assert_eq!(strip_leading_subject("Hi", ""), "Hi");
        // A subject longer than the snippet, or a cut inside a character.
        assert_eq!(strip_leading_subject("é", "ab"), "é");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_snippet_shows_what_was_written_not_the_quote_header() {
        // The reply, then the quoted mail.
        assert_eq!(
            without_quote_header(
                "Agreed, Saturday works. On Thu, 17 Dec 2026 at 10:02, Priya <p@x.example> wrote: > Shall we"
            ),
            "Agreed, Saturday works."
        );
        // Only the quote is left in the snippet.
        assert_eq!(
            without_quote_header("On Thu, 17 Dec 2026, Priya Raman wrote: > > Shall we meet?"),
            "Shall we meet?"
        );
        // Ordinary text is untouched, including text that mentions writing.
        for text in [
            "",
            "Morning! I went through the document.",
            "She wrote: yes",
            "Once upon a time someone wrote: hello",
            "On Thursday wrote:",
        ] {
            assert_eq!(without_quote_header(text), text);
        }
        // Non-ASCII text around the header.
        assert_eq!(
            without_quote_header("Très bien — à samedi. On Fri, Zoë wrote: > d’accord"),
            "Très bien — à samedi."
        );
    }
    use rumomail_core::shared::SharedLabelLink;
    use rumomail_core::{
        AccountId, Address, LabelColor, LabelId, LabelKind, SharedLabelId, ThreadKey,
    };

    fn label(id: &str, name: &str, color: Option<&str>) -> Label {
        Label {
            account_id: AccountId(1),
            id: LabelId::new(id),
            name: name.to_owned(),
            kind: if id.starts_with("L_") {
                LabelKind::User
            } else {
                LabelKind::System
            },
            color: color.map(|bg| LabelColor {
                background: bg.to_owned(),
                text: "#ffffff".to_owned(),
            }),
            show_in_sidebar: true,
            threads_total: 0,
            threads_unread: 0,
            local: Default::default(),
        }
    }

    fn thread(labels: &[&str]) -> ThreadSummary {
        ThreadSummary {
            local: Default::default(),
            key: ThreadKey::new(AccountId(1), "t1"),
            subject: "Quarterly\n  numbers".into(),
            snippet: "Line one\r\nline two\tend".into(),
            participants: vec![
                Address::new("Maya Okafor", "maya@example.com"),
                Address::new("Ada", "ada@example.com"),
            ],
            last_date: Timestamp::from_millis(0),
            message_count: 4,
            unread: true,
            starred: true,
            important: false,
            has_attachments: true,
            has_draft: false,
            label_ids: labels.iter().map(|l| LabelId::new(*l)).collect(),
        }
    }

    fn labels() -> Vec<Label> {
        vec![
            label("INBOX", "INBOX", None),
            label("L_a", "Clients/Acme/Invoices", Some("#16a766")),
            label("L_b", "receipts", None),
            label("L_c", "Travel", Some("#4986e7")),
            label("L_d", "Later", None),
        ]
    }

    fn shared() -> Vec<SharedLabel> {
        vec![SharedLabel {
            id: SharedLabelId(3),
            name: "Trips".into(),
            color: Some(LabelColor {
                background: "#fb4c2f".into(),
                text: "#ffffff".into(),
            }),
            position: 0,
            show_in_sidebar: true,
            links: vec![SharedLabelLink {
                account_id: AccountId(1),
                label_id: LabelId::new("L_c"),
            }],
            threads_total: 0,
            threads_unread: 0,
        }]
    }

    #[test]
    fn rows_are_precomputed_single_line_strings() {
        let view = MailboxView::inbox();
        let cx = RowContext {
            now: Timestamp::from_millis(0),
            show_account: false,
            view: &view,
            shared: &[],
            me: None,
        };
        let row = RowDisplay::build(&thread(&["INBOX"]), None, None, &labels(), None, &cx);
        assert_eq!(row.who.as_ref(), "Maya, Ada");
        assert_eq!(row.count.as_ref(), "4");
        assert_eq!(row.subject.as_ref(), "Quarterly numbers");
        assert_eq!(row.snippet.as_ref(), "Line one line two end");
        assert!(!row.date.is_empty());
        assert!(row.unread && row.starred && row.has_attachments && !row.has_draft);
        assert!(row.chips.is_empty(), "system labels are not chips");
        assert!(row.account.is_none());
        // A20: the name is state, people and subject; the rest (count,
        // snippet, date, flags) is the description.
        assert_eq!(
            row.spoken.as_ref(),
            "Unread, Starred, Maya, Ada, Quarterly numbers"
        );
        assert!(
            row.description
                .starts_with("4 messages, Line one line two end, "),
            "{}",
            row.description
        );
        assert!(
            row.description.ends_with(", Has attachments"),
            "{}",
            row.description
        );
        assert!(row.snoozed.is_empty() && !row.resurfaced && !row.muted);

        // Snoozed with a wake time, muted, and back from a snooze.
        let mut local = thread(&["INBOX"]);
        local.local.snoozed_until = Some(Timestamp::from_millis(3 * 3_600_000));
        local.local.muted = true;
        let row = RowDisplay::build(&local, None, None, &labels(), None, &cx);
        assert!(row.snoozed.starts_with("until "), "{}", row.snoozed);
        assert!(row.muted && !row.resurfaced);
        local.local.snoozed_until = None;
        local.local.resurfaced_at = Some(Timestamp::from_millis(60_000));
        let row = RowDisplay::build(&local, None, None, &labels(), None, &cx);
        assert!(row.snoozed.is_empty() && row.resurfaced);
        // A newer message than the wake-up: an ordinary row again.
        local.last_date = Timestamp::from_millis(120_000);
        assert!(!RowDisplay::build(&local, None, None, &labels(), None, &cx).resurfaced);

        let mut empty = thread(&[]);
        empty.subject = "  ".into();
        empty.message_count = 1;
        let row = RowDisplay::build(&empty, None, None, &labels(), None, &cx);
        assert_eq!(row.subject.as_ref(), "(no subject)");
        assert!(row.count.is_empty());
    }

    #[test]
    fn chips_show_leaf_names_colours_and_an_overflow_count() {
        let view = MailboxView::inbox();
        let cx = RowContext {
            now: Timestamp::from_millis(0),
            show_account: false,
            view: &view,
            shared: &[],
            me: None,
        };
        let row = RowDisplay::build(
            &thread(&["INBOX", "L_a", "L_b", "L_c", "L_d", "L_gone"]),
            None,
            None,
            &labels(),
            None,
            &cx,
        );
        let chips: Vec<(&str, &str, bool)> = row
            .chips
            .iter()
            .map(|c| (c.text.as_ref(), c.tooltip.as_ref(), c.color.is_some()))
            .collect();
        assert_eq!(
            chips,
            vec![
                ("Invoices", "Clients/Acme/Invoices", true),
                ("receipts", "receipts", false),
            ]
        );
        // Two more known user labels; the unknown id is ignored.
        assert_eq!(row.more_chips.as_ref(), "+2");
    }

    #[test]
    fn the_viewed_label_is_left_out_and_shared_labels_win() {
        let shared = shared();
        let labels = labels();
        let trips_color = hex_color("#fb4c2f");

        // Viewing "receipts": no chip for it. "Travel" is linked to the
        // shared label "Trips", whose name and colour are used.
        let view = MailboxView::label("L_b");
        let cx = RowContext {
            now: Timestamp::from_millis(0),
            show_account: true,
            view: &view,
            shared: &shared,
            me: None,
        };
        let account: Account = serde_json::from_value(serde_json::json!({
            "id": 1, "email": "ada@example.com", "display_name": "Ada",
            "position": 0, "color_index": 0, "signature": "", "alias": "Work",
            "authenticated": true, "created_at": 0,
        }))
        .expect("account fixture");
        let color = hex_color("#1a73e8");
        let row = RowDisplay::build(
            &thread(&["L_b", "L_c"]),
            Some(&account),
            color,
            &labels,
            None,
            &cx,
        );
        assert_eq!(row.chips.len(), 1);
        assert_eq!(row.chips[0].text.as_ref(), "Trips");
        assert_eq!(row.chips[0].tooltip.as_ref(), "Shared label: Trips");
        assert_eq!(row.chips[0].color, trips_color);
        // "me" replaces the account's own address; alias and colour are set.
        assert_eq!(row.who.as_ref(), "Maya, me");
        assert_eq!(
            row.account.as_ref().map(|(tag, _)| tag.as_ref()),
            Some("Work")
        );

        // In the shared label's own merged view its chip is redundant.
        let view = MailboxView::SharedLabel(SharedLabelId(3));
        let cx = RowContext {
            now: Timestamp::from_millis(0),
            show_account: true,
            view: &view,
            shared: &shared,
            me: None,
        };
        let row = RowDisplay::build(
            &thread(&["L_b", "L_c"]),
            Some(&account),
            color,
            &labels,
            None,
            &cx,
        );
        let texts: Vec<&str> = row.chips.iter().map(|c| c.text.as_ref()).collect();
        assert_eq!(texts, vec!["receipts"]);
    }

    #[test]
    fn the_avatar_is_the_newest_other_sender_or_the_recipient() {
        let maya = Address::new("Maya Okafor", "maya@example.com");
        let ada = Address::new("Ada", "ada@example.com");
        let priya = Address::new("Priya", "priya@example.com");
        let pick = |people: &[Address], me: Option<&str>, to: Option<&Address>| {
            let me = me.map(Me::single);
            avatar_person(people, me.as_ref(), to).map(|a| a.email.clone())
        };
        // The newest other party (senders are oldest first).
        assert_eq!(
            pick(&[maya.clone(), ada.clone()], Some("ada@example.com"), None),
            Some("maya@example.com".into())
        );
        assert_eq!(
            pick(
                &[ada.clone(), maya.clone(), priya.clone()],
                Some("ADA@example.com"),
                None
            ),
            Some("priya@example.com".into())
        );
        // Only the user wrote (Sent): the recipient, else the user.
        assert_eq!(
            pick(
                std::slice::from_ref(&ada),
                Some("ada@example.com"),
                Some(&priya)
            ),
            Some("priya@example.com".into())
        );
        assert_eq!(
            pick(std::slice::from_ref(&ada), Some("ada@example.com"), None),
            Some("ada@example.com".into())
        );
        // Another sender wins over the recipient; no account: the last one.
        assert_eq!(
            pick(
                &[ada.clone(), maya.clone()],
                Some("ada@example.com"),
                Some(&priya)
            ),
            Some("maya@example.com".into())
        );
        assert_eq!(
            pick(&[maya.clone(), ada.clone()], None, None),
            Some("ada@example.com".into())
        );
        assert_eq!(pick(&[], None, None), None);

        // The row carries it, ready to draw.
        let view = MailboxView::inbox();
        let cx = RowContext {
            now: Timestamp::from_millis(0),
            show_account: false,
            view: &view,
            shared: &[],
            me: None,
        };
        let row = RowDisplay::build(&thread(&["INBOX"]), None, None, &labels(), None, &cx);
        assert_eq!(row.avatar_name.as_ref(), "Ada");
        assert_eq!(row.avatar_email.as_ref(), "ada@example.com");
        let mut alone = thread(&["SENT"]);
        alone.participants = vec![ada.clone()];
        let account: Account = serde_json::from_value(serde_json::json!({
            "id": 1, "email": "ada@example.com", "display_name": "Ada",
            "position": 0, "color_index": 0, "signature": "", "alias": null,
            "authenticated": true, "created_at": 0,
        }))
        .expect("account fixture");
        let row = RowDisplay::build(&alone, Some(&account), None, &labels(), Some(&priya), &cx);
        assert_eq!(row.who.as_ref(), "me");
        assert_eq!(row.avatar_name.as_ref(), "Priya");
        assert_eq!(row.avatar_email.as_ref(), "priya@example.com");
    }
}

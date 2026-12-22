//! Sorting the Inbox into channels (`rumomail_core::channels`).
//!
//! [`sort_batch`] is level-triggered: it asks the store which recent Inbox
//! conversations are in no channel yet and files one batch of them. New
//! mail, a first setup, a retry after a failure and a restart are all the
//! same call, repeated until it returns 0.
//!
//! The model sees, per conversation, the newest message somebody else sent:
//! sender, subject and text (`rumomail_core::channels::mail_text`), or the
//! snippet where the text may not be sent or cannot be had. A message with a
//! one-time code goes to the fallback channel without the model seeing it.
//! The answer is untrusted: only a channel that was offered counts, anything
//! else is the fallback.

use crate::recorder::contains_code;
use rumomail_core::ai::{AiEngine, AiOutput, AiRequest, AiTask};
use rumomail_core::channels::{
    Channel, ChannelBrief, MailBrief, choose_examples, mail_text, normalize_name, tokens,
};
use rumomail_core::error::{Error, Result};
use rumomail_core::ids::{ChannelId, ThreadKey};
use rumomail_core::model::{Message, system_labels};
use rumomail_core::otp::{OneTimeCodeScanner, OtpInput};
use rumomail_core::query::AccountScope;
use rumomail_core::store::MailStore;
use rumomail_core::time::Timestamp;
use std::collections::HashMap;

/// Conversations per model call, unless their text is long.
pub const BATCH: usize = 25;
/// Text per model call, in [`tokens`]; one mail over it goes alone.
const BATCH_TOKENS: usize = 60_000;
/// The code scanner reads only the start of a long text, so it is given
/// pieces of this many bytes, each repeating the end of the one before.
const SCAN_BYTES: usize = 16 * 1024;
const SCAN_OVERLAP: usize = 1024;
/// How far back the user's own filing is searched, per channel.
pub const EXAMPLES: usize = 100;
/// Mail per channel its note is written from.
const NOTE_EXAMPLES: usize = 25;
/// The note of a channel without a description that no better note fits; the
/// examples show whose mail it is. Shown to the user too.
const PICKED_SENDERS: &str = "Only mail from the senders already put here, nothing else.";
/// Longest note on a channel (characters).
const NOTE_MAX_CHARS: usize = 400;
/// Tries at a readable answer for one batch.
const ATTEMPTS: usize = 2;

/// Puts conversations in channels.
pub type FileThreads<'a> = dyn Fn(&[(ThreadKey, ChannelId)]) -> Result<()> + 'a;

/// Saves the channels' notes, and up to which filing they were written.
pub type SaveNotes<'a> = dyn Fn(&[(ChannelId, String)], Timestamp) -> Result<()> + 'a;

/// Reads a message: its text as displayed (may be on the network), `None`
/// when it cannot be had.
pub type ReadText<'a> = dyn Fn(&Message) -> Option<String> + 'a;

pub struct Sorter<'a> {
    pub mail: &'a dyn MailStore,
    pub scanner: &'a dyn OneTimeCodeScanner,
    pub engine: &'a dyn AiEngine,
    /// Roder model reference.
    pub model: String,
    /// `None`: the user did not agree to send more than the snippet.
    pub read: Option<&'a ReadText<'a>>,
    /// Only conversations with mail since then.
    pub since: Option<Timestamp>,
    /// Only the newest so many Inbox conversations.
    pub window: Option<usize>,
    /// File conversations as `FiledBy::Sorter`.
    pub file: &'a FileThreads<'a>,
    /// Keep what was learned about the channels
    /// (`MailService::save_channel_notes`).
    pub learn: &'a SaveNotes<'a>,
}

/// File the next batch; how many conversations it held (0 = all sorted).
/// Blocking. After an `Err` nothing of the batch that needed the model is
/// filed; call again later.
pub fn sort_batch(sorter: &Sorter<'_>) -> Result<usize> {
    let mut channels = sorter.mail.list_channels(AccountScope::All)?;
    let Some(fallback) = channels.iter().find(|c| c.fallback).map(|c| c.id) else {
        return Ok(0);
    };
    let keys = sorter
        .mail
        .unfiled_threads(sorter.since, sorter.window, BATCH)?;
    let (mut count, mut size) = (0, 0);
    let (mut asked, mut briefs, mut direct) = (Vec::new(), Vec::new(), Vec::new());
    for key in keys {
        let brief = brief(sorter, &key, sorter.read)?;
        size += brief.as_ref().map_or(0, |b| tokens(&b.text));
        if size > BATCH_TOKENS && !asked.is_empty() {
            // Left for the next batch.
            break;
        }
        count += 1;
        match brief {
            Some(brief) if channels.len() > 1 => {
                asked.push(key);
                briefs.push(brief);
            }
            _ => direct.push((key, fallback)),
        }
    }
    if !direct.is_empty() {
        (sorter.file)(&direct)?;
    }
    if asked.is_empty() {
        return Ok(count);
    }

    let filed = examples(sorter)?;
    learn(sorter, &mut channels, &filed)?;
    let mut answer = None;
    for _ in 0..ATTEMPTS {
        answer = parse(&ask(sorter, &channels, &filed, briefs.clone())?, &channels);
        if answer.is_some() {
            break;
        }
    }
    let answer = answer.unwrap_or_else(|| {
        // Twice unreadable: do not ask about the same mail for ever.
        tracing::warn!(count = asked.len(), "channels: unreadable answer");
        HashMap::new()
    });
    let filed: Vec<(ThreadKey, ChannelId)> = asked
        .into_iter()
        .enumerate()
        .map(|(i, key)| (key, answer.get(&(i + 1)).copied().unwrap_or(fallback)))
        .collect();
    (sorter.file)(&filed)?;
    Ok(count)
}

/// What the model is told about a conversation; `None` when it carries a
/// one-time code (or has no message).
fn brief(
    sorter: &Sorter<'_>,
    key: &ThreadKey,
    read: Option<&ReadText<'_>>,
) -> Result<Option<MailBrief>> {
    let Some(thread) = sorter.mail.get_thread(key)? else {
        return Ok(None);
    };
    let messages = || thread.messages.iter().map(|m| &m.message);
    if messages().any(|m| contains_code(Some(sorter.scanner), m)) {
        return Ok(None);
    }
    let newest = messages()
        .filter(|m| !m.has_label(system_labels::SENT) && !m.has_label(system_labels::DRAFT))
        .max_by_key(|m| m.date)
        .or_else(|| messages().max_by_key(|m| m.date));
    let Some(m) = newest else {
        return Ok(None);
    };
    let text = match read.and_then(|read| read(m)) {
        Some(shown) => {
            let text = mail_text(&shown);
            // Before links are shortened, and then all that is sent.
            if has_code(sorter.scanner, m, &shown) || has_code(sorter.scanner, m, &text) {
                return Ok(None);
            }
            text
        }
        None => String::new(),
    };
    Ok(Some(MailBrief {
        from: match m.from.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => format!("{name} <{}>", m.from.email),
            _ => m.from.email.clone(),
        },
        subject: m.subject.clone(),
        text: if text.is_empty() {
            m.snippet.clone()
        } else {
            text
        },
        bulk: m.unsubscribe.is_some(),
    }))
}

fn has_code(scanner: &dyn OneTimeCodeScanner, m: &Message, text: &str) -> bool {
    let mut start = 0;
    loop {
        let end = text.floor_char_boundary(start + SCAN_BYTES);
        let found = scanner.detect(&OtpInput {
            from_name: m.from.name.as_deref(),
            from_email: &m.from.email,
            subject: &m.subject,
            plain: Some(&text[start..end]),
            html_text: None,
            snippet: "",
        });
        if found.is_some() {
            return true;
        }
        if end == text.len() {
            return false;
        }
        start = text.floor_char_boundary(end - SCAN_OVERLAP);
    }
}

/// The mail the user filed themselves, newest first in each channel. Mail with
/// a one-time code is left out.
fn examples(sorter: &Sorter<'_>) -> Result<Vec<(ChannelId, MailBrief)>> {
    let mut filed = Vec::new();
    for example in sorter.mail.channel_examples(EXAMPLES)? {
        if let Some(brief) = brief(sorter, &example.thread, None)? {
            filed.push((example.channel, brief));
        }
    }
    Ok(filed)
}

/// Write the channels' notes anew when the user filed enough mail since the
/// last time. Without an answer the old notes stay, and the next batch tries
/// again.
fn learn(
    sorter: &Sorter<'_>,
    channels: &mut [Channel],
    filed: &[(ChannelId, MailBrief)],
) -> Result<()> {
    let Some(upto) = sorter.mail.channel_notes_due()? else {
        return Ok(());
    };
    match write_notes(sorter, channels, filed) {
        Ok(Some(notes)) => {
            for channel in channels.iter_mut() {
                channel.learned = notes.get(&channel.id).cloned().unwrap_or_default();
            }
        }
        // Unreadable: the old notes stay until the user files more.
        Ok(None) => tracing::warn!("channels: unreadable notes"),
        Err(error) => {
            tracing::warn!(%error, "channels: could not learn from the user's filing");
            return Ok(());
        }
    }
    let learned = channels.iter().filter(|c| !c.learned.is_empty());
    let notes: Vec<_> = learned.map(|c| (c.id, c.learned.clone())).collect();
    (sorter.learn)(&notes, upto)
}

/// A note for each channel the user filed mail in; `None` when the answer
/// cannot be read.
fn write_notes(
    sorter: &Sorter<'_>,
    channels: &[Channel],
    filed: &[(ChannelId, MailBrief)],
) -> Result<Option<HashMap<ChannelId, String>>> {
    let taught = |id: ChannelId| filed.iter().any(|(channel, _)| *channel == id);
    if filed.is_empty() {
        return Ok(Some(HashMap::new()));
    }
    let briefs = channels
        .iter()
        .map(|c| {
            let own = filed.iter().filter(|(id, _)| *id == c.id);
            ChannelBrief {
                learned: String::new(),
                ..to_brief(c, own.map(|(_, m)| m.clone()).take(NOTE_EXAMPLES).collect())
            }
        })
        .collect();
    let answer = run(sorter, AiTask::LearnChannels { channels: briefs })?;
    let Some(mut notes) = parse_notes(&answer, channels) else {
        return Ok(None);
    };
    notes.retain(|id, _| taught(*id));
    for id in too_wide(sorter, channels, &notes)? {
        notes.remove(&id);
    }
    // Nothing else says what belongs in it: without this the sorter would put
    // all sorts of mail there.
    for channel in channels {
        if taught(channel.id) && channel.description.is_empty() {
            notes
                .entry(channel.id)
                .or_insert_with(|| PICKED_SENDERS.to_owned());
        }
    }
    Ok(Some(notes))
}

/// The channels whose new note takes much of the mail the user left in other
/// channels: such a note ("business mail") is wider than what they meant.
fn too_wide(
    sorter: &Sorter<'_>,
    channels: &[Channel],
    notes: &HashMap<ChannelId, String>,
) -> Result<Vec<ChannelId>> {
    let (mut from, mut mail) = (Vec::new(), Vec::new());
    for left in sorter.mail.channel_left_alone(BATCH)? {
        if let Some(brief) = brief(sorter, &left.thread, None)? {
            from.push(left.channel);
            mail.push(brief);
        }
    }
    if mail.is_empty() || notes.is_empty() {
        return Ok(Vec::new());
    }
    let mut noted = channels.to_vec();
    for channel in &mut noted {
        channel.learned = notes.get(&channel.id).cloned().unwrap_or_default();
    }
    let answer = parse(&ask(sorter, &noted, &[], mail)?, channels).unwrap_or_default();
    let mut taken: HashMap<ChannelId, usize> = HashMap::new();
    for (number, channel) in answer {
        let old = number.checked_sub(1).and_then(|ix| from.get(ix));
        if old.is_some_and(|old| *old != channel) {
            *taken.entry(channel).or_default() += 1;
        }
    }
    let most = (from.len() / 4).max(1);
    taken.retain(|_, count| *count > most);
    Ok(taken.into_keys().collect())
}

fn to_brief(channel: &Channel, examples: Vec<MailBrief>) -> ChannelBrief {
    ChannelBrief {
        name: channel.name.clone(),
        description: channel.description.clone(),
        learned: channel.learned.clone(),
        examples,
    }
}

fn ask(
    sorter: &Sorter<'_>,
    channels: &[Channel],
    filed: &[(ChannelId, MailBrief)],
    mail: Vec<MailBrief>,
) -> Result<String> {
    let mut examples: HashMap<ChannelId, Vec<MailBrief>> = HashMap::new();
    for ix in choose_examples(filed, &mail) {
        let (channel, brief) = &filed[ix];
        examples.entry(*channel).or_default().push(brief.clone());
    }
    let channels = channels
        .iter()
        .map(|c| to_brief(c, examples.remove(&c.id).unwrap_or_default()))
        .collect();
    run(sorter, AiTask::FileInChannels { channels, mail })
}

fn run(sorter: &Sorter<'_>, task: AiTask) -> Result<String> {
    let mut request = AiRequest::new(task);
    request.model = Some(sorter.model.clone());
    request.reasoning = Some("none".into());
    match sorter.engine.start(request)?.wait()? {
        AiOutput::Text { text } => Ok(text),
        _ => Err(Error::Ai("unexpected answer".into())),
    }
}

/// Channel to note, from `{"newsletters": "...", ...}`; what names no channel
/// is left out. `None` when there is no JSON object.
fn parse_notes(text: &str, channels: &[Channel]) -> Option<HashMap<ChannelId, String>> {
    let json = text.get(text.find('{')?..=text.rfind('}')?)?;
    let map: HashMap<String, serde_json::Value> = serde_json::from_str(json).ok()?;
    let notes = map.iter().filter_map(|(name, note)| {
        let name = normalize_name(name)?;
        let channel = channels.iter().find(|c| c.name == name)?;
        let note = note.as_str()?.split_whitespace().collect::<Vec<_>>();
        let note: String = note.join(" ").chars().take(NOTE_MAX_CHARS).collect();
        (!note.is_empty()).then_some((channel.id, note))
    });
    Some(notes.collect())
}

/// Mail number to channel, from `{"1": "newsletters", ...}`. Entries that
/// name no offered channel are left out; `None` when there is no JSON object.
fn parse(text: &str, channels: &[Channel]) -> Option<HashMap<usize, ChannelId>> {
    let json = text.get(text.find('{')?..=text.rfind('}')?)?;
    let map: HashMap<String, serde_json::Value> = serde_json::from_str(json).ok()?;
    Some(
        map.iter()
            .filter_map(|(number, name)| {
                let name = normalize_name(name.as_str()?)?;
                let channel = channels.iter().find(|c| c.name == name)?;
                Some((number.trim().parse().ok()?, channel.id))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{CodesInSubject, FakeAi, Mail};
    use rumomail_core::channels::{ChannelSpec, FiledBy};
    use rumomail_core::ids::AccountId;

    struct Box_ {
        mail: Mail,
        account: AccountId,
    }

    impl Box_ {
        fn new() -> Self {
            let mail = Mail::new();
            let account = mail.account();
            mail.store().ensure_starter_channels().unwrap();
            Self { mail, account }
        }
        fn add(&self, thread: &str, from: &str, subject: &str, date: i64) -> ThreadKey {
            self.mail.add(
                self.account,
                &format!("m-{thread}-{date}"),
                thread,
                from,
                subject,
                date,
                false,
            );
            ThreadKey::new(self.account, thread)
        }
        fn sort(&self, ai: &FakeAi) -> Result<usize> {
            self.sort_reading(ai, None, None)
        }
        fn sort_reading(
            &self,
            ai: &FakeAi,
            read: Option<&ReadText<'_>>,
            since: Option<Timestamp>,
        ) -> Result<usize> {
            let store = self.mail.store();
            sort_batch(&Sorter {
                mail: store.as_ref(),
                scanner: &CodesInSubject,
                engine: ai,
                model: "roder/codex/gpt-6-luna".into(),
                read,
                since,
                window: None,
                file: &|threads| store.file_threads(threads, FiledBy::Sorter).map(|_| ()),
                learn: &|notes, upto| store.save_channel_notes(notes, upto),
            })
        }
        fn channel(&self, key: &ThreadKey) -> Option<String> {
            let store = self.mail.store();
            let (_, id) = store
                .channels_of(std::slice::from_ref(key))
                .unwrap()
                .pop()?;
            let all = store.list_channels(AccountScope::All).unwrap();
            all.into_iter().find(|c| c.id == id).map(|c| c.name)
        }
        fn id(&self, name: &str) -> ChannelId {
            let all = self.mail.store().list_channels(AccountScope::All).unwrap();
            all.iter().find(|c| c.name == name).unwrap().id
        }
    }

    fn asked(ai: &FakeAi, index: usize) -> (Vec<ChannelBrief>, Vec<MailBrief>) {
        match &ai.requests.lock()[index].task {
            AiTask::FileInChannels { channels, mail } => (channels.clone(), mail.clone()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn files_new_mail_with_luna_and_no_reasoning() {
        let b = Box_::new();
        let old = b.add("t1", "News <news@letter.io>", "Weekly digest", 10);
        let new = b.add("t2", "ada@work.com", "Lunch?", 20);
        // Newest first: 1 is t2. A name with `#` counts; an unknown one does not.
        let ai = FakeAi::answering("```json\n{\"1\": \"spam-pile\", \"2\": \"#Newsletters\"}\n```");
        assert_eq!(b.sort(&ai).unwrap(), 2);
        assert_eq!(b.channel(&old).as_deref(), Some("newsletters"));
        assert_eq!(b.channel(&new).as_deref(), Some("general"));
        let request = ai.requests.lock()[0].clone();
        assert_eq!(request.model.as_deref(), Some("roder/codex/gpt-6-luna"));
        assert_eq!(request.reasoning.as_deref(), Some("none"));

        // Everything is filed: no more questions, not even for a reply.
        b.add("t1", "news@letter.io", "Weekly digest", 30);
        assert_eq!(b.sort(&ai).unwrap(), 0);
        assert_eq!(ai.requests.lock().len(), 1);
    }

    #[test]
    fn what_the_user_filed_teaches_the_sorter_and_is_never_moved() {
        let b = Box_::new();
        let trips = b
            .mail
            .store()
            .create_channel(&ChannelSpec {
                name: "Trips".into(),
                description: String::new(),
            })
            .unwrap();
        let mine = b.add("t1", "Air <fly@air.com>", "Your flight to Oslo", 10);
        let coded = b.add("t2", "fly@air.com", "Your code 482913", 11);
        for key in [&mine, &coded] {
            b.mail
                .store()
                .file_threads(&[(key.clone(), trips.id)], FiledBy::User)
                .unwrap();
        }
        let new = b.add("t3", "fly@air.com", "Your flight to Bergen", 20);
        // One answer for both questions: a note for #trips, and mail 1.
        let ai = FakeAi::answering(
            r##"{"1": "trips", "#Trips": " Flights\nand hotels ", "receipts": "?", "x": "y"}"##,
        );
        assert_eq!(b.sort(&ai).unwrap(), 1);
        assert_eq!(b.channel(&new).as_deref(), Some("trips"));
        // First it learns, then it sorts with what it learned.
        {
            let requests = ai.requests.lock();
            assert_eq!(requests.len(), 2);
            let AiTask::LearnChannels { channels } = &requests[0].task else {
                panic!("{:?}", requests[0].task);
            };
            let examples: usize = channels.iter().map(|c| c.examples.len()).sum();
            assert_eq!(examples, 1, "the mail with a code is not shown");
            assert_eq!(requests[0].reasoning.as_deref(), Some("none"));
        }
        let (channels, _) = asked(&ai, 1);
        let learned = |name: &str| {
            let all = b.mail.store().list_channels(AccountScope::All).unwrap();
            all.into_iter().find(|c| c.name == name).unwrap().learned
        };
        assert_eq!(learned("trips"), "Flights and hotels");
        // Nothing of the user's is in #receipts: nothing to learn from.
        assert_eq!(learned("receipts"), "");
        let brief = channels.iter().find(|c| c.name == "trips").unwrap();
        assert_eq!(brief.learned, "Flights and hotels");
        // The example with a code in it stays on this Mac.
        assert_eq!(brief.examples.len(), 1);
        assert_eq!(brief.examples[0].subject, "Your flight to Oslo");

        // Not again until the user files more.
        b.add("t4", "fly@air.com", "Your flight to Rome", 30);
        b.sort(&ai).unwrap();
        assert_eq!(ai.requests.lock().len(), 3);

        // The sorter cannot move it, whatever it says.
        b.mail
            .store()
            .file_threads(&[(mine.clone(), b.id("general"))], FiledBy::Sorter)
            .unwrap();
        assert_eq!(b.channel(&mine).as_deref(), Some("trips"));
    }

    #[test]
    fn a_note_that_takes_other_channels_mail_is_not_kept() {
        let b = Box_::new();
        let store = b.mail.store();
        let desk = ChannelSpec {
            name: "desk".into(),
            description: String::new(),
        };
        let desk = store.create_channel(&desk).unwrap().id;
        for (id, at) in [("t1", 10), ("t2", 11)] {
            let left = b.add(id, "ada@work.com", "Report", at);
            store
                .file_threads(&[(left, b.id("general"))], FiledBy::Sorter)
                .unwrap();
        }
        let mine = b.add("t3", "bob@work.com", "Lunch", 12);
        store.file_threads(&[(mine, desk)], FiledBy::User).unwrap();
        b.add("t4", "eve@else.com", "Hello", 20);
        let ai = FakeAi::answering(r#"{"1": "desk", "2": "desk", "desk": "All work mail"}"#);
        assert_eq!(b.sort(&ai).unwrap(), 1);
        // The notes, the trial on what was left alone, the new mail.
        assert_eq!(ai.requests.lock().len(), 3);
        let note = |channels: &[ChannelBrief]| {
            let desk = channels.iter().find(|c| c.name == "desk");
            desk.unwrap().learned.clone()
        };
        let (tried, mail) = asked(&ai, 1);
        assert_eq!((note(&tried).as_str(), mail.len()), ("All work mail", 2));
        assert_eq!(note(&asked(&ai, 2).0), PICKED_SENDERS);
    }

    #[test]
    fn mail_with_a_one_time_code_never_reaches_the_model() {
        let b = Box_::new();
        let coded = b.add("t1", "noreply@bank.com", "Your code is 482913", 10);
        let ai = FakeAi::answering(r#"{"1": "notifications"}"#);
        assert_eq!(b.sort(&ai).unwrap(), 1);
        assert_eq!(b.channel(&coded).as_deref(), Some("general"));
        assert!(ai.requests.lock().is_empty());
    }

    #[test]
    fn the_text_is_sent_when_the_user_agreed_and_long_mail_goes_in_small_batches() {
        let b = Box_::new();
        for i in 0..6 {
            b.add(&format!("t{i}"), "ada@work.com", "Report", 10 + i);
        }
        let ai = FakeAi::answering(r#"{"1": "receipts"}"#);
        let long = |_: &Message| Some("word ".repeat(100_000));
        let mut sorted = Vec::new();
        loop {
            match b.sort_reading(&ai, Some(&long), None).unwrap() {
                0 => break,
                n => sorted.push(n),
            }
        }
        // Three capped mails fill a request.
        assert_eq!(sorted, [3, 3]);
        for index in 0..2 {
            let (_, mail) = asked(&ai, index);
            assert!(mail.iter().map(|m| tokens(&m.text)).sum::<usize>() <= BATCH_TOKENS);
            assert!(mail[0].text.starts_with("word word"));
        }

        // Not to be had: the snippet, as without the user's agreement.
        b.add("t9", "ada@work.com", "Lunch?", 90);
        b.sort_reading(&ai, Some(&|_| None), None).unwrap();
        let (_, mail) = asked(&ai, 2);
        assert!(!mail[0].text.contains("word"));
    }

    /// The real scanner reads only the start of a text.
    struct CodesInTheStart;
    impl OneTimeCodeScanner for CodesInTheStart {
        fn detect(&self, input: &OtpInput<'_>) -> Option<rumomail_core::otp::OneTimeCode> {
            let start: String = input.plain?.chars().take(24 * 1024).collect();
            let subject = if start.contains("482913") { "code" } else { "" };
            CodesInSubject.detect(&OtpInput {
                subject,
                ..OtpInput::default()
            })
        }
    }

    #[test]
    fn a_code_anywhere_in_the_text_keeps_the_mail_here() {
        let b = Box_::new();
        let key = b.add("t1", "noreply@bank.com", "Hello", 10);
        let ai = FakeAi::answering(r#"{"1": "receipts"}"#);
        for before in [0, SCAN_BYTES - 3, 40_000] {
            let text = format!("{}482913", "x".repeat(before));
            assert!(has_code(
                &CodesInTheStart,
                &b.mail.store().get_thread(&key).unwrap().unwrap().messages[0].message,
                &text
            ));
        }
        let store = b.mail.store();
        sort_batch(&Sorter {
            mail: store.as_ref(),
            scanner: &CodesInTheStart,
            engine: ai.as_ref(),
            model: String::new(),
            read: Some(&|_| Some(format!("{}482913", "x ".repeat(20_000)))),
            since: None,
            window: None,
            file: &|threads| store.file_threads(threads, FiledBy::Sorter).map(|_| ()),
            learn: &|_, _| Ok(()),
        })
        .unwrap();
        assert!(ai.requests.lock().is_empty());
        assert_eq!(b.channel(&key).as_deref(), Some("general"));
    }

    #[test]
    fn only_new_mail_or_everything_again_but_never_what_the_user_filed() {
        let b = Box_::new();
        let old = b.add("t1", "ada@work.com", "Old", 10);
        let new = b.add("t2", "ada@work.com", "New", 20);
        let mine = b.add("t3", "ada@work.com", "Mine", 30);
        let store = b.mail.store();
        store
            .file_threads(&[(mine.clone(), b.id("receipts"))], FiledBy::User)
            .unwrap();
        let ai = FakeAi::answering("{}");
        let since = Some(Timestamp(20));
        assert_eq!(b.sort_reading(&ai, None, since).unwrap(), 1);
        assert_eq!(b.channel(&new).as_deref(), Some("general"));
        assert_eq!(b.channel(&old), None);

        store.unfile_sorted().unwrap();
        assert_eq!(b.channel(&new), None);
        *ai.answer.lock() = Ok(r#"{"1": "newsletters", "2": "newsletters"}"#.into());
        assert_eq!(b.sort(&ai).unwrap(), 2);
        for key in [&old, &new] {
            assert_eq!(b.channel(key).as_deref(), Some("newsletters"));
        }
        assert_eq!(b.channel(&mine).as_deref(), Some("receipts"));
    }

    #[test]
    fn a_failure_leaves_mail_unfiled_and_garbage_does_not_loop() {
        let b = Box_::new();
        let key = b.add("t1", "ada@work.com", "Lunch?", 10);
        let ai = FakeAi::answering("");
        *ai.answer.lock() = Err("not signed in".into());
        assert!(b.sort(&ai).is_err());
        assert_eq!(b.channel(&key), None);

        *ai.answer.lock() = Ok("I cannot do that".into());
        assert_eq!(b.sort(&ai).unwrap(), 1);
        assert_eq!(ai.requests.lock().len(), 1 + ATTEMPTS);
        assert_eq!(b.channel(&key).as_deref(), Some("general"));
        assert_eq!(b.sort(&ai).unwrap(), 0);
    }
}

//! Sorting the Inbox into channels (`rumomail_core::channels`).
//!
//! [`sort_batch`] is level-triggered: it asks the store which recent Inbox
//! conversations are in no channel yet and files one batch of them. New
//! mail, a first setup, a retry after a failure and a restart are all the
//! same call, repeated until it returns 0.
//!
//! The model sees, per conversation, the newest message somebody else sent:
//! sender, subject and snippet, never a body. A message with a one-time code
//! goes to the fallback channel without the model seeing it. The answer is
//! untrusted: only a channel that was offered counts, anything else is the
//! fallback.

use crate::recorder::contains_code;
use rumomail_core::ai::{AiEngine, AiOutput, AiRequest, AiTask};
use rumomail_core::channels::{Channel, ChannelBrief, MailBrief, normalize_name};
use rumomail_core::error::{Error, Result};
use rumomail_core::ids::{ChannelId, ThreadKey};
use rumomail_core::model::{Message, system_labels};
use rumomail_core::otp::OneTimeCodeScanner;
use rumomail_core::query::AccountScope;
use rumomail_core::store::MailStore;
use std::collections::HashMap;

/// Only this many of the newest Inbox conversations are sorted.
pub const WINDOW: usize = 200;
/// Conversations per model call.
pub const BATCH: usize = 25;
/// Examples per channel in the prompt.
pub const EXAMPLES: usize = 12;
/// Tries at a readable answer for one batch.
const ATTEMPTS: usize = 2;

/// Puts conversations in channels.
pub type FileThreads<'a> = dyn Fn(&[(ThreadKey, ChannelId)]) -> Result<()> + 'a;

pub struct Sorter<'a> {
    pub mail: &'a dyn MailStore,
    pub scanner: &'a dyn OneTimeCodeScanner,
    pub engine: &'a dyn AiEngine,
    /// Roder model reference.
    pub model: String,
    /// File conversations as `FiledBy::Sorter`.
    pub file: &'a FileThreads<'a>,
}

/// File the next batch; how many conversations it held (0 = all sorted).
/// Blocking. After an `Err` nothing of the batch that needed the model is
/// filed; call again later.
pub fn sort_batch(sorter: &Sorter<'_>) -> Result<usize> {
    let channels = sorter.mail.list_channels(AccountScope::All)?;
    let Some(fallback) = channels.iter().find(|c| c.fallback).map(|c| c.id) else {
        return Ok(0);
    };
    let keys = sorter.mail.unfiled_threads(WINDOW, BATCH)?;
    if keys.is_empty() {
        return Ok(0);
    }
    let count = keys.len();
    let (mut asked, mut briefs, mut direct) = (Vec::new(), Vec::new(), Vec::new());
    for key in keys {
        match brief(sorter, &key)? {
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

    let mut answer = None;
    for _ in 0..ATTEMPTS {
        answer = parse(&ask(sorter, &channels, briefs.clone())?, &channels);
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
fn brief(sorter: &Sorter<'_>, key: &ThreadKey) -> Result<Option<MailBrief>> {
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
    Ok(newest.map(brief_of))
}

fn brief_of(m: &Message) -> MailBrief {
    MailBrief {
        from: match m.from.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => format!("{name} <{}>", m.from.email),
            _ => m.from.email.clone(),
        },
        subject: m.subject.clone(),
        snippet: m.snippet.clone(),
        bulk: m.unsubscribe.is_some(),
    }
}

fn ask(sorter: &Sorter<'_>, channels: &[Channel], mail: Vec<MailBrief>) -> Result<String> {
    let mut examples: HashMap<ChannelId, Vec<MailBrief>> = HashMap::new();
    for example in sorter.mail.channel_examples(EXAMPLES)? {
        if let Some(brief) = brief(sorter, &example.thread)? {
            examples.entry(example.channel).or_default().push(brief);
        }
    }
    let channels = channels
        .iter()
        .map(|c| ChannelBrief {
            name: c.name.clone(),
            description: c.description.clone(),
            examples: examples.remove(&c.id).unwrap_or_default(),
        })
        .collect();
    let mut request = AiRequest::new(AiTask::FileInChannels { channels, mail });
    request.model = Some(sorter.model.clone());
    request.reasoning = Some("none".into());
    match sorter.engine.start(request)?.wait()? {
        AiOutput::Text { text } => Ok(text),
        _ => Err(Error::Ai("unexpected answer".into())),
    }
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
            let store = self.mail.store();
            sort_batch(&Sorter {
                mail: store.as_ref(),
                scanner: &CodesInSubject,
                engine: ai,
                model: "roder/codex/gpt-6-luna".into(),
                file: &|threads| store.file_threads(threads, FiledBy::Sorter).map(|_| ()),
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
        let ai = FakeAi::answering(r#"{"1": "trips"}"#);
        assert_eq!(b.sort(&ai).unwrap(), 1);
        assert_eq!(b.channel(&new).as_deref(), Some("trips"));
        let (channels, _) = asked(&ai, 0);
        let brief = channels.iter().find(|c| c.name == "trips").unwrap();
        // The example with a code in it stays on this Mac.
        assert_eq!(brief.examples.len(), 1);
        assert_eq!(brief.examples[0].subject, "Your flight to Oslo");

        // The sorter cannot move it, whatever it says.
        b.mail
            .store()
            .file_threads(&[(mine.clone(), b.id("general"))], FiledBy::Sorter)
            .unwrap();
        assert_eq!(b.channel(&mine).as_deref(), Some("trips"));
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

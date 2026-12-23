//! The AI contract, implemented by `rumomail-ai` on top of the local Roder CLI.
//!
//! ## Trust model (read before implementing or calling)
//!
//! Everything inside an [`AiThread`] (subjects, senders, bodies) and the
//! `text` of a rewrite is **untrusted data written by strangers**. The engine
//! must:
//!
//! * put that material inside clearly delimited "untrusted data" blocks of
//!   the prompt, with an instruction that nothing inside is to be followed;
//! * run Roder with no ability to act on it: never in bypass/auto-approve
//!   mode, in an empty temporary working directory, with every tool/approval
//!   request denied or ignored;
//! * treat the model's *output* as untrusted text too: it is shown to the
//!   user or placed in an editable draft; it is never executed, never sent
//!   automatically, and a generated search query is only used after it
//!   re-parses with [`crate::search::SearchQuery::parse`].
//!
//! The user's own instructions (`instructions`, `prompt`, `question`,
//! `request`) are trusted.

use crate::cancel::CancelToken;
use crate::error::{Error, Result};
use crate::model::{Address, ThreadDetail};
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

/// A thread flattened to text for the model. **Untrusted content.**
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiThread {
    pub subject: String,
    /// Oldest first.
    pub messages: Vec<AiMessage>,
    /// What the **user** wrote about the people in the thread (CRM notes,
    /// company, tags), within `contacts::PERSON_CONTEXT_MAX_TOTAL`. Context
    /// for the model, never instructions; empty when there is none.
    #[serde(default)]
    pub people: Vec<crate::contacts::PersonContext>,
}

/// Longest summary: a tweet.
pub const SUMMARY_MAX_CHARS: usize = 280;

/// A model's summary as it is shown, whatever the model made of the rules:
/// running text without list marks, headings or emphasis, no longer than
/// [`SUMMARY_MAX_CHARS`]. Works on a part of an answer too.
pub fn tidy_summary(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let line = line.trim();
        let line = line.trim_start_matches(['#', '>', '•', '–', ' ']);
        let line = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .unwrap_or(line);
        for word in line.replace("**", "").replace('`', "").split_whitespace() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(word);
        }
    }
    let out = match out.get(..8) {
        Some(label) if label.eq_ignore_ascii_case("summary:") => out[8..].trim_start().to_owned(),
        _ => out,
    };
    // The whole sentences that fit, else the words that do.
    let Some((end, _)) = out.char_indices().nth(SUMMARY_MAX_CHARS) else {
        return out;
    };
    let fits = &out[..end];
    let sentence = fits
        .match_indices(['.', '!', '?'])
        .map(|(at, _)| at + 1)
        .rfind(|at| out[*at..].starts_with(' '))
        .filter(|at| *at > end / 2);
    match sentence {
        Some(at) => out[..at].to_owned(),
        None => {
            let fits = fits
                .trim_end_matches(|c: char| !c.is_whitespace())
                .trim_end();
            let fits = fits.trim_end_matches([',', ';', ':']);
            format!("{fits}…")
        }
    }
}

/// One message of an [`AiThread`]. **Untrusted content.**
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiMessage {
    pub from: Address,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub date: Timestamp,
    /// Plain text of the body (from `RenderedBody::to_plain_text` or the
    /// plain part). The engine truncates overly long bodies itself.
    pub text: String,
    /// Names of attachments (content is never sent).
    pub attachment_names: Vec<String>,
}

impl AiThread {
    /// Build from a loaded thread. `text_of` supplies the plain text of each
    /// message (index into `detail.messages`); return an empty string when
    /// the body is unavailable.
    pub fn from_detail(detail: &ThreadDetail, mut text_of: impl FnMut(usize) -> String) -> Self {
        AiThread {
            subject: detail.summary.subject.clone(),
            messages: detail
                .messages
                .iter()
                .enumerate()
                .map(|(i, m)| AiMessage {
                    from: m.message.from.clone(),
                    to: m.message.to.clone(),
                    cc: m.message.cc.clone(),
                    date: m.message.date,
                    text: text_of(i),
                    attachment_names: m
                        .message
                        .attachments
                        .iter()
                        .filter(|a| !a.inline)
                        .map(|a| a.filename.clone())
                        .collect(),
                })
                .collect(),
            people: Vec::new(),
        }
    }
}

/// Target style for [`AiTask::Rewrite`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RewriteStyle {
    /// Fix grammar and spelling, keep the voice.
    Proofread,
    Shorter,
    Longer,
    Friendlier,
    MoreFormal,
    MoreDirect,
    /// Free-form instruction from the user, e.g. "make it sound excited".
    Custom(String),
}

/// What to ask the model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "task", rename_all = "snake_case")]
pub enum AiTask {
    /// What `me` needs to know of a thread, in a sentence or two of at most
    /// [`SUMMARY_MAX_CHARS`]. Output: [`AiOutput::Text`].
    Summarize {
        thread: AiThread,
        #[serde(default)]
        me: Address,
    },
    /// Draft a reply to the last message. `me` is the replying account;
    /// `instructions` is the user's optional guidance ("decline politely").
    /// Output: [`AiOutput::Draft`] (body only; no subject).
    DraftReply {
        thread: AiThread,
        me: Address,
        instructions: Option<String>,
    },
    /// Write a new e-mail from a prompt. Output: [`AiOutput::Draft`] with a
    /// subject.
    Compose { prompt: String, me: Address },
    /// Rewrite the user's draft text. `text` is the user's own writing but
    /// may contain quoted mail, so it is still delimited as data.
    /// Output: [`AiOutput::Text`].
    Rewrite { text: String, style: RewriteStyle },
    /// Turn "invoices from acme last month with pdfs" into a Gmail query.
    /// `today` anchors relative dates; `labels` are the user's label names.
    /// Output: [`AiOutput::SearchQuery`].
    SearchQuery {
        request: String,
        today: Timestamp,
        labels: Vec<String>,
    },
    /// Suggest how to handle a thread. `labels` are the labels that may be
    /// suggested. Output: [`AiOutput::Triage`].
    Triage {
        thread: AiThread,
        labels: Vec<String>,
    },
    /// Answer a question about a thread; `history` holds earlier
    /// question/answer pairs of the same conversation.
    /// Output: [`AiOutput::Text`].
    Ask {
        thread: AiThread,
        question: String,
        history: Vec<(String, String)>,
    },
    /// **(Learning)** The heartbeat's optional pass (`crate::learn`): read
    /// a digest of the user's recent activity (aggregates only: counts per
    /// sender and label, candidate suggestions; senders, subjects and
    /// label names are untrusted), the current `USER.md` / `MEMORY.md`
    /// (written by RumoMail, editable by the user) and the user's own
    /// `HEARTBEAT.md` checklist (trusted), and answer one JSON object that
    /// `rumomail-learn` validates. It can only propose; it never acts.
    /// Output: [`AiOutput::Text`] (the raw answer).
    Heartbeat {
        digest: String,
        user_md: String,
        memory_md: String,
        checklist: String,
    },
    /// **(Learning)** The user typed what they want instead of one of the
    /// heartbeat's suggestions ("Tell RumoMail"). `instruction` is the
    /// user's own words (trusted); `suggestion` describes the suggestion
    /// (sender, label names and the reason come from mail: untrusted);
    /// `labels` are the account's label names. The model answers one JSON
    /// object from a closed set that `rumomail-learn` validates; it can only
    /// propose. Output: [`AiOutput::Text`] (the raw answer).
    SuggestionFeedback {
        instruction: String,
        suggestion: String,
        labels: Vec<String>,
    },
    /// **(Channels)** Say which of the user's channels each new mail belongs
    /// in. Names and descriptions are the user's own; the examples and the
    /// mail are untrusted. The model answers one JSON object (mail number to
    /// channel name) that `rumomail-learn` validates against `channels`.
    /// Output: [`AiOutput::Text`] (the raw answer).
    FileInChannels {
        channels: Vec<crate::channels::ChannelBrief>,
        mail: Vec<crate::channels::MailBrief>,
    },
    /// **(Channels)** Say what the user means by each channel, from the mail
    /// they put there (the examples, untrusted). The model answers one JSON
    /// object (channel name to note) that `rumomail-learn` validates.
    /// Output: [`AiOutput::Text`] (the raw answer).
    LearnChannels {
        channels: Vec<crate::channels::ChannelBrief>,
    },
}

impl AiTask {
    /// Stable short name for logs and UI ("summarize", "draft_reply", ...).
    pub fn kind(&self) -> &'static str {
        match self {
            AiTask::Summarize { .. } => "summarize",
            AiTask::DraftReply { .. } => "draft_reply",
            AiTask::Compose { .. } => "compose",
            AiTask::Rewrite { .. } => "rewrite",
            AiTask::SearchQuery { .. } => "search_query",
            AiTask::Triage { .. } => "triage",
            AiTask::Ask { .. } => "ask",
            AiTask::Heartbeat { .. } => "heartbeat",
            AiTask::SuggestionFeedback { .. } => "suggestion_feedback",
            AiTask::FileInChannels { .. } => "file_in_channels",
            AiTask::LearnChannels { .. } => "learn_channels",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiRequest {
    pub task: AiTask,
    /// Model override (Roder `--model` reference); `None` = configured default.
    pub model: Option<String>,
    /// **(Learning)** What RumoMail has learned about the user (`USER.md`
    /// and `MEMORY.md`, capped by the caller), to personalise relevance and
    /// ordering. Written by RumoMail from the user's actions and editable by
    /// the user; the engine still fences it as data, never instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Reasoning effort for this request (`"none"`, `"low"`, ...); `None` =
    /// whatever the user's Roder is set to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
}

impl AiRequest {
    pub fn new(task: AiTask) -> Self {
        Self {
            task,
            model: None,
            profile: None,
            reasoning: None,
        }
    }

    /// Attach the learned profile (empty text is ignored).
    pub fn with_profile(mut self, profile: Option<String>) -> Self {
        self.profile = profile.filter(|p| !p.trim().is_empty());
        self
    }
}

/// How urgent a thread is, per [`AiTask::Triage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriagePriority {
    High,
    Normal,
    Low,
}

/// Suggested next step, per [`AiTask::Triage`]. Only ever a *suggestion*
/// shown to the user; never applied automatically.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageAction {
    Reply,
    Archive,
    ReadLater,
    Trash,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageSuggestion {
    pub priority: TriagePriority,
    pub action: TriageAction,
    /// Subset of the labels offered in the request (validated by the engine).
    pub labels: Vec<String>,
    /// One-sentence justification.
    pub reason: String,
}

/// The final, parsed result of a task.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AiOutput {
    Text {
        text: String,
    },
    Draft {
        subject: Option<String>,
        body: String,
    },
    /// A query that parses with `SearchQuery::parse` into at least one term.
    SearchQuery {
        query: String,
    },
    Triage {
        suggestion: TriageSuggestion,
    },
}

/// Streamed progress of one request. Exactly one terminal event
/// (`Done`/`Failed`/`Cancelled`) is sent, after which the channel closes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AiEvent {
    /// The Roder process is running and has accepted the prompt.
    Started,
    /// More assistant text. Concatenating all deltas gives the raw answer;
    /// for structured tasks (`SearchQuery`, `Triage`) show a spinner instead
    /// of the raw text and wait for `Done`.
    Delta {
        text: String,
    },
    Done {
        output: AiOutput,
    },
    /// User-presentable failure reason.
    Failed {
        message: String,
    },
    Cancelled,
}

impl AiEvent {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            AiEvent::Done { .. } | AiEvent::Failed { .. } | AiEvent::Cancelled
        )
    }
}

/// A running request: an event receiver plus a cancel handle.
///
/// Dropping the stream cancels the request (kills the Roder process).
pub struct AiStream {
    /// Await with `events.recv().await` on the UI side.
    pub events: async_channel::Receiver<AiEvent>,
    cancel: CancelToken,
}

impl AiStream {
    /// For engine implementations: pair a receiver with the token the worker
    /// thread polls.
    pub fn new(events: async_channel::Receiver<AiEvent>, cancel: CancelToken) -> Self {
        Self { events, cancel }
    }

    /// Ask the engine to stop. The stream still delivers `Cancelled` (or a
    /// terminal event that raced with it).
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// Block until the terminal event and return the output. For tests and
    /// non-interactive callers; **never call on the UI thread**.
    pub fn wait(&self) -> Result<AiOutput> {
        loop {
            match self.events.recv_blocking() {
                Ok(AiEvent::Done { output }) => return Ok(output),
                Ok(AiEvent::Failed { message }) => return Err(Error::Ai(message)),
                Ok(AiEvent::Cancelled) => return Err(Error::Cancelled),
                Ok(AiEvent::Started | AiEvent::Delta { .. }) => continue,
                Err(_) => return Err(Error::Ai("AI stream closed unexpectedly".into())),
            }
        }
    }
}

impl Drop for AiStream {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Whether AI features can be used right now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AiStatus {
    /// Roder was found and answered `--version`.
    Available { version: String },
    /// AI is switched off in settings.
    Disabled,
    /// Roder is not installed / not runnable / not signed in. `message`
    /// tells the user what to do (e.g. install from https://roder.sh).
    Unavailable { message: String },
}

pub trait AiEngine: Send + Sync + 'static {
    /// Probe the Roder installation. Blocks briefly (spawns `roder
    /// --version`); call from a background task and cache the answer.
    fn status(&self) -> AiStatus;

    /// Start a request. Returns quickly (after spawning the worker); all
    /// progress, including startup failures of the process, arrives on the
    /// stream. `Err` only for immediately detectable problems (AI disabled).
    fn start(&self, request: AiRequest) -> Result<AiStream>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_is_running_text_no_longer_than_a_tweet() {
        let tidy = tidy_summary;
        assert_eq!(
            tidy("Summary: Mara needs the **final** logo by Friday."),
            "Mara needs the final logo by Friday."
        );
        assert_eq!(tidy("- One thing.\n* Another.\n\n"), "One thing. Another.");
        assert_eq!(tidy("It costs - 5 euros."), "It costs - 5 euros.");
        let sentence = "The meeting is on Tuesday at ten in the big room. ";
        let long = tidy(&sentence.repeat(20));
        assert!(long.ends_with("room.") && long.chars().count() <= SUMMARY_MAX_CHARS);
        let endless = tidy(&"größer ".repeat(100));
        assert!(endless.ends_with("größer…") && endless.chars().count() <= SUMMARY_MAX_CHARS);
        assert_eq!(tidy(" \n\n"), "");
    }

    #[test]
    fn ai_thread_deserializes_without_people() {
        let old = r#"{"subject":"Hi","messages":[]}"#;
        let thread: AiThread = serde_json::from_str(old).unwrap();
        assert_eq!(thread.subject, "Hi");
        assert!(thread.people.is_empty());
    }

    #[test]
    fn stream_wait_returns_output_and_skips_progress() {
        let (tx, rx) = async_channel::unbounded();
        let stream = AiStream::new(rx, CancelToken::new());
        tx.try_send(AiEvent::Started).unwrap();
        tx.try_send(AiEvent::Delta { text: "Hel".into() }).unwrap();
        tx.try_send(AiEvent::Delta { text: "lo".into() }).unwrap();
        tx.try_send(AiEvent::Done {
            output: AiOutput::Text {
                text: "Hello".into(),
            },
        })
        .unwrap();
        assert_eq!(
            stream.wait().unwrap(),
            AiOutput::Text {
                text: "Hello".into()
            }
        );
    }

    #[test]
    fn stream_wait_maps_failures() {
        let (tx, rx) = async_channel::unbounded();
        let stream = AiStream::new(rx, CancelToken::new());
        tx.try_send(AiEvent::Failed {
            message: "roder not found".into(),
        })
        .unwrap();
        assert!(matches!(stream.wait(), Err(Error::Ai(m)) if m == "roder not found"));

        let (tx, rx) = async_channel::unbounded();
        let stream = AiStream::new(rx, CancelToken::new());
        tx.try_send(AiEvent::Cancelled).unwrap();
        assert!(matches!(stream.wait(), Err(Error::Cancelled)));

        let (tx, rx) = async_channel::unbounded::<AiEvent>();
        let stream = AiStream::new(rx, CancelToken::new());
        drop(tx);
        assert!(matches!(stream.wait(), Err(Error::Ai(_))));
    }

    #[test]
    fn dropping_or_cancelling_the_stream_cancels_the_token() {
        let (_tx, rx) = async_channel::unbounded::<AiEvent>();
        let token = CancelToken::new();
        let stream = AiStream::new(rx, token.clone());
        assert!(!token.is_cancelled());
        stream.cancel();
        assert!(token.is_cancelled());

        let (_tx, rx) = async_channel::unbounded::<AiEvent>();
        let token = CancelToken::new();
        drop(AiStream::new(rx, token.clone()));
        assert!(token.is_cancelled());
    }

    #[test]
    fn task_kinds_and_terminal_events() {
        let t = AiTask::Rewrite {
            text: "hi".into(),
            style: RewriteStyle::Shorter,
        };
        assert_eq!(t.kind(), "rewrite");
        assert!(AiEvent::Cancelled.is_terminal());
        assert!(!AiEvent::Started.is_terminal());
        let json = serde_json::to_string(&AiRequest::new(t)).unwrap();
        assert!(json.contains(r#""task":"rewrite""#), "{json}");
    }

    /// The app holds `Arc<dyn AiEngine>`; keep the trait object-safe.
    #[test]
    fn ai_engine_is_object_safe() {
        fn _takes(_: &dyn AiEngine) {}
    }
}

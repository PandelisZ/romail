//! Sorts a set of mail into channels with the app's prompt and engine, and
//! counts tokens and time, to compare models, prompts and settings.
//!
//! ```text
//! channel_eval < run.json > result.json
//! ```
//!
//! See [`Run`] for the input. It costs money and needs a signed-in Roder.

use rumomail_ai::prompt::{build, build_channel_sort};
use rumomail_ai::protocol::Usage;
use rumomail_ai::{RawOutcome, RoderEngine};
use rumomail_core::CancelToken;
use rumomail_core::ai::AiTask;
use rumomail_core::channels::{
    ChannelBrief, MailBrief, TEXT_MAX_TOKENS, choose_examples, mail_text, normalize_name,
};
use rumomail_core::config::AiConfig;
use rumomail_core::ids::ChannelId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

#[derive(Deserialize)]
struct Run {
    model: String,
    reasoning: String,
    /// Ask this instead of sorting mail; the answer is in `answer`.
    ask: Option<String>,
    #[serde(default)]
    channels: Vec<Named>,
    #[serde(default)]
    mail: Vec<Mail>,
    /// Write notes on the channels from `filed` instead; see `answer`.
    #[serde(default)]
    notes: bool,
    /// Mails per request.
    #[serde(default = "one")]
    batch: usize,
    /// Another `roder` than the installed one.
    roder: Option<std::path::PathBuf>,
    /// Requests at the same time.
    #[serde(default = "one")]
    at_once: usize,
    /// Mail the user filed, newest first, to learn from.
    #[serde(default)]
    filed: Vec<Filed>,
    /// Show this many of the newest in each channel instead of the same senders'.
    newest: Option<usize>,
    /// Text of each example; the app's own limit when left out.
    example_tokens: Option<usize>,
    /// Most mails per channel a note is written from.
    #[serde(default = "forty")]
    examples: usize,
    /// In place of the app's guide.
    guide: Option<String>,
    /// Longest text of a mail; the app's own limit when left out.
    text_tokens: Option<usize>,
}

const fn one() -> usize {
    1
}

const fn forty() -> usize {
    40
}

#[derive(Deserialize)]
struct Filed {
    channel: String,
    mail: Mail,
}

#[derive(Deserialize)]
struct Named {
    name: String,
    description: String,
    #[serde(default)]
    learned: String,
}

#[derive(Deserialize)]
struct Mail {
    id: String,
    from_name: String,
    from_email: String,
    subject: String,
    text: String,
    mailing_list: bool,
}

#[derive(Serialize, Default)]
struct Outcome {
    /// Mail id to channel; mail without a usable answer is missing.
    answers: BTreeMap<String, String>,
    answer: Option<String>,
    calls: Vec<Call>,
}

#[derive(Serialize)]
struct Call {
    mails: usize,
    seconds: f64,
    input: u64,
    cached: u64,
    output: u64,
    error: Option<String>,
}

fn engine(run: &Run) -> RoderEngine {
    RoderEngine::new(AiConfig {
        enabled: true,
        timeout_secs: 900,
        roder_path: run.roder.clone(),
        ..AiConfig::default()
    })
}

fn call(run: &Run, prompt: &str, mails: usize) -> (Call, Option<String>) {
    let start = Instant::now();
    let done = engine(run).run_measured(
        prompt,
        Some(&run.model),
        Some(&run.reasoning),
        &CancelToken::new(),
    );
    measured(done, start, mails)
}

fn measured(
    (outcome, usage): (RawOutcome, Usage),
    start: Instant,
    mails: usize,
) -> (Call, Option<String>) {
    let (answer, error) = match outcome {
        RawOutcome::Answer(text) => (Some(text), None),
        RawOutcome::Failed(why) => (None, Some(why)),
        RawOutcome::Cancelled => (None, Some("cancelled".into())),
    };
    let call = Call {
        mails,
        seconds: start.elapsed().as_secs_f64(),
        input: usage.input_tokens,
        cached: usage.cached_input_tokens,
        output: usage.output_tokens,
        error,
    };
    (call, answer)
}

fn brief(m: &Mail) -> MailBrief {
    MailBrief {
        from: format!("{} <{}>", m.from_name, m.from_email),
        subject: m.subject.clone(),
        text: mail_text(&m.text),
        bulk: m.mailing_list,
    }
}

type Sorted = (Call, Vec<(String, String)>);

fn sort(run: &Run, mail: &[Mail]) -> Result<Sorted, &'static str> {
    let mut channels: Vec<ChannelBrief> = run
        .channels
        .iter()
        .map(|c| ChannelBrief {
            name: c.name.clone(),
            description: c.description.clone(),
            learned: c.learned.clone(),
            examples: vec![],
        })
        .collect();
    let briefs: Vec<MailBrief> = mail.iter().map(brief).collect();
    let mut filed = Vec::new();
    for f in &run.filed {
        let channel = run.channels.iter().position(|c| c.name == f.channel);
        filed.push((
            ChannelId(channel.ok_or("mail filed in an unknown channel")? as i64),
            brief(&f.mail),
        ));
    }
    let chosen = match run.newest {
        Some(most) => {
            let mut count = BTreeMap::new();
            (0..filed.len())
                .filter(|ix| {
                    let n = count.entry(filed[*ix].0.0).or_insert(0);
                    *n += 1;
                    *n <= most
                })
                .collect()
        }
        None => choose_examples(&filed, &briefs),
    };
    for ix in chosen {
        let (channel, mail) = &filed[ix];
        channels[channel.0 as usize].examples.push(mail.clone());
    }
    let limit = run.text_tokens.unwrap_or(TEXT_MAX_TOKENS);
    let engine = engine(run);
    let start = Instant::now();
    // As the app does it; `guide` and the limits are for text models.
    let decided = engine.sort_measured(&channels, &briefs, &run.model, &CancelToken::new());
    let (call, text) = match decided {
        Some(done) => measured(done, start, mail.len()),
        None => {
            let prompt = build_channel_sort(
                &channels,
                &briefs,
                run.guide.as_deref(),
                limit,
                run.example_tokens,
            );
            call(run, &prompt, mail.len())
        }
    };
    let text = text.unwrap_or_default();
    let json = text
        .find('{')
        .zip(text.rfind('}'))
        .and_then(|(from, to)| text.get(from..=to))
        .unwrap_or("{}");
    let answer: BTreeMap<String, serde_json::Value> =
        serde_json::from_str(json).unwrap_or_default();
    let filed = answer
        .iter()
        .filter_map(|(number, name)| {
            let mail = mail.get(number.trim().parse::<usize>().ok()?.checked_sub(1)?)?;
            let name = normalize_name(name.as_str()?)?;
            let known = run.channels.iter().any(|c| c.name == name);
            known.then(|| (mail.id.clone(), name))
        })
        .collect();
    Ok((call, filed))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let run: Run = serde_json::from_reader(std::io::stdin())?;
    let mut outcome = Outcome::default();
    if run.notes {
        let mut channels = Vec::new();
        for c in &run.channels {
            let filed = run.filed.iter().filter(|f| f.channel == c.name);
            channels.push(ChannelBrief {
                name: c.name.clone(),
                description: c.description.clone(),
                learned: String::new(),
                examples: filed.map(|f| brief(&f.mail)).take(run.examples).collect(),
            });
        }
        let (call, answer) = call(&run, &build(&AiTask::LearnChannels { channels }), 0);
        outcome.calls.push(call);
        outcome.answer = answer;
    } else if let Some(prompt) = &run.ask {
        let (call, answer) = call(&run, prompt, 0);
        outcome.calls.push(call);
        outcome.answer = answer;
    } else {
        let batches: Vec<&[Mail]> = run.mail.chunks(run.batch.max(1)).collect();
        let next = AtomicUsize::new(0);
        let sorted = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..run.at_once.max(1) {
                scope.spawn(|| {
                    while let Some(mail) = batches.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let done = sort(&run, mail);
                        if let Ok(mut sorted) = sorted.lock() {
                            sorted.push(done);
                        }
                    }
                });
            }
        });
        for done in sorted.into_inner()? {
            let (call, filed) = done?;
            outcome.calls.push(call);
            outcome.answers.extend(filed);
        }
    }
    serde_json::to_writer(std::io::stdout(), &outcome)?;
    Ok(())
}

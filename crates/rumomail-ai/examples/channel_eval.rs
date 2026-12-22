//! Sorts a set of mail into channels with the app's prompt and engine, and
//! counts tokens and time, to compare models, prompts and settings.
//!
//! ```text
//! channel_eval < run.json > result.json
//! ```
//!
//! See [`Run`] for the input. It costs money and needs a signed-in Roder.

use rumomail_ai::prompt::build_channel_sort;
use rumomail_ai::{RawOutcome, RoderEngine};
use rumomail_core::CancelToken;
use rumomail_core::channels::{
    ChannelBrief, MailBrief, TEXT_MAX_TOKENS, mail_text, normalize_name,
};
use rumomail_core::config::AiConfig;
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
    /// Mails per request.
    #[serde(default = "one")]
    batch: usize,
    /// Requests at the same time.
    #[serde(default = "one")]
    at_once: usize,
    /// In place of the app's guide.
    guide: Option<String>,
    /// Longest text of a mail; the app's own limit when left out.
    text_tokens: Option<usize>,
}

const fn one() -> usize {
    1
}

#[derive(Deserialize)]
struct Named {
    name: String,
    description: String,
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

fn call(run: &Run, prompt: &str, mails: usize) -> (Call, Option<String>) {
    let engine = RoderEngine::new(AiConfig {
        enabled: true,
        timeout_secs: 900,
        ..AiConfig::default()
    });
    let start = Instant::now();
    let (outcome, usage) = engine.run_measured(
        prompt,
        Some(&run.model),
        Some(&run.reasoning),
        &CancelToken::new(),
    );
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

fn sort(run: &Run, mail: &[Mail]) -> (Call, Vec<(String, String)>) {
    let channels: Vec<ChannelBrief> = run
        .channels
        .iter()
        .map(|c| ChannelBrief {
            name: c.name.clone(),
            description: c.description.clone(),
            examples: vec![],
        })
        .collect();
    let briefs: Vec<MailBrief> = mail
        .iter()
        .map(|m| MailBrief {
            from: format!("{} <{}>", m.from_name, m.from_email),
            subject: m.subject.clone(),
            text: mail_text(&m.text),
            bulk: m.mailing_list,
        })
        .collect();
    let limit = run.text_tokens.unwrap_or(TEXT_MAX_TOKENS);
    let prompt = build_channel_sort(&channels, &briefs, run.guide.as_deref(), limit);
    let (call, text) = call(run, &prompt, mail.len());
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
    (call, filed)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let run: Run = serde_json::from_reader(std::io::stdin())?;
    let mut outcome = Outcome::default();
    if let Some(prompt) = &run.ask {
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
        for (call, filed) in sorted.into_inner()? {
            outcome.calls.push(call);
            outcome.answers.extend(filed);
        }
    }
    serde_json::to_writer(std::io::stdout(), &outcome)?;
    Ok(())
}

//! Summarizes a set of threads with the app's prompt and engine, and counts
//! tokens and time, to compare models, prompts and settings.
//!
//! ```text
//! summary_eval < run.json > result.json
//! ```
//!
//! It costs money and needs a signed-in ChatGPT or Claude Code.

use rumomail_ai::prompt::{build, build_summary};
use rumomail_ai::{RawOutcome, RoderEngine};
use rumomail_core::CancelToken;
use rumomail_core::ai::{AiMessage, AiTask, AiThread, tidy_summary};
use rumomail_core::config::AiConfig;
use rumomail_core::model::Address;
use rumomail_core::time::Timestamp;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

#[derive(Deserialize)]
struct Run {
    /// `None`: what the app would ask.
    model: Option<String>,
    reasoning: Option<String>,
    /// In place of the app's guide.
    guide: Option<String>,
    me: Address,
    /// "Now", in Unix milliseconds.
    now: i64,
    at_once: usize,
    threads: Vec<Thread>,
}

#[derive(Deserialize)]
struct Thread {
    id: String,
    subject: String,
    messages: Vec<Message>,
}

#[derive(Deserialize)]
struct Message {
    from_name: String,
    from_email: String,
    to: Vec<String>,
    days_ago: f64,
    text: String,
    attachments: Vec<String>,
}

#[derive(Serialize)]
struct Outcome {
    id: String,
    /// As the model wrote it, and as the app shows it.
    raw: String,
    text: String,
    seconds: f64,
    input: u64,
    cached: u64,
    output: u64,
    error: Option<String>,
}

fn summarize(run: &Run, thread: &Thread) -> Outcome {
    let messages = thread.messages.iter().map(|m| AiMessage {
        from: Address::new(m.from_name.clone(), m.from_email.clone()),
        to: m.to.iter().map(|to| Address::new("", to.clone())).collect(),
        cc: Vec::new(),
        date: Timestamp::from_millis(run.now - (m.days_ago * 86_400_000.) as i64),
        text: m.text.clone(),
        attachment_names: m.attachments.clone(),
    });
    let it = AiThread {
        subject: thread.subject.clone(),
        messages: messages.collect(),
        people: Vec::new(),
    };
    let prompt = match &run.guide {
        Some(guide) => build_summary(&it, &run.me, guide),
        None => build(&AiTask::Summarize {
            thread: it,
            me: run.me.clone(),
        }),
    };
    let engine = RoderEngine::new(AiConfig {
        enabled: true,
        timeout_secs: 120,
        ..AiConfig::default()
    });
    let start = Instant::now();
    let (outcome, usage) = engine.run_measured(
        &prompt,
        run.model.as_deref(),
        run.reasoning.as_deref(),
        &CancelToken::new(),
    );
    let (raw, error) = match outcome {
        RawOutcome::Answer(text) => (text, None),
        RawOutcome::Failed(why) => (String::new(), Some(why)),
        RawOutcome::Cancelled => (String::new(), Some("cancelled".into())),
    };
    Outcome {
        id: thread.id.clone(),
        text: tidy_summary(&raw),
        raw,
        seconds: start.elapsed().as_secs_f64(),
        input: usage.input_tokens,
        cached: usage.cached_input_tokens,
        output: usage.output_tokens,
        error,
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let run: Run = serde_json::from_reader(std::io::stdin())?;
    let next = AtomicUsize::new(0);
    let done = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..run.at_once.max(1) {
            scope.spawn(|| {
                while let Some(thread) = run.threads.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let outcome = summarize(&run, thread);
                    if let Ok(mut done) = done.lock() {
                        done.push(outcome);
                    }
                }
            });
        }
    });
    serde_json::to_writer(std::io::stdout(), &done.into_inner()?)?;
    Ok(())
}

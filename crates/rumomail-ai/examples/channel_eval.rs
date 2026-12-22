//! Sorts a set of mail into channels the way the app does (same prompt, same
//! engine), to score a model or a prompt against labels made by hand.
//!
//! ```text
//! channel_eval <model> <reasoning> <batch size> < set.json > answers.json
//! ```
//!
//! `set.json` is `{"channels": [{name, description}], "mail": [{id, from_name,
//! from_email, subject, text, mailing_list}]}`; the answers map a mail's id to
//! a channel. It costs money and needs a signed-in Roder.

use rumomail_ai::RoderEngine;
use rumomail_core::ai::{AiEngine, AiOutput, AiRequest, AiTask};
use rumomail_core::channels::{ChannelBrief, MailBrief, mail_text, normalize_name};
use rumomail_core::config::AiConfig;
use serde::Deserialize;
use std::collections::BTreeMap;

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// How many batches are asked about at once.
const AT_ONCE: usize = 4;

#[derive(Deserialize)]
struct Set {
    channels: Vec<Named>,
    mail: Vec<Mail>,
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

fn sort(
    set: &Set,
    mail: &[Mail],
    model: &str,
    reasoning: &str,
) -> Result<Vec<(String, String)>, Failure> {
    let mut request = AiRequest::new(AiTask::FileInChannels {
        channels: set
            .channels
            .iter()
            .map(|c| ChannelBrief {
                name: c.name.clone(),
                description: c.description.clone(),
                examples: vec![],
            })
            .collect(),
        mail: mail
            .iter()
            .map(|m| MailBrief {
                from: format!("{} <{}>", m.from_name, m.from_email),
                subject: m.subject.clone(),
                text: mail_text(&m.text),
                bulk: m.mailing_list,
            })
            .collect(),
    });
    request.model = Some(model.to_owned());
    request.reasoning = Some(reasoning.to_owned());
    let engine = RoderEngine::new(AiConfig {
        enabled: true,
        ..AiConfig::default()
    });
    let AiOutput::Text { text } = engine.start(request)?.wait()? else {
        return Err("unexpected answer".into());
    };
    let json = text
        .find('{')
        .zip(text.rfind('}'))
        .and_then(|(from, to)| text.get(from..=to))
        .unwrap_or("{}");
    let answer: BTreeMap<String, serde_json::Value> =
        serde_json::from_str(json).unwrap_or_default();
    Ok(answer
        .iter()
        .filter_map(|(number, name)| {
            let mail = mail.get(number.trim().parse::<usize>().ok()?.checked_sub(1)?)?;
            let name = normalize_name(name.as_str()?)?;
            let known = set.channels.iter().any(|c| c.name == name);
            known.then(|| (mail.id.clone(), name))
        })
        .collect())
}

fn main() -> Result<(), Failure> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [model, reasoning, batch] = args.as_slice() else {
        return Err("usage: channel_eval <model> <reasoning> <batch size> < set.json".into());
    };
    let batch: usize = batch.parse()?;
    let set: Set = serde_json::from_reader(std::io::stdin())?;
    let batches: Vec<&[Mail]> = set.mail.chunks(batch.max(1)).collect();
    let mut answers = BTreeMap::new();
    for group in batches.chunks(AT_ONCE) {
        let sorted: Vec<Result<Vec<(String, String)>, Failure>> = std::thread::scope(|scope| {
            let running: Vec<_> = group
                .iter()
                .map(|mail| scope.spawn(|| sort(&set, mail, model, reasoning)))
                .collect();
            running
                .into_iter()
                .map(|run| run.join().unwrap_or_else(|_| Err("a batch crashed".into())))
                .collect()
        });
        for batch in sorted {
            answers.extend(batch?);
        }
    }
    serde_json::to_writer_pretty(std::io::stdout(), &answers)?;
    Ok(())
}

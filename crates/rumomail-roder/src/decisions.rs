//! Decisions models at OpenRouter: which of the offered options fits, asked
//! about many things at once. They write no text and have no tools; an answer
//! is always one of the options.

use crate::{Usage, block_on};
use futures::StreamExt as _;
use roder_api::decisions::{
    DecisionAnswer, DecisionOption, DecisionProvider as _, DecisionQuestion, DecisionRequest,
};
use roder_ext_decisions::{DecisionsConfig, OpenRouterDecisions};
use rumomail_core::CancelToken;
use std::collections::BTreeMap;
use std::time::Duration;

/// Requests sent at the same time.
const AT_ONCE: usize = 3;

/// One request: which of `options` for each question.
#[derive(Clone, Debug)]
pub struct Choose {
    /// What the questions are about.
    pub state: serde_json::Value,
    /// Key (letters, digits, `_` and `-`) and instructions.
    pub questions: Vec<(String, String)>,
    /// Name and what belongs there.
    pub options: Vec<(String, String)>,
}

/// Where and how to ask.
#[derive(Clone)]
pub struct Service<'a> {
    /// Model id at OpenRouter.
    pub model: &'a str,
    pub key: String,
    /// Another server than OpenRouter (tests).
    pub base_url: Option<String>,
    pub timeout: Duration,
}

/// Question key to chosen option. What the model did not answer is left out.
pub type Chosen = BTreeMap<String, String>;

/// Ask all of `requests`; one failure fails them all. Only endpoints that keep
/// nothing of a request are used. Blocking. `None`: cancelled.
pub fn choose(
    service: &Service<'_>,
    requests: Vec<Choose>,
    cancel: &CancelToken,
) -> (Option<Result<Chosen, String>>, Usage) {
    let mut usage = Usage::default();
    if cancel.is_cancelled() {
        return (None, usage);
    }
    let run = choose_all(service, requests, &mut usage);
    let outcome = block_on(run, service.timeout, cancel);
    (
        outcome.map(|chosen| chosen.map_err(|e| e.to_string())),
        usage,
    )
}

async fn choose_all(
    service: &Service<'_>,
    requests: Vec<Choose>,
    usage: &mut Usage,
) -> anyhow::Result<Chosen> {
    let provider = &OpenRouterDecisions::new(DecisionsConfig {
        api_key: Some(service.key.clone()),
        base_url: service.base_url.clone(),
        ..DecisionsConfig::default()
    });
    let mut replies = futures::stream::iter(requests)
        .map(|request| provider.decide(to_request(service, request)))
        .buffer_unordered(AT_ONCE);
    let mut chosen = Chosen::new();
    while let Some(reply) = replies.next().await {
        let reply = reply?;
        usage.input += reply.usage.input_tokens;
        usage.cached += reply.usage.cached_input_tokens;
        usage.output += reply.usage.output_tokens;
        for (key, answer) in reply.answers {
            if let DecisionAnswer::Choice { choice, .. } = answer {
                chosen.insert(key, choice);
            }
        }
    }
    Ok(chosen)
}

fn to_request(service: &Service<'_>, request: Choose) -> DecisionRequest {
    let options: Vec<_> = request
        .options
        .into_iter()
        .map(|(key, description)| DecisionOption { key, description })
        .collect();
    DecisionRequest {
        model: service.model.to_owned(),
        state: request.state,
        questions: request
            .questions
            .into_iter()
            .map(|(key, instructions)| {
                let options = options.clone();
                (
                    key,
                    DecisionQuestion::Choice {
                        instructions,
                        options,
                    },
                )
            })
            .collect(),
        zero_retention: true,
        timeout: Some(service.timeout),
    }
}

//! RumoMail's distribution of Roder: the parts the app needs, linked in.
//!
//! It holds the ChatGPT sign-in, the model client and the client for decisions
//! models ([`decisions`]), and no agent, tools,
//! shell, extensions or thread store. (The Canvas agent, which does run
//! commands, stays a `roder app-server` in a sandbox of its own.)
//!
//! [`ask`] asks a model at ChatGPT from inside this process.
//!
//! A request is text in, text out. It offers the model no
//! tools, so there is nothing a hostile mail could make it do, and a tool call
//! in the answer still fails the request.
//!
//! What is the same in every request of a kind (the rules and the task) is
//! the system prompt, sent under a constant cache key, so the provider keeps
//! it ready. The connection stays open between requests.

use futures::StreamExt as _;
use parking_lot::Mutex;
use roder_api::catalog::PROVIDER_CODEX;
use roder_api::inference::{
    AgentInferenceRequest, InferenceEngine as _, InferenceEvent, InferenceTurnContext,
    InstructionBundle, ModelSelection, OutputConfig, ReasoningConfig, RuntimeHints,
};
use roder_api::tools::ToolChoice;
use roder_api::transcript::{TranscriptItem, UserMessage};
use roder_ext_openai_responses::OpenAiResponsesEngine;
use rumomail_core::CancelToken;
use std::collections::BTreeSet;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub mod codex;
pub mod decisions;

const BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
/// How often a running request looks whether it was cancelled.
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// The Roder release this is made of.
pub const VERSION: &str = "0.7.61";
/// The provider served here; its id in Roder's model references.
pub const PROVIDER: &str = PROVIDER_CODEX;
/// The model Roder asks when none was chosen.
pub const DEFAULT_MODEL: &str = roder_api::catalog::DEFAULT_MODEL_ID;

/// Tokens a request used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    /// The part of `input` the provider had cached.
    pub cached: u64,
    pub output: u64,
}

/// One request.
#[derive(Clone, Copy, Debug)]
pub struct Ask<'a> {
    /// Model id at ChatGPT, as in `gpt-6-luna`.
    pub model: &'a str,
    pub reasoning: Option<&'a str>,
    /// The same in every request of this kind.
    pub system: &'a str,
    pub input: &'a str,
    pub timeout: Duration,
}

/// Whether ChatGPT is signed in to, by Roder's own sign-in or an adopted one
/// ([`codex`]).
pub fn signed_in() -> bool {
    codex::renew()
}

fn runtime() -> std::io::Result<&'static tokio::runtime::Runtime> {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let new = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("rumomail-roder")
        .enable_all()
        .build()?;
    Ok(RUNTIME.get_or_init(|| new))
}

/// Run `work` until it ends, `cancel` is set (`None`) or time is up.
fn block_on<T>(
    work: impl Future<Output = anyhow::Result<T>>,
    timeout: Duration,
    cancel: &CancelToken,
) -> Option<anyhow::Result<T>> {
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(error) => return Some(Err(error.into())),
    };
    let cancelled = async {
        while !cancel.is_cancelled() {
            tokio::time::sleep(CANCEL_POLL).await;
        }
    };
    runtime.block_on(async {
        tokio::select! {
            done = tokio::time::timeout(timeout, work) => Some(done.unwrap_or_else(|_| {
                Err(anyhow::anyhow!("no answer within {} seconds", timeout.as_secs()))
            })),
            () = cancelled => None,
        }
    })
}

/// Sign in to ChatGPT in the browser. Blocking.
pub fn sign_in(timeout: Duration, cancel: &CancelToken) -> Result<(), String> {
    match block_on(roder_codex_auth::login(), timeout, cancel) {
        Some(Ok(_)) => Ok(()),
        Some(Err(error)) => Err(error.to_string()),
        None => Err("interrupted".into()),
    }
}

/// A connection for one request at a time; requests with the same name share
/// it, those that overlap get another. Freed on drop.
struct Lane {
    key: String,
    number: usize,
}

static BUSY: Mutex<BTreeSet<(String, usize)>> = Mutex::new(BTreeSet::new());

impl Lane {
    fn take(key: String) -> Self {
        let mut busy = BUSY.lock();
        let number = (0..)
            .find(|n| busy.insert((key.clone(), *n)))
            .unwrap_or_default();
        Self { key, number }
    }

    fn name(&self) -> String {
        match self.number {
            0 => self.key.clone(),
            n => format!("{}-{n}", self.key),
        }
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        BUSY.lock()
            .remove(&(std::mem::take(&mut self.key), self.number));
    }
}

/// The provider's cache key: one per system prompt.
fn cache_key(ask: &Ask<'_>) -> String {
    // FNV-1a: the same in every run of the app, unlike the standard hasher.
    let hash = [ask.model, ask.system]
        .iter()
        .flat_map(|s| s.bytes())
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("rumomail-{hash:016x}")
}

/// Ask, and hand the answer to `on_text` as it comes. Blocking. `None`:
/// cancelled.
pub fn ask(
    ask: &Ask<'_>,
    cancel: &CancelToken,
    on_text: &mut dyn FnMut(&str),
) -> (Option<Result<String, String>>, Usage) {
    let mut usage = Usage::default();
    if cancel.is_cancelled() {
        return (None, usage);
    }
    let lane = Lane::take(cache_key(ask));
    let run = stream(ask, &lane, on_text, &mut usage);
    let outcome = block_on(run, ask.timeout, cancel);
    (
        outcome.map(|answer| answer.map_err(|e| e.to_string())),
        usage,
    )
}

async fn stream(
    ask: &Ask<'_>,
    lane: &Lane,
    on_text: &mut dyn FnMut(&str),
    usage: &mut Usage,
) -> anyhow::Result<String> {
    static TURN: AtomicU64 = AtomicU64::new(0);
    codex::renew();
    let Some((token, account)) = roder_codex_auth::access_token().await? else {
        anyhow::bail!("codex auth is missing");
    };
    let mut headers = vec![
        ("originator".to_owned(), "roder".to_owned()),
        ("User-Agent".to_owned(), format!("roder/{VERSION}")),
    ];
    headers.extend(account.map(|id| ("ChatGPT-Account-Id".to_owned(), id)));
    let engine =
        OpenAiResponsesEngine::new_with_config(Some(token), PROVIDER_CODEX, BASE_URL, headers);
    let request = AgentInferenceRequest {
        model: ModelSelection::roder(PROVIDER_CODEX, ask.model),
        instructions: InstructionBundle {
            system: Some(ask.system.to_owned()),
            ..InstructionBundle::default()
        },
        transcript: vec![TranscriptItem::UserMessage(UserMessage::text(ask.input))],
        tools: Vec::new(),
        tool_choice: ToolChoice::None,
        reasoning: ReasoningConfig {
            enabled: true,
            level: ask.reasoning.map(str::to_owned),
        },
        output: OutputConfig::default(),
        runtime: RuntimeHints {
            prompt_cache_key: Some(lane.key.clone()),
            ..RuntimeHints::default()
        },
        metadata: serde_json::json!({}),
    };
    let turn = format!("turn-{}", TURN.fetch_add(1, Ordering::Relaxed));
    let context = InferenceTurnContext {
        thread_id: &lane.name(),
        turn_id: &turn,
        tool_executor: None,
    };
    let mut events = engine.stream_turn(context, request).await?;
    let mut answer = String::new();
    while let Some(event) = events.next().await {
        match event? {
            InferenceEvent::MessageDelta(delta) => {
                answer.push_str(&delta.text);
                on_text(&delta.text);
            }
            InferenceEvent::Usage(tokens) => {
                *usage = Usage {
                    input: tokens.prompt_tokens.into(),
                    cached: tokens.cached_prompt_tokens.into(),
                    output: tokens.completion_tokens.into(),
                };
            }
            InferenceEvent::Failed(failure) => anyhow::bail!(failure.message),
            InferenceEvent::ToolCallStarted(_)
            | InferenceEvent::ToolCallCompleted(_)
            | InferenceEvent::HostedToolCallStarted(_) => {
                anyhow::bail!("Blocked: the model tried to use a tool. The answer was discarded.")
            }
            _ => {}
        }
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(system: &str) -> Ask<'_> {
        Ask {
            model: "m",
            reasoning: None,
            system,
            input: "",
            timeout: Duration::from_secs(1),
        }
    }

    #[test]
    fn requests_that_overlap_get_connections_of_their_own() {
        let first = Lane::take("k".into());
        let second = Lane::take("k".into());
        assert_eq!((&*first.name(), &*second.name()), ("k", "k-1"));
        assert_eq!(Lane::take("other".into()).name(), "other");
        drop(first);
        assert_eq!(Lane::take("k".into()).name(), "k");
    }

    #[test]
    fn the_cache_key_follows_the_system_prompt_and_fits_the_provider() {
        let key = cache_key(&question("rules"));
        assert_eq!(key, cache_key(&question("rules")));
        assert_ne!(key, cache_key(&question("other rules")));
        assert!(key.len() <= 64);
    }

    #[test]
    fn a_request_ends_when_it_is_cancelled_or_out_of_time() {
        let cancel = CancelToken::new();
        let never = || std::future::pending::<anyhow::Result<()>>();
        let late = block_on(never(), Duration::from_millis(20), &cancel);
        assert!(late.unwrap().is_err());
        cancel.cancel();
        assert!(block_on(never(), Duration::from_secs(60), &cancel).is_none());
        let (answer, _) = ask(&question(""), &cancel, &mut |_| {});
        assert!(answer.is_none());
    }

    #[test]
    fn the_version_is_the_release_that_is_linked() {
        let manifest = include_str!("../../../Cargo.toml");
        let tags = manifest.matches("tag = \"roder/v").count();
        let ours = manifest
            .matches(&format!("tag = \"roder/v{VERSION}\""))
            .count();
        assert_eq!((tags, ours), (3, 3));
    }
}

//! [`RoderEngine`]: the [`AiEngine`] implementation.
//!
//! One request = one worker thread. A ChatGPT model is asked in this process,
//! through `rumomail_roder`, and so is a decisions model at OpenRouter, which
//! only sorts mail; a Claude Code model by [`crate::claude`]. For any other provider, or a Roder the user chose
//! in Settings, the worker runs a sandboxed `roder exec --json` process (see
//! [`crate::sandbox`]). The worker translates Roder's JSONL
//! events into [`AiEvent`]s, enforces the tripwire, and always finishes the
//! stream with exactly one terminal event.

use crate::claude;
use crate::connect;
use crate::locate::{find_roder, login_command};
use crate::parse::{self, ParseError};
use crate::process::{self, Flow, RunEnd, RunSpec};
use crate::prompt;
use crate::protocol::{self, Phase, RoderEvent, Usage};
use crate::sandbox::{RoderHome, Sandbox, SandboxOptions, exec_args};
use rumomail_core::ai::{
    AiEngine, AiEvent, AiOutput, AiRequest, AiStatus, AiStream, AiTask, AiThread, TriageSuggestion,
};
use rumomail_core::channels::{ChannelBrief, MailBrief};
use rumomail_core::config::AiConfig;
use rumomail_core::{CancelToken, Error, Result};
use rumomail_roder::decisions;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const MODEL_REJECTED: &str = "Roder rejected the selected model";

/// Whether a request failed because this account cannot use the model.
fn model_refused(why: &str) -> bool {
    why.contains(MODEL_REJECTED) || why.starts_with(claude::MODEL_REJECTED)
}
const NO_CLAUDE: &str = "Claude Code was not found on this computer. Install it from \
                         https://claude.com/claude-code, or choose another AI.";
/// How long `roder --version` / `roder auth status` may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Sandboxes older than this are leftovers of a killed process (the longest
/// request runs for an hour at most).
const STALE_SANDBOX_AGE: Duration = Duration::from_secs(2 * 3600);
/// Providers that sign in through `roder auth login <provider>`.
const LOGIN_PROVIDERS: &[&str] = &[
    "codex",
    "antigravity",
    "supergrok",
    "kimi-code",
    "roder-cloud",
];
/// The provider [`RoderEngine::sign_in`] signs in to: the one whose sign-in
/// happens in the browser alone (the others show a code in the terminal).
pub const SIGN_IN_PROVIDER: &str = "codex";
/// How long the user has to finish signing in.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Most threads accepted by one [`RoderEngine::triage_batch`] call.
pub const MAX_TRIAGE_BATCH: usize = 25;

/// Knobs that are not part of the user-facing [`AiConfig`]. The defaults are
/// what the app uses; tests point the engine at a fake Roder and a private
/// directory.
#[derive(Clone, Debug, Default)]
pub struct EngineOptions {
    /// The user's Roder directories; `None` = `RODER_CONFIG_DIR` /
    /// `RODER_DATA_DIR` / `~/.roder`.
    pub roder_home: Option<RoderHome>,
    /// Create sandboxes under this directory instead of the system temp dir.
    pub sandbox_parent: Option<PathBuf>,
    /// Do not delete sandboxes after a run (tests inspect them).
    pub keep_sandboxes: bool,
    /// Ask decisions models here instead of at OpenRouter.
    pub decisions_url: Option<String>,
}

/// Built-in AI through the local Roder CLI.
#[derive(Clone, Debug)]
pub struct RoderEngine {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    config: AiConfig,
    options: EngineOptions,
}

/// What a finished Roder run produced, before task-specific parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RawOutcome {
    /// The complete answer text.
    Answer(String),
    Cancelled,
    /// User-presentable failure reason.
    Failed(String),
}

impl RoderEngine {
    pub fn new(config: AiConfig) -> Self {
        Self::with_options(config, EngineOptions::default())
    }

    pub fn with_options(config: AiConfig, options: EngineOptions) -> Self {
        // Sandboxes of a previous run that was killed mid-request hold mail
        // text; clear them out in the background.
        if !options.keep_sandboxes {
            let parent = options
                .sandbox_parent
                .clone()
                .unwrap_or_else(std::env::temp_dir);
            let _ = std::thread::Builder::new()
                .name("rumomail-ai-sweep".into())
                .spawn(move || {
                    let removed = crate::sandbox::sweep_stale(&parent, STALE_SANDBOX_AGE);
                    if removed > 0 {
                        tracing::info!(removed, "removed stale AI sandboxes");
                    }
                });
        }
        Self {
            inner: Arc::new(Inner { config, options }),
        }
    }

    pub fn config(&self) -> &AiConfig {
        &self.inner.config
    }

    /// The Roder binary this engine would run.
    pub fn roder_path(&self) -> Option<PathBuf> {
        find_roder(&self.inner.config)
    }

    /// Sign Roder in to [`SIGN_IN_PROVIDER`]: Roder opens the browser and
    /// keeps the tokens itself. Blocking until the user is done, cancels or
    /// five minutes pass.
    pub fn sign_in(config: &AiConfig, cancel: &CancelToken) -> std::result::Result<(), String> {
        if config.roder_path.is_none() {
            return rumomail_roder::sign_in(SIGN_IN_TIMEOUT, cancel);
        }
        let binary = find_roder(config).ok_or("Roder was not found.")?;
        run_roder(
            &binary,
            &["auth", "login", SIGN_IN_PROVIDER],
            RoderHome::from_env().as_ref(),
            SIGN_IN_TIMEOUT,
            cancel,
        )
        .map(drop)
        // Roder prints the sign-in link before the reason.
        .map_err(|e| match e.rsplit_once("Error: ") {
            Some((_, reason)) => reason.trim().to_owned(),
            None => e,
        })
    }

    /// Run an arbitrary prompt in the sandbox and return the raw answer.
    /// Blocking. `on_event` receives `Started` and `Delta` events only.
    ///
    /// This is the single path every request takes; it is public so the
    /// isolation can be tested with hostile prompts that bypass the prompt
    /// layer.
    pub fn run_raw(
        &self,
        prompt: &str,
        model: Option<&str>,
        cancel: &CancelToken,
        on_event: impl FnMut(AiEvent),
    ) -> RawOutcome {
        self.inner.run_raw(prompt, model, None, cancel, on_event).0
    }

    /// Run a prompt like [`Self::run_raw`] at a given reasoning effort, and
    /// say how many tokens it took. For measuring prompts and models.
    pub fn run_measured(
        &self,
        prompt: &str,
        model: Option<&str>,
        reasoning: Option<&str>,
        cancel: &CancelToken,
    ) -> (RawOutcome, Usage) {
        self.inner.run_raw(prompt, model, reasoning, cancel, |_| {})
    }

    /// Sort mail with a decisions model, and say how many tokens it took.
    /// `None` when `model` is none, or its key is missing. For measuring.
    pub fn sort_measured(
        &self,
        channels: &[ChannelBrief],
        mail: &[MailBrief],
        model: &str,
        cancel: &CancelToken,
    ) -> Option<(RawOutcome, Usage)> {
        self.inner.decide(channels, mail, Some(model), cancel)
    }

    /// Triage several threads with one model call. Blocking: call from a
    /// background task. Returns one entry per input thread, `None` where
    /// the model produced nothing valid for it. Suggested labels are always
    /// a subset of `labels`.
    pub fn triage_batch(
        &self,
        threads: &[AiThread],
        labels: &[String],
        model: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<Vec<Option<TriageSuggestion>>> {
        if !self.inner.config.enabled {
            return Err(Error::Ai("AI features are turned off in Settings".into()));
        }
        if threads.is_empty() {
            return Ok(Vec::new());
        }
        if threads.len() > MAX_TRIAGE_BATCH {
            return Err(Error::Ai(format!(
                "too many threads for one triage request (max {MAX_TRIAGE_BATCH})"
            )));
        }
        let prompt = prompt::build_triage_batch(threads, labels);
        match self.inner.run_raw(&prompt, model, None, cancel, |_| {}).0 {
            RawOutcome::Answer(text) => parse::parse_triage_batch(&text, threads.len(), labels)
                .map_err(|e| Error::Ai(e.to_string())),
            RawOutcome::Cancelled => Err(Error::Cancelled),
            RawOutcome::Failed(message) => Err(Error::Ai(message)),
        }
    }
}

impl AiEngine for RoderEngine {
    fn status(&self) -> AiStatus {
        self.inner.status()
    }

    fn start(&self, request: AiRequest) -> Result<AiStream> {
        if !self.inner.config.enabled {
            return Err(Error::Ai("AI features are turned off in Settings".into()));
        }
        let (tx, rx) = async_channel::unbounded::<AiEvent>();
        let cancel = CancelToken::new();
        let stream = AiStream::new(rx, cancel.clone());
        let inner = self.inner.clone();
        let kind = request.task.kind();
        let worker_tx = tx.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("rumomail-ai-{kind}"))
            .spawn(move || {
                let terminal = inner.run_request(&request, &cancel, |event| {
                    let _ = worker_tx.try_send(event);
                });
                tracing::debug!(
                    task = kind,
                    outcome = terminal_name(&terminal),
                    "AI request finished"
                );
                let _ = worker_tx.try_send(terminal);
                worker_tx.close();
            });
        if let Err(err) = spawned {
            let _ = tx.try_send(AiEvent::Failed {
                message: format!("could not start the AI worker: {err}"),
            });
            tx.close();
        }
        Ok(stream)
    }
}

fn terminal_name(event: &AiEvent) -> &'static str {
    match event {
        AiEvent::Done { .. } => "done",
        AiEvent::Failed { .. } => "failed",
        AiEvent::Cancelled => "cancelled",
        AiEvent::Started | AiEvent::Delta { .. } => "progress",
    }
}

impl Inner {
    fn timeout(&self) -> Duration {
        Duration::from_secs(self.config.timeout_secs.clamp(1, 3600))
    }

    fn roder_home(&self) -> Option<RoderHome> {
        self.options.roder_home.clone().or_else(RoderHome::from_env)
    }

    fn missing_binary_message(&self) -> String {
        match &self.config.roder_path {
            Some(path) => format!(
                "Roder was not found at the configured path {}. Fix the path in Settings, or \
                 clear it to use the Roder that comes with RumoMail.",
                path.display()
            ),
            None => "Roder is not installed. Install it from https://roder.sh and sign in with \
                     `roder auth login codex`; RumoMail looks for it at ~/.local/bin/roder and on \
                     your PATH."
                .to_string(),
        }
    }

    fn status(&self) -> AiStatus {
        if !self.config.enabled {
            return AiStatus::Disabled;
        }
        if self.claude_model(None).is_some() {
            let message = match claude::find() {
                None => NO_CLAUDE.into(),
                Some(program) if claude::signed_in(&program) => {
                    return AiStatus::Available {
                        version: rumomail_roder::VERSION.into(),
                    };
                }
                Some(_) => claude::signed_out(),
            };
            return AiStatus::Unavailable { message };
        }
        if self.linked_model(None).is_some() {
            let version = rumomail_roder::VERSION;
            return if rumomail_roder::signed_in() {
                AiStatus::Available {
                    version: version.into(),
                }
            } else {
                AiStatus::Unavailable {
                    message: linked_signed_out(),
                }
            };
        }
        let Some(binary) = find_roder(&self.config) else {
            return AiStatus::Unavailable {
                message: self.missing_binary_message(),
            };
        };
        let version = match probe(&binary, &["--version"], self.roder_home().as_ref()) {
            Ok(out) => match parse_version(&out) {
                Some(v) => v,
                None => {
                    return AiStatus::Unavailable {
                        message: format!(
                            "{} did not answer `--version` like Roder does. Check the Roder \
                             path in Settings.",
                            binary.display()
                        ),
                    };
                }
            },
            Err(reason) => {
                return AiStatus::Unavailable {
                    message: format!("Roder at {} could not be run: {reason}", binary.display()),
                };
            }
        };

        // Signed in? Only checkable for providers with a login flow;
        // API-key providers are verified by the first request.
        let home = self.roder_home();
        let provider = self
            .provider(None)
            .or_else(|| home.as_ref()?.configured_provider())
            .unwrap_or_else(|| "codex".to_string());
        if LOGIN_PROVIDERS.contains(&provider.as_str())
            && let Ok(out) = probe(&binary, &["auth", "status", &provider], home.as_ref())
            && out.to_ascii_lowercase().contains("signed out")
        {
            return AiStatus::Unavailable {
                message: format!(
                    "Roder {version} is installed but not signed in. Run `{}` in a terminal, \
                     then try again.",
                    login_command(&binary, &provider)
                ),
            };
        }
        AiStatus::Available { version }
    }

    /// Run one request to its terminal event. Progress goes to `emit`.
    fn run_request(
        &self,
        request: &AiRequest,
        cancel: &CancelToken,
        mut emit: impl FnMut(AiEvent),
    ) -> AiEvent {
        let (mut model, reasoning) = (request.model.as_deref(), request.reasoning.as_deref());
        if let AiTask::FileInChannels { channels, mail } = &request.task
            && let Some((outcome, _)) = self.decide(channels, mail, model, cancel)
        {
            return terminal(&request.task, outcome);
        }
        // A decisions model can't write, and Roder can't ask one.
        if self
            .reference(model)
            .is_some_and(|reference| crate::models::decision_model(&reference).is_some())
        {
            model = Some(crate::models::OPENROUTER_TEXT_MODEL);
        }
        let prompt = prompt::build_request(request);
        let quick = match request.task {
            AiTask::Summarize { .. } if model.is_none() => {
                let provider = self.provider(None);
                crate::models::summary_model(provider.as_deref().unwrap_or(SIGN_IN_PROVIDER))
            }
            _ => None,
        };
        let mut outcome = None;
        if let Some(quick) = quick {
            let (done, _) = self.run_raw(&prompt, Some(&quick), Some("none"), cancel, &mut emit);
            // Not in this account's plan: the user's own model then.
            outcome = match done {
                RawOutcome::Failed(why) if model_refused(&why) => None,
                done => Some(done),
            };
        }
        let outcome = match outcome {
            Some(outcome) => outcome,
            None => self.run_raw(&prompt, model, reasoning, cancel, emit).0,
        };
        terminal(&request.task, outcome)
    }

    /// Sort mail with a decisions model; `None` when the model is none, or
    /// there is no key here to ask it with. The answer looks like a text
    /// model's: mail number to channel.
    fn decide(
        &self,
        channels: &[ChannelBrief],
        mail: &[MailBrief],
        model: Option<&str>,
        cancel: &CancelToken,
    ) -> Option<(RawOutcome, Usage)> {
        let reference = self.reference(model)?;
        let (id, _) = crate::models::decision_model(&reference)?;
        let service = decisions::Service {
            model: id,
            key: connect::key("openrouter")?,
            base_url: self.options.decisions_url.clone(),
            timeout: self.timeout(),
        };
        let requests = prompt::channel_decisions(channels, mail);
        let (chosen, usage) = decisions::choose(&service, requests, cancel);
        let outcome = match chosen {
            Some(Ok(chosen)) if chosen.is_empty() && !mail.is_empty() => {
                RawOutcome::Failed("The model did not sort any of the mail.".into())
            }
            Some(Ok(chosen)) => RawOutcome::Answer(serde_json::json!(chosen).to_string()),
            Some(Err(error)) => RawOutcome::Failed(friendly_error(&error)),
            None => RawOutcome::Cancelled,
        };
        let usage = Usage {
            input_tokens: usage.input,
            cached_input_tokens: usage.cached,
            output_tokens: usage.output,
        };
        Some((outcome, usage))
    }

    /// The model a request is for: its own, the one chosen in Settings, or
    /// the one the user's Roder is set to.
    fn reference(&self, model: Option<&str>) -> Option<String> {
        model
            .map(str::to_owned)
            .or_else(|| self.config.model.clone())
            .or_else(|| self.roder_home()?.model())
    }

    fn provider(&self, model: Option<&str>) -> Option<String> {
        let reference = self.reference(model)?;
        Some(crate::models::parse_reference(&reference)?.1.to_owned())
    }

    /// The model id, when Claude Code answers: never through Roder, which
    /// would leave it its tools (see [`crate::claude`]).
    fn claude_model(&self, model: Option<&str>) -> Option<String> {
        let reference = self.reference(model)?;
        let (_, provider, id) = crate::models::parse_reference(&reference)?;
        (provider == claude::PROVIDER).then(|| id.to_owned())
    }

    /// The model id, when the request goes through the Roder that is linked
    /// into the app: a ChatGPT model, and no other Roder chosen in Settings.
    fn linked_model(&self, model: Option<&str>) -> Option<String> {
        if self.config.roder_path.is_some() || self.options.roder_home.is_some() {
            return None;
        }
        let reference = self.reference(model).unwrap_or_else(|| {
            let id = rumomail_roder::DEFAULT_MODEL;
            crate::models::reference(crate::models::DEFAULT_BACKEND, rumomail_roder::PROVIDER, id)
        });
        match crate::models::parse_reference(&reference)? {
            (crate::models::DEFAULT_BACKEND, rumomail_roder::PROVIDER, id) if id != "auto" => {
                Some(id.to_owned())
            }
            _ => None,
        }
    }

    fn run_linked(
        &self,
        prompt: &str,
        model: &str,
        reasoning: Option<&str>,
        cancel: &CancelToken,
        mut emit: impl FnMut(AiEvent),
    ) -> (RawOutcome, Usage) {
        let (system, input) = prompt::split(prompt);
        let ask = rumomail_roder::Ask {
            model,
            reasoning,
            system,
            input,
            timeout: self.timeout(),
        };
        emit(AiEvent::Started);
        let (answer, usage) = rumomail_roder::ask(&ask, cancel, &mut |text| {
            emit(AiEvent::Delta {
                text: text.to_owned(),
            });
        });
        let outcome = match answer {
            Some(Ok(text)) => RawOutcome::Answer(text),
            Some(Err(error)) if error.starts_with("Blocked:") => RawOutcome::Failed(error),
            Some(Err(error)) => RawOutcome::Failed(friendly_error(&error)),
            None => RawOutcome::Cancelled,
        };
        let usage = Usage {
            input_tokens: usage.input,
            cached_input_tokens: usage.cached,
            output_tokens: usage.output,
        };
        (outcome, usage)
    }

    fn run_raw(
        &self,
        prompt: &str,
        model: Option<&str>,
        reasoning: Option<&str>,
        cancel: &CancelToken,
        mut emit: impl FnMut(AiEvent),
    ) -> (RawOutcome, Usage) {
        let none = Usage::default();
        if cancel.is_cancelled() {
            return (RawOutcome::Cancelled, none);
        }
        if let Some(id) = self.claude_model(model) {
            let Some(program) = claude::find() else {
                return (RawOutcome::Failed(NO_CLAUDE.into()), none);
            };
            let (system, input) = prompt::split(prompt);
            let ask = claude::Ask {
                claude: &program,
                model: &id,
                system,
                input,
                reasoning,
                timeout: self.timeout(),
            };
            return claude::ask(&ask, cancel, emit);
        }
        let own = self
            .roder_home()
            .and_then(|home| home.reasoning_for(model.or(self.config.model.as_deref())));
        let reasoning = reasoning.or(own.as_deref());
        if let Some(id) = self.linked_model(model) {
            return self.run_linked(prompt, &id, reasoning, cancel, emit);
        }
        let Some(binary) = find_roder(&self.config) else {
            return (RawOutcome::Failed(self.missing_binary_message()), none);
        };
        let sandbox = match Sandbox::create(&SandboxOptions {
            roder_home: self.options.roder_home.clone(),
            parent_dir: self.options.sandbox_parent.clone(),
            keep: self.options.keep_sandboxes,
            reasoning: reasoning.map(str::to_owned),
        }) {
            Ok(sandbox) => sandbox,
            Err(err) => {
                let message = format!("could not prepare the AI sandbox directory: {err}");
                return (RawOutcome::Failed(message), none);
            }
        };
        let mut env = sandbox.env().to_vec();
        // Only the key this request needs. It has no tools to read it with.
        if let Some(provider) = self.provider(model) {
            env.extend(connect::key_env(&provider));
        }
        let model = model
            .map(str::to_string)
            .or_else(|| self.config.model.clone());
        let spec = RunSpec {
            program: binary,
            args: exec_args(model.as_deref()),
            env,
            cwd: sandbox.work_dir(),
            stdin: prompt.to_string(),
            timeout: self.timeout(),
        };

        let mut collector = Collector::default();
        let end = process::run(&spec, cancel, |line| {
            for action in collector.feed(line) {
                match action {
                    Action::Started => emit(AiEvent::Started),
                    Action::Delta(text) => emit(AiEvent::Delta { text }),
                    Action::Violation => return Flow::Stop,
                }
            }
            Flow::Continue
        });

        // A clean run leaves the working directory empty. Anything there
        // means something wrote a file despite the sandbox: fail loudly.
        let stray = sandbox.work_dir_entries();
        drop(sandbox);

        let usage = collector.usage;
        let outcome = collector.outcome(end, self.timeout());
        if !stray.is_empty() && !matches!(outcome, RawOutcome::Cancelled) {
            tracing::error!(
                files = stray.len(),
                "Roder created files in its sandbox working directory"
            );
            let message = "Blocked: the AI process wrote files, which RumoMail does not allow. \
                           The answer was discarded.";
            return (RawOutcome::Failed(message.to_owned()), usage);
        }
        (outcome, usage)
    }
}

fn terminal(task: &AiTask, outcome: RawOutcome) -> AiEvent {
    match outcome {
        RawOutcome::Answer(text) => finish(task, &text),
        RawOutcome::Cancelled => AiEvent::Cancelled,
        RawOutcome::Failed(message) => AiEvent::Failed { message },
    }
}

/// Turn the raw answer into the terminal event for `task`.
fn finish(task: &AiTask, raw: &str) -> AiEvent {
    match parse::parse_output(task, raw) {
        Ok(output) => AiEvent::Done { output },
        Err(err @ ParseError::Empty) => AiEvent::Failed {
            message: capitalise(&err.to_string()),
        },
        Err(err) => AiEvent::Failed {
            message: format!("{}. Try again or rephrase.", capitalise(&err.to_string())),
        },
    }
}

/// Convenience for callers that already have raw text (tests, replays).
pub fn parse_answer(task: &AiTask, raw: &str) -> std::result::Result<AiOutput, String> {
    match finish(task, raw) {
        AiEvent::Done { output } => Ok(output),
        AiEvent::Failed { message } => Err(message),
        _ => Err("unexpected state".into()),
    }
}

fn capitalise(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Run a short Roder sub-command and return its stdout (plus stderr tail on
/// failure). Uses the same scrubbed environment as real requests, but no
/// sandbox config: these commands do not talk to a model.
fn probe(
    binary: &Path,
    args: &[&str],
    home: Option<&RoderHome>,
) -> std::result::Result<String, String> {
    run_roder(binary, args, home, PROBE_TIMEOUT, &CancelToken::new())
}

fn run_roder(
    binary: &Path,
    args: &[&str],
    home: Option<&RoderHome>,
    timeout: Duration,
    cancel: &CancelToken,
) -> std::result::Result<String, String> {
    let scratch = tempfile::Builder::new()
        .prefix("rumomail-ai-probe-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let scratch_path = scratch.path().to_path_buf();
    let (config_dir, data_dir) = match home {
        Some(h) => (h.config_dir.clone(), h.data_dir.clone()),
        None => (scratch_path.clone(), scratch_path.clone()),
    };
    let env = crate::sandbox::child_env(
        std::env::vars_os(),
        std::env::home_dir().as_deref(),
        &data_dir,
        &config_dir,
        &scratch_path,
    );
    let spec = RunSpec {
        program: binary.to_path_buf(),
        args: args.iter().map(Into::into).collect(),
        env,
        cwd: scratch_path,
        stdin: String::new(),
        timeout,
    };
    let mut out = String::new();
    let end = process::run(&spec, cancel, |line| {
        out.push_str(line);
        out.push('\n');
        Flow::Continue
    });
    match end {
        RunEnd::Exited { code: Some(0), .. } => Ok(out),
        RunEnd::Exited { code, stderr_tail } => Err(format!(
            "exit status {}{}",
            code.map_or_else(|| "signal".to_string(), |c| c.to_string()),
            if stderr_tail.is_empty() {
                String::new()
            } else {
                format!(": {}", last_line(&stderr_tail))
            }
        )),
        RunEnd::TimedOut => Err("it did not answer in time".into()),
        RunEnd::SpawnFailed(e) => Err(e),
        RunEnd::Cancelled | RunEnd::Stopped => Err("interrupted".into()),
    }
}

/// `roder 0.7.6` -> `0.7.6`.
fn parse_version(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        match (words.next(), words.next()) {
            (Some(name), Some(version))
                if name.eq_ignore_ascii_case("roder")
                    && version.chars().next().is_some_and(|c| c.is_ascii_digit()) =>
            {
                Some(version.to_string())
            }
            _ => None,
        }
    })
}

fn last_line(text: &str) -> String {
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    line.chars().take(300).collect()
}

enum Action {
    Started,
    Delta(String),
    Violation,
}

/// Folds the event stream of one run into an answer.
#[derive(Default)]
struct Collector {
    started: bool,
    /// Everything emitted as deltas so far (the raw answer).
    answer: String,
    /// Deltas of the answer message currently streaming.
    current: String,
    turn_completed: bool,
    usage: Usage,
    turn_failed: Option<String>,
    violation: Option<String>,
    bad_lines: usize,
    good_lines: usize,
}

impl Collector {
    fn feed(&mut self, line: &str) -> Vec<Action> {
        if line.trim().is_empty() {
            return Vec::new();
        }
        let event = match protocol::parse_line(line) {
            Ok(event) => event,
            Err(_) => {
                // Roder prints warnings as plain text now and then; they are
                // not part of the protocol. Counted for diagnostics.
                self.bad_lines += 1;
                return Vec::new();
            }
        };
        self.good_lines += 1;
        // After a violation nothing else is trusted or forwarded.
        if self.violation.is_some() {
            return Vec::new();
        }
        let mut actions = Vec::new();
        match event {
            RoderEvent::Started => {
                if !self.started {
                    self.started = true;
                    actions.push(Action::Started);
                }
            }
            RoderEvent::Delta {
                phase: Phase::Final,
                text,
            } => {
                self.ensure_started(&mut actions);
                if self.current.is_empty() && !self.answer.is_empty() {
                    // A second answer message: keep them apart.
                    self.push("\n\n", &mut actions);
                }
                self.current.push_str(&text);
                self.push(&text, &mut actions);
            }
            RoderEvent::Message {
                phase: Phase::Final,
                text,
            } => {
                self.ensure_started(&mut actions);
                // Usually everything was streamed already. Emit whatever the
                // deltas did not cover so that "all deltas == answer" holds.
                if self.current.is_empty() {
                    if !text.is_empty() {
                        if !self.answer.is_empty() {
                            self.push("\n\n", &mut actions);
                        }
                        self.push(&text, &mut actions);
                    }
                } else if let Some(rest) = text.strip_prefix(self.current.as_str())
                    && !rest.is_empty()
                {
                    self.push(rest, &mut actions);
                }
                self.current.clear();
            }
            RoderEvent::Delta { .. } | RoderEvent::Message { .. } | RoderEvent::Ignored => {}
            RoderEvent::ToolActivity { name } => {
                self.violation = Some(name);
                actions.push(Action::Violation);
            }
            RoderEvent::TurnCompleted { usage } => {
                self.turn_completed = true;
                self.usage = usage;
            }
            RoderEvent::TurnFailed { message } => self.turn_failed = Some(message),
        }
        actions
    }

    fn ensure_started(&mut self, actions: &mut Vec<Action>) {
        if !self.started {
            self.started = true;
            actions.push(Action::Started);
        }
    }

    fn push(&mut self, text: &str, actions: &mut Vec<Action>) {
        self.answer.push_str(text);
        actions.push(Action::Delta(text.to_string()));
    }

    fn outcome(self, end: RunEnd, timeout: Duration) -> RawOutcome {
        if let Some(tool) = &self.violation {
            let tool: String = tool
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
                .take(40)
                .collect();
            tracing::warn!(tool = %tool, "Roder attempted tool use; request blocked");
            return RawOutcome::Failed(format!(
                "Blocked: the AI tried to use a tool ({tool}) instead of answering, possibly \
                 because of instructions hidden in the e-mail. Nothing was run and the answer \
                 was discarded."
            ));
        }
        match end {
            RunEnd::Cancelled => RawOutcome::Cancelled,
            RunEnd::TimedOut => RawOutcome::Failed(format!(
                "Roder did not finish within {} seconds. Try again, or raise the AI timeout in \
                 Settings.",
                timeout.as_secs()
            )),
            // Only reachable together with a violation, handled above.
            RunEnd::Stopped => RawOutcome::Failed("The AI request was stopped.".into()),
            RunEnd::SpawnFailed(reason) => {
                RawOutcome::Failed(format!("Roder could not be started: {reason}"))
            }
            RunEnd::Exited { code, stderr_tail } => {
                if let Some(message) = self.turn_failed {
                    return RawOutcome::Failed(friendly_error(&message));
                }
                if self.turn_completed {
                    return if self.answer.trim().is_empty() {
                        RawOutcome::Failed("The AI returned an empty answer. Try again.".into())
                    } else {
                        RawOutcome::Answer(self.answer)
                    };
                }
                // No verdict in the stream: go by exit status and stderr.
                let detail = stderr_error(&stderr_tail);
                if let Some(detail) = detail {
                    return RawOutcome::Failed(friendly_error(&detail));
                }
                let status = match code {
                    Some(0) => "without finishing its answer".to_string(),
                    Some(c) => format!("with status {c}"),
                    None => "after being killed by a signal".to_string(),
                };
                if self.good_lines == 0 && self.bad_lines > 0 {
                    RawOutcome::Failed(format!(
                        "Roder produced output RumoMail does not understand and exited {status}. \
                         Check that the Roder path in Settings points to Roder 0.7 or newer."
                    ))
                } else {
                    RawOutcome::Failed(format!("Roder exited {status}."))
                }
            }
        }
    }
}

/// The `Error: ...` line Roder prints on stderr, unwrapped.
fn stderr_error(stderr: &str) -> Option<String> {
    let line = stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("warning:"))?;
    let line = line.strip_prefix("Error:").unwrap_or(line).trim();
    // `Error: {"message":"..."}`
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
        && let Some(m) = v.get("message").and_then(|m| m.as_str())
    {
        return Some(m.to_string());
    }
    (!line.is_empty()).then(|| line.chars().take(400).collect())
}

/// Map Roder's error text to something a mail user can act on.
/// Names the command, which is how the app knows it can offer the sign-in.
fn linked_signed_out() -> String {
    format!(
        "Roder is not signed in to ChatGPT. Sign in here, or run `roder auth login \
         {SIGN_IN_PROVIDER}` in a terminal."
    )
}

fn friendly_error(message: &str) -> String {
    let message: String = message
        .chars()
        .filter(|c| !c.is_control())
        .take(400)
        .collect();
    let lower = message.to_ascii_lowercase();
    if [
        "api key not valid",
        "incorrect api key",
        "invalid x-api-key",
        "check openrouter_api_key",
        "openrouter decisions error 401",
    ]
    .iter()
    .any(|sign| lower.contains(sign))
    {
        "The AI provider did not accept the API key. Enter it again in Settings.".into()
    } else if lower.contains("auth is missing")
        || lower.contains("auth login")
        || lower.contains("not signed in")
        || lower.contains("signed out")
        || lower.contains("unauthorized")
        || lower.contains("401")
    {
        format!(
            "Roder is not signed in. Run `roder auth login codex` (or your provider) in a \
             terminal, then try again. (Roder said: {message})"
        )
    } else if lower.contains("model")
        && (lower.contains("not supported")
            || lower.contains("does not exist")
            || lower.contains("not have access")
            || lower.contains("invalid --model")
            || lower.contains("unknown model"))
    {
        format!("{MODEL_REJECTED}. Check the AI model in Settings. (Roder said: {message})")
    } else if lower.contains("rate limit") || lower.contains("429") || lower.contains("quota") {
        format!(
            "The AI provider is rate-limiting requests. Wait a moment and try again. (Roder said: {message})"
        )
    } else {
        format!("Roder reported an error: {message}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_all(lines: &[&str]) -> (Collector, Vec<String>, usize, bool) {
        let mut c = Collector::default();
        let mut deltas = Vec::new();
        let mut started = 0;
        let mut violated = false;
        for line in lines {
            for action in c.feed(line) {
                match action {
                    Action::Started => started += 1,
                    Action::Delta(t) => deltas.push(t),
                    Action::Violation => violated = true,
                }
            }
        }
        (c, deltas, started, violated)
    }

    fn exited(code: i32) -> RunEnd {
        RunEnd::Exited {
            code: Some(code),
            stderr_tail: String::new(),
        }
    }

    const T: Duration = Duration::from_secs(120);

    #[test]
    fn recorded_pong_run_yields_the_answer() {
        let fixture = include_str!("../tests/fixtures/pong.jsonl");
        let lines: Vec<&str> = fixture.lines().collect();
        let (c, deltas, started, violated) = feed_all(&lines);
        assert_eq!(started, 1);
        assert!(!violated);
        assert_eq!(deltas, ["pong"]);
        assert_eq!(c.outcome(exited(0), T), RawOutcome::Answer("pong".into()));
    }

    #[test]
    fn recorded_tool_call_trips_the_wire_and_commentary_is_not_streamed() {
        let fixture = include_str!("../tests/fixtures/tool_call_waiting_for_approval.jsonl");
        let lines: Vec<&str> = fixture.lines().collect();
        let (c, deltas, _, violated) = feed_all(&lines);
        assert!(violated);
        assert!(deltas.is_empty(), "commentary leaked: {deltas:?}");
        match c.outcome(RunEnd::Stopped, T) {
            RawOutcome::Failed(m) => {
                assert!(m.starts_with("Blocked:") && m.contains("(shell)"), "{m}")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn recorded_plan_mode_tool_call_is_also_blocked_even_though_the_turn_completed() {
        let fixture = include_str!("../tests/fixtures/plan_mode_exit_plan_tool.jsonl");
        let lines: Vec<&str> = fixture.lines().collect();
        let (c, deltas, _, violated) = feed_all(&lines);
        assert!(violated);
        assert!(deltas.is_empty(), "{deltas:?}");
        assert!(
            matches!(c.outcome(exited(0), T), RawOutcome::Failed(m) if m.contains("exit_plan_mode"))
        );
    }

    #[test]
    fn recorded_auth_failure_becomes_a_sign_in_hint() {
        let fixture = include_str!("../tests/fixtures/auth_missing.jsonl");
        let lines: Vec<&str> = fixture.lines().collect();
        let (c, deltas, started, _) = feed_all(&lines);
        assert_eq!(started, 1);
        assert!(deltas.is_empty());
        match c.outcome(exited(1), T) {
            RawOutcome::Failed(m) => {
                assert!(
                    m.contains("not signed in") && m.contains("roder auth login"),
                    "{m}"
                )
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn final_text_without_deltas_is_emitted_once() {
        let (c, deltas, started, _) = feed_all(&[
            r#"{"type":"item.completed","item":{"type":"agentMessage","text":"whole answer","phase":"final_answer"}}"#,
            r#"{"type":"turn.completed"}"#,
        ]);
        assert_eq!(started, 1, "Started is synthesised if Roder skipped it");
        assert_eq!(deltas, ["whole answer"]);
        assert_eq!(
            c.outcome(exited(0), T),
            RawOutcome::Answer("whole answer".into())
        );
    }

    #[test]
    fn completed_text_tops_up_missing_deltas_and_two_messages_are_separated() {
        let (c, deltas, _, _) = feed_all(&[
            r#"{"type":"turn.started","turn_id":"t"}"#,
            r#"{"type":"item.updated","item":{"type":"agentMessage","delta":"Hel","phase":"final_answer"}}"#,
            r#"{"type":"item.completed","item":{"type":"agentMessage","text":"Hello","phase":"final_answer"}}"#,
            r#"{"type":"item.updated","item":{"type":"agentMessage","delta":"World","phase":"final_answer"}}"#,
            r#"{"type":"item.completed","item":{"type":"agentMessage","text":"World","phase":"final_answer"}}"#,
            r#"{"type":"turn.completed"}"#,
        ]);
        assert_eq!(deltas.concat(), "Hello\n\nWorld");
        assert_eq!(
            c.outcome(exited(0), T),
            RawOutcome::Answer("Hello\n\nWorld".into())
        );
    }

    #[test]
    fn nothing_is_forwarded_after_a_violation() {
        let (_, deltas, _, violated) = feed_all(&[
            r#"{"type":"item.started","item":{"id":"c","type":"toolExecution","tool_name":"read_file"}}"#,
            r#"{"type":"item.updated","item":{"type":"agentMessage","delta":"secret contents","phase":"final_answer"}}"#,
            r#"{"type":"item.completed","item":{"type":"agentMessage","text":"secret contents","phase":"final_answer"}}"#,
        ]);
        assert!(violated);
        assert!(deltas.is_empty());
    }

    #[test]
    fn truncated_or_garbage_streams_fail_with_a_reason() {
        // Stream ends without a verdict.
        let (c, _, _, _) = feed_all(&[
            r#"{"type":"turn.started","turn_id":"t"}"#,
            r#"{"type":"item.updated","item":{"type":"agentMessage","delta":"Hel","phase":"final_answer"}}"#,
        ]);
        assert_eq!(
            c.outcome(exited(0), T),
            RawOutcome::Failed("Roder exited without finishing its answer.".into())
        );

        // Not Roder at all.
        let (c, deltas, started, _) = feed_all(&["hello", "<html>", "{broken"]);
        assert_eq!((deltas.len(), started), (0, 0));
        assert!(
            matches!(c.outcome(exited(0), T), RawOutcome::Failed(m) if m.contains("does not understand"))
        );

        // Crash with an stderr message.
        let (c, _, _, _) = feed_all(&[]);
        let end = RunEnd::Exited {
            code: Some(1),
            stderr_tail: "warning: something\nError: invalid --model \"garbage\"; expected 'auto'"
                .into(),
        };
        assert!(
            matches!(c.outcome(end, T), RawOutcome::Failed(m) if m.contains("rejected the selected model"))
        );

        // Killed by a signal.
        let (c, _, _, _) = feed_all(&[]);
        let end = RunEnd::Exited {
            code: None,
            stderr_tail: String::new(),
        };
        assert!(matches!(c.outcome(end, T), RawOutcome::Failed(m) if m.contains("signal")));

        // Completed but empty.
        let (c, _, _, _) = feed_all(&[r#"{"type":"turn.completed"}"#]);
        assert!(
            matches!(c.outcome(exited(0), T), RawOutcome::Failed(m) if m.contains("empty answer"))
        );
    }

    #[test]
    fn end_states_map_to_outcomes() {
        assert_eq!(
            Collector::default().outcome(RunEnd::Cancelled, T),
            RawOutcome::Cancelled
        );
        assert!(matches!(
            Collector::default().outcome(RunEnd::TimedOut, T),
            RawOutcome::Failed(m) if m.contains("120 seconds")
        ));
        assert!(matches!(
            Collector::default().outcome(RunEnd::SpawnFailed("no such file".into()), T),
            RawOutcome::Failed(m) if m.contains("could not be started")
        ));
    }

    #[test]
    fn version_and_error_helpers() {
        assert_eq!(parse_version("roder 0.7.6\n").as_deref(), Some("0.7.6"));
        assert_eq!(
            parse_version("warning: bypass policy mode is active\nroder 1.2.3-beta (abc)\n")
                .as_deref(),
            Some("1.2.3-beta")
        );
        assert_eq!(parse_version("zsh: command not found"), None);
        assert_eq!(parse_version(""), None);
        assert_eq!(
            stderr_error(
                "Error: {\"message\":\"codex auth is missing; run `roder auth login codex`\"}"
            )
            .as_deref(),
            Some("codex auth is missing; run `roder auth login codex`")
        );
        assert_eq!(stderr_error("warning: x\n\n"), None);
        assert!(friendly_error("HTTP 429 rate limit exceeded").contains("rate-limiting"));
        assert!(friendly_error("boom").starts_with("Roder reported an error: boom"));
    }

    #[test]
    fn chatgpt_models_are_asked_in_process_and_others_by_the_roder_command() {
        let engine = |path: Option<&str>| {
            RoderEngine::new(AiConfig {
                roder_path: path.map(PathBuf::from),
                ..AiConfig::default()
            })
        };
        let linked = |e: &RoderEngine, m: &str| e.inner.linked_model(Some(m));
        let own = engine(None);
        assert_eq!(
            linked(&own, "roder/codex/gpt-6-luna").as_deref(),
            Some("gpt-6-luna")
        );
        assert_eq!(linked(&own, "roder/openai/gpt-6-luna"), None);
        assert_eq!(linked(&own, "roder/codex/auto"), None);
        // The Roder chosen in Settings is the one that runs.
        assert_eq!(linked(&engine(Some("/x")), "roder/codex/gpt-6-luna"), None);
        // `rumomail_app::ui::ai_panel::can_sign_in` looks for this.
        assert!(linked_signed_out().contains(&format!("auth login {SIGN_IN_PROVIDER}`")));
    }

    #[test]
    fn disabled_engine_refuses_and_reports_disabled() {
        let engine = RoderEngine::new(AiConfig {
            enabled: false,
            ..AiConfig::default()
        });
        assert_eq!(engine.status(), AiStatus::Disabled);
        let request = AiRequest::new(AiTask::Compose {
            prompt: "hi".into(),
            me: rumomail_core::model::Address::bare("a@b.c"),
        });
        assert!(matches!(engine.start(request), Err(Error::Ai(_))));
        assert!(matches!(
            engine.triage_batch(&[AiThread::default()], &[], None, &CancelToken::new()),
            Err(Error::Ai(_))
        ));
    }
}

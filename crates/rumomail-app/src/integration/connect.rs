//! Connecting an AI account: what the "connect your AI" screens call. The
//! real one looks at this computer and keeps keys in the Keychain; the demo
//! and tests get [`Scripted`], which runs, reads and stores nothing.

use gpui::{App, Global};
use rumomail_ai::connect::{self, Assistant, ClaudeCode, Found, KeyProvider};
use rumomail_core::CancelToken;
use rumomail_core::config::AiConfig;
use rumomail_core::mcp::SecretStore;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Everything here blocks: call it on the background executor.
pub trait Connect: Send + Sync {
    fn find(&self) -> Found;
    /// Sign in through the browser.
    fn sign_in(&self, which: Assistant, cancel: &CancelToken) -> Result<(), String>;
    /// The assistant's first sentence: proof that it answers.
    fn greet(
        &self,
        which: Assistant,
        config: &AiConfig,
        cancel: &CancelToken,
    ) -> Result<String, String>;
    /// Try a key and keep it if it works.
    fn add_key(
        &self,
        provider: &'static KeyProvider,
        key: &str,
        config: &AiConfig,
        cancel: &CancelToken,
    ) -> Result<String, String>;
}

struct Handle(Arc<dyn Connect>);

impl Global for Handle {}

pub fn install(connect: Arc<dyn Connect>, cx: &mut App) {
    cx.set_global(Handle(connect));
}

/// The installed one; [`Scripted`] when there is none.
pub fn get(cx: &App) -> Arc<dyn Connect> {
    match cx.try_global::<Handle>() {
        Some(handle) => handle.0.clone(),
        None => Arc::new(Scripted::default()),
    }
}

/// The accounts of this computer.
pub struct Native {
    pub secrets: Arc<dyn SecretStore>,
}

impl Connect for Native {
    fn find(&self) -> Found {
        connect::find()
    }

    fn sign_in(&self, which: Assistant, cancel: &CancelToken) -> Result<(), String> {
        match which {
            Assistant::ChatGpt => rumomail_ai::RoderEngine::sign_in(&AiConfig::default(), cancel),
            Assistant::Claude => match rumomail_ai::claude::find() {
                Some(program) => rumomail_ai::claude::sign_in(&program, cancel),
                None => Err("Claude Code was not found.".into()),
            },
            Assistant::SuperGrok | Assistant::Key(_) => Ok(()),
        }
    }

    fn greet(
        &self,
        which: Assistant,
        config: &AiConfig,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        connect::greet(which, config, cancel)
    }

    fn add_key(
        &self,
        provider: &'static KeyProvider,
        key: &str,
        config: &AiConfig,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        connect::add_key(provider, key, config, self.secrets.as_ref(), cancel)
    }
}

/// Plays the part without an account.
pub struct Scripted {
    pub found: Found,
    /// How long each step takes.
    pub delay: Duration,
    /// What every step fails with.
    pub error: Option<String>,
}

impl Default for Scripted {
    fn default() -> Self {
        Self {
            found: Found {
                chatgpt: false,
                codex: true,
                codex_signed_in: false,
                claude: Some(ClaudeCode {
                    program: "claude".into(),
                    signed_in: true,
                }),
                supergrok: false,
            },
            delay: Duration::ZERO,
            error: None,
        }
    }
}

impl Scripted {
    /// For `--demo`: takes about as long as the real thing.
    pub fn demo() -> Self {
        Self {
            delay: Duration::from_millis(1100),
            ..Self::default()
        }
    }

    fn step(&self, cancel: &CancelToken) -> Result<(), String> {
        let end = Instant::now() + self.delay;
        while Instant::now() < end {
            if cancel.is_cancelled() {
                return Err("Cancelled.".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.error.clone().map_or(Ok(()), Err)
    }
}

impl Connect for Scripted {
    fn find(&self) -> Found {
        std::thread::sleep(self.delay / 2);
        self.found.clone()
    }

    fn sign_in(&self, _: Assistant, cancel: &CancelToken) -> Result<(), String> {
        self.step(cancel)
    }

    fn greet(&self, _: Assistant, _: &AiConfig, cancel: &CancelToken) -> Result<String, String> {
        self.step(cancel)?;
        Ok("Hello! I am ready to help you get through your mail.".into())
    }

    fn add_key(
        &self,
        provider: &'static KeyProvider,
        _: &str,
        config: &AiConfig,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        self.greet(Assistant::Key(provider), config, cancel)
    }
}

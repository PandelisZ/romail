//! The AI accounts RumoMail can use: which are on this computer already, and
//! the API keys of the others.
//!
//! A key is kept by the caller's secret store (the Keychain) and held here
//! while the app runs. Roder gets it in the environment of the one process
//! that needs it; Roder's own `providers/configure` would write it to a plain
//! text file.

use crate::engine::{RawOutcome, RoderEngine};
use crate::sandbox::RoderHome;
use crate::{claude, locate, models};
use parking_lot::RwLock;
use rumomail_core::config::AiConfig;
use rumomail_core::mcp::SecretStore;
use rumomail_core::{CancelToken, Result};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

/// A provider reached with an API key.
#[derive(Debug, PartialEq, Eq)]
pub struct KeyProvider {
    /// Its id at Roder.
    pub id: &'static str,
    pub name: &'static str,
    /// The variable Roder reads the key from.
    env: &'static str,
    /// The model that answers.
    model: &'static str,
    /// Where keys are made.
    pub url: &'static str,
    /// How its keys look.
    pub hint: &'static str,
}

pub static KEY_PROVIDERS: [KeyProvider; 5] = [
    KeyProvider {
        id: "openai",
        name: "OpenAI",
        env: "OPENAI_API_KEY",
        model: "gpt-6.3-astra",
        url: "https://platform.openai.com/api-keys",
        hint: "sk-…",
    },
    KeyProvider {
        id: "anthropic",
        name: "Anthropic",
        env: "ANTHROPIC_API_KEY",
        model: "claude-sonnet-5-6",
        url: "https://platform.claude.com/settings/keys",
        hint: "sk-ant-…",
    },
    KeyProvider {
        id: "gemini",
        name: "Google Gemini",
        env: "GEMINI_API_KEY",
        model: "gemini-3.8-flash",
        url: "https://aistudio.google.com/apikey",
        hint: "AIza…",
    },
    KeyProvider {
        id: "openrouter",
        name: "OpenRouter",
        env: "OPENROUTER_API_KEY",
        model: "openai/gpt-6.3-astra",
        url: "https://openrouter.ai/settings/keys",
        hint: "sk-or-…",
    },
    KeyProvider {
        id: "xai",
        name: "xAI",
        env: "XAI_API_KEY",
        model: "grok-4.7",
        url: "https://console.x.ai",
        hint: "xai-…",
    },
];

impl KeyProvider {
    pub fn get(id: &str) -> Option<&'static KeyProvider> {
        KEY_PROVIDERS.iter().find(|p| p.id == id)
    }

    /// Whose key this is, by its first letters. `sk-` alone is OpenAI's.
    pub fn of_key(key: &str) -> Option<&'static KeyProvider> {
        let id = [
            ("sk-ant-", "anthropic"),
            ("sk-or-", "openrouter"),
            ("sk-", "openai"),
            ("AIza", "gemini"),
            ("xai-", "xai"),
        ]
        .into_iter()
        .find(|(start, _)| key.trim().starts_with(start))?
        .1;
        Self::get(id)
    }

    fn secret(&self) -> String {
        format!("ai-key-{}", self.id)
    }
}

/// The AI the user chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Assistant {
    ChatGpt,
    Claude,
    SuperGrok,
    Key(&'static KeyProvider),
}

impl Assistant {
    pub fn name(self) -> &'static str {
        match self {
            Assistant::ChatGpt => "ChatGPT",
            Assistant::Claude => "Claude",
            Assistant::SuperGrok => "SuperGrok",
            Assistant::Key(provider) => provider.name,
        }
    }

    /// Who receives the mail it is given.
    pub fn company(self) -> &'static str {
        match self {
            Assistant::ChatGpt => "OpenAI",
            Assistant::Claude => "Anthropic",
            Assistant::SuperGrok => "xAI",
            Assistant::Key(provider) if provider.id == "gemini" => "Google",
            Assistant::Key(provider) => provider.name,
        }
    }

    /// The provider's id at Roder.
    pub fn provider(self) -> &'static str {
        match self {
            Assistant::ChatGpt => rumomail_roder::PROVIDER,
            Assistant::Claude => claude::PROVIDER,
            Assistant::SuperGrok => "supergrok",
            Assistant::Key(provider) => provider.id,
        }
    }

    /// The reference of the model that answers, for [`AiConfig::model`].
    pub fn model(self) -> String {
        let id = match self {
            Assistant::ChatGpt => rumomail_roder::DEFAULT_MODEL,
            Assistant::Claude => "claude-sonnet-5-6",
            Assistant::SuperGrok => "grok-4.7",
            Assistant::Key(provider) => provider.model,
        };
        models::reference(models::DEFAULT_BACKEND, self.provider(), id)
    }

    /// The model that sorts mail into channels.
    pub fn sorter(self) -> String {
        models::sorter_for(self.provider())
    }
}

/// What is on this computer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// RumoMail (or the user's Roder) is signed in to ChatGPT.
    pub chatgpt: bool,
    /// Codex is installed: the user has a ChatGPT plan, most likely.
    pub codex: bool,
    /// Codex is signed in to ChatGPT, which is then ready here too.
    pub codex_signed_in: bool,
    pub claude: Option<ClaudeCode>,
    pub supergrok: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeCode {
    pub program: PathBuf,
    pub signed_in: bool,
}

/// Look for the AI accounts of this computer. Blocking (Claude Code is asked
/// whether it is signed in). Nothing is changed, and no account is used
/// before the user chose it.
pub fn find() -> Found {
    let path = std::env::var_os("PATH");
    let home = std::env::home_dir();
    Found {
        chatgpt: rumomail_roder::signed_in(),
        codex: locate::find_program("codex", path.as_deref(), home.as_deref()).is_some(),
        codex_signed_in: rumomail_roder::codex::available(),
        claude: claude::find().map(|program| ClaudeCode {
            signed_in: claude::signed_in(&program),
            program,
        }),
        supergrok: RoderHome::from_env()
            .is_some_and(|home| models::signed_in_providers(&home).contains(&"supergrok".into())),
    }
}

static KEYS: RwLock<BTreeMap<&'static str, String>> = RwLock::new(BTreeMap::new());

/// The variable with the key of `provider`, for the process that needs it.
pub(crate) fn key_env(provider: &str) -> Option<(OsString, OsString)> {
    let provider = KeyProvider::get(provider)?;
    let key = KEYS.read().get(provider.id)?.clone();
    Some((provider.env.into(), key.into()))
}

/// The key of `provider` that was added here, or the environment's.
pub(crate) fn key(provider: &str) -> Option<String> {
    let provider = KeyProvider::get(provider)?;
    let added = KEYS.read().get(provider.id).cloned();
    added.or_else(|| {
        std::env::var(provider.env)
            .ok()
            .filter(|key| !key.is_empty())
    })
}

/// Read the key `config`'s model needs, if it needs one and it was not read
/// yet. Other keys are left alone: each read may ask the user.
pub fn load_key(config: &AiConfig, secrets: &dyn SecretStore) -> Result<()> {
    let provider = config
        .model
        .as_deref()
        .and_then(models::parse_reference)
        .and_then(|(_, provider, _)| KeyProvider::get(provider));
    if let Some(provider) = provider
        && !KEYS.read().contains_key(provider.id)
        && let Some(key) = secrets.get(&provider.secret())?
    {
        KEYS.write().insert(provider.id, key);
    }
    Ok(())
}

/// Try `key` with one short request and keep it if it works. Blocking.
/// Returns what the model said.
pub fn add_key(
    provider: &'static KeyProvider,
    key: &str,
    config: &AiConfig,
    secrets: &dyn SecretStore,
    cancel: &CancelToken,
) -> std::result::Result<String, String> {
    let key = key.trim();
    if key.is_empty() || key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("That does not look like an API key.".into());
    }
    let before = KEYS.write().insert(provider.id, key.to_owned());
    let result = greet(Assistant::Key(provider), config, cancel).and_then(|hello| {
        secrets
            .set(&provider.secret(), key)
            .map_err(|e| format!("The key works, but could not be saved: {e}"))?;
        Ok(hello)
    });
    if result.is_err() {
        let mut keys = KEYS.write();
        match before {
            Some(before) => keys.insert(provider.id, before),
            None => keys.remove(provider.id),
        };
    }
    result
}

/// No mail in it.
const GREETING: &str = "Someone just connected you to RumoMail, a desktop e-mail app, as their \
                        writing assistant. Say hello and that you are ready to help with their \
                        mail. One friendly sentence of at most 14 words. No emoji, no quotation \
                        marks, no dashes.";

/// Ask `assistant` for a first sentence: proof that it works. Blocking.
pub fn greet(
    assistant: Assistant,
    config: &AiConfig,
    cancel: &CancelToken,
) -> std::result::Result<String, String> {
    if assistant == Assistant::ChatGpt {
        rumomail_roder::codex::adopt();
    }
    let engine = RoderEngine::new(AiConfig {
        enabled: true,
        timeout_secs: 45,
        ..config.clone()
    });
    match engine.run_raw(GREETING, Some(&assistant.model()), cancel, |_| {}) {
        RawOutcome::Answer(text) => Ok(one_line(&text)),
        RawOutcome::Cancelled => Err("Cancelled.".into()),
        RawOutcome::Failed(message) => Err(message),
    }
}

fn one_line(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(140) {
        Some((at, _)) => format!("{}…", text[..at].trim_end()),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::mcp::MemorySecretStore;

    #[test]
    fn a_key_says_whose_it_is() {
        for (key, id) in [
            ("sk-proj-abc", "openai"),
            (" sk-ant-api03-abc", "anthropic"),
            ("sk-or-v1-abc", "openrouter"),
            ("AIzaSyabc", "gemini"),
            ("xai-abc", "xai"),
        ] {
            assert_eq!(KeyProvider::of_key(key).map(|p| p.id), Some(id));
        }
        assert_eq!(KeyProvider::of_key("hello"), None);
    }

    #[test]
    fn every_choice_names_a_model_of_its_own_provider() {
        let all = [Assistant::ChatGpt, Assistant::Claude, Assistant::SuperGrok]
            .into_iter()
            .chain(KEY_PROVIDERS.iter().map(Assistant::Key));
        for assistant in all {
            for reference in [assistant.model(), assistant.sorter()] {
                let (_, provider, _) = models::parse_reference(&reference).unwrap();
                assert_eq!(provider, assistant.provider(), "{reference}");
            }
            let (_, company) = models::sorter_name(Some(&assistant.sorter()));
            assert_eq!(company, assistant.company());
        }
    }

    #[test]
    fn only_the_chosen_providers_key_is_read() {
        let secrets = MemorySecretStore::new();
        secrets.set("ai-key-gemini", "g").unwrap();
        secrets.set("ai-key-xai", "x").unwrap();
        let config = AiConfig {
            model: Some("roder/gemini/gemini-3.8-flash".into()),
            ..AiConfig::default()
        };
        load_key(&config, &secrets).unwrap();
        assert_eq!(
            key_env("gemini"),
            Some(("GEMINI_API_KEY".into(), "g".into()))
        );
        assert_eq!(key_env("xai"), None);
        assert_eq!(key_env("codex"), None);
    }

    #[test]
    fn a_key_with_spaces_is_refused_before_anything_is_sent() {
        let secrets = MemorySecretStore::new();
        let provider = KeyProvider::get("openrouter").unwrap();
        let cancel = CancelToken::new();
        for key in ["", "  ", "two words"] {
            assert!(add_key(provider, key, &AiConfig::default(), &secrets, &cancel).is_err());
        }
        assert_eq!(secrets.get("ai-key-openrouter").unwrap(), None);
        assert_eq!(key_env("openrouter"), None);
    }

    #[test]
    fn a_greeting_is_one_short_line() {
        assert_eq!(one_line(" Hello,\n there. "), "Hello, there.");
        assert_eq!(one_line(&"é".repeat(300)).chars().count(), 141);
    }
}

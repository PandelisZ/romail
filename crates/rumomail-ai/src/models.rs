//! The models Roder offers, for Settings > Assistant's model picker.
//!
//! Sources, best first (see `RODER.md`, section 6):
//!
//! 1. **The app-server.** `roder app-server --listen stdio://` answers
//!    `providers/list` with every provider it knows (display name, whether
//!    it is signed in, a sort order) and its models (display name, context
//!    window, reasoning efforts), plus the active provider and model.
//!    `model/list` is asked as well, as a fallback with less detail. The
//!    process runs in the same throw-away [`Sandbox`] as a request (private
//!    config, empty working directory, scrubbed environment), gets both
//!    requests on stdin and is killed as soon as both are answered or the
//!    deadline passes.
//! 2. **`models-cache.json`** in Roder's data directory: the provider
//!    catalogues Roder fetched (OpenRouter, OpenCode, xAI: hundreds of
//!    models), used to fill gaps and when the app-server cannot be asked.
//! 3. **Sign-in files**: the *names* of the files in `auth/`
//!    (`codex.json` → `codex`). Their contents are never opened.
//!
//! A model reference is `<backend>/<provider>/<model id>`; the model id may
//! itself contain `/` (`roder/openrouter/~google/gemini-helium-latest`).

use crate::process::{self, Flow, RunEnd, RunSpec};
use crate::sandbox::{RoderHome, Sandbox, SandboxOptions};
use rumomail_core::CancelToken;
use rumomail_core::config::AppConfig;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long the app-server may take to answer both requests.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// Providers that are not for people (Roder's deterministic test model).
const HIDDEN_PROVIDERS: &[&str] = &["mock"];

/// The backend of a model reference when none is known.
pub const DEFAULT_BACKEND: &str = "roder";

/// One provider.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Provider {
    /// `codex`, `openrouter`, `claude-code`, …
    pub id: String,
    /// "Codex", "OpenRouter" (as Roder writes it), when known.
    pub name: Option<String>,
    /// `Some(true)` signed in (or needs no sign-in), `Some(false)` not
    /// signed in, `None` unknown.
    pub signed_in: Option<bool>,
    /// Roder's own ordering (lower first), when known.
    pub sort_order: Option<i64>,
}

/// One model of one provider.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Model {
    pub provider: String,
    /// The provider's model id (may contain `/`).
    pub id: String,
    /// "GPT-6.3 Astra", when known.
    pub name: Option<String>,
    /// Context window in tokens, when known.
    pub context_window: Option<u64>,
    /// Reasoning efforts it accepts (`none`, `low`, …), when known.
    pub reasoning: Vec<String>,
}

impl Model {
    /// The model reference passed to `roder exec --model`.
    pub fn reference(&self) -> String {
        reference(DEFAULT_BACKEND, &self.provider, &self.id)
    }

    /// Whether it accepts a reasoning effort other than `none`.
    pub fn reasons(&self) -> bool {
        self.reasoning.iter().any(|effort| effort != "none")
    }
}

/// `roder/codex/gpt-6.3-astra` from its parts.
pub fn reference(backend: &str, provider: &str, id: &str) -> String {
    format!("{backend}/{provider}/{id}")
}

/// Split a model reference into backend, provider and model id. The model
/// id is everything after the second `/` (it may contain more).
pub fn parse_reference(reference: &str) -> Option<(&str, &str, &str)> {
    let (backend, rest) = reference.trim().split_once('/')?;
    let (provider, id) = rest.split_once('/')?;
    (!backend.is_empty() && !provider.is_empty() && !id.is_empty())
        .then_some((backend, provider, id))
}

/// Everything known about the models on offer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
    pub providers: Vec<Provider>,
    /// Grouped by nothing in particular; each provider's models in the
    /// order the source listed them.
    pub models: Vec<Model>,
    /// Roder's active model as a reference, when the app-server said.
    pub default_model: Option<String>,
    /// Whether the app-server answered (the list is then Roder's own).
    pub from_app_server: bool,
}

impl Catalog {
    pub fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.id == id)
    }

    pub fn model(&self, provider: &str, id: &str) -> Option<&Model> {
        self.models
            .iter()
            .find(|m| m.provider == provider && m.id == id)
    }

    /// The model a reference names, if listed.
    pub fn model_for(&self, reference: &str) -> Option<&Model> {
        let (_, provider, id) = parse_reference(reference)?;
        self.model(provider, id)
    }

    fn provider_mut(&mut self, id: &str) -> &mut Provider {
        let at = match self.providers.iter().position(|p| p.id == id) {
            Some(at) => at,
            None => {
                self.providers.push(Provider {
                    id: id.to_owned(),
                    ..Provider::default()
                });
                self.providers.len() - 1
            }
        };
        &mut self.providers[at]
    }

    /// Add what `other` knows and `self` does not: new providers and models
    /// go after the known ones, missing details are filled in, nothing
    /// known is overwritten.
    pub fn merge(&mut self, other: Catalog) {
        for provider in other.providers {
            let mine = self.provider_mut(&provider.id);
            if mine.name.is_none() {
                mine.name = provider.name;
            }
            if mine.signed_in.is_none() {
                mine.signed_in = provider.signed_in;
            }
            if mine.sort_order.is_none() {
                mine.sort_order = provider.sort_order;
            }
        }
        let mut index: HashMap<(String, String), usize> = self
            .models
            .iter()
            .enumerate()
            .map(|(at, m)| ((m.provider.clone(), m.id.clone()), at))
            .collect();
        for model in other.models {
            self.provider_mut(&model.provider);
            match index.get(&(model.provider.clone(), model.id.clone())) {
                Some(&at) => {
                    let mine = &mut self.models[at];
                    if mine.name.is_none() {
                        mine.name = model.name;
                    }
                    if mine.context_window.is_none() {
                        mine.context_window = model.context_window;
                    }
                    if mine.reasoning.is_empty() {
                        mine.reasoning = model.reasoning;
                    }
                }
                None => {
                    index.insert(
                        (model.provider.clone(), model.id.clone()),
                        self.models.len(),
                    );
                    self.models.push(model);
                }
            }
        }
        if self.default_model.is_none() {
            self.default_model = other.default_model;
        }
        self.from_app_server |= other.from_app_server;
    }

    /// Mark providers with a sign-in file as signed in (only where nothing
    /// better is known).
    pub fn apply_sign_ins(&mut self, providers: &[String]) {
        for id in providers {
            if HIDDEN_PROVIDERS.contains(&id.as_str()) {
                continue;
            }
            let provider = self.provider_mut(id);
            if provider.signed_in.is_none() {
                provider.signed_in = Some(true);
            }
        }
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Reasoning efforts from `["low", …]` or `[{"effort": "low", …}, …]`.
fn efforts(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| match item {
                    Value::String(effort) => Some(effort.clone()),
                    other => text(other, "effort"),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A model in the shape `providers/list` and the cache use:
/// `{ "id", "name", "context_window"?, "supported_reasoning"? }`.
fn catalogue_model(provider: &str, value: &Value) -> Option<Model> {
    let id = text(value, "id")?;
    let mut reasoning = efforts(value.get("supported_reasoning"));
    if reasoning.is_empty()
        && let Some(default) = text(value, "default_reasoning")
    {
        reasoning.push(default);
    }
    Some(Model {
        provider: provider.to_owned(),
        id,
        name: text(value, "name"),
        context_window: value
            .get("context_window")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0),
        reasoning,
    })
}

fn hidden(provider: &str) -> bool {
    provider.is_empty() || HIDDEN_PROVIDERS.contains(&provider)
}

/// Parse the result of `providers/list`.
pub fn parse_providers_list(result: &Value) -> Catalog {
    let mut catalog = Catalog::default();
    if let (Some(provider), Some(model)) = (
        text(result, "active_provider"),
        text(result, "active_model"),
    ) {
        let backend = text(result, "active_backend").unwrap_or_else(|| DEFAULT_BACKEND.into());
        catalog.default_model = Some(reference(&backend, &provider, &model));
    }
    for entry in result
        .get("providers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(id) = text(entry, "id").filter(|id| !hidden(id)) else {
            continue;
        };
        catalog.providers.push(Provider {
            id: id.clone(),
            name: text(entry, "name"),
            signed_in: entry.get("authenticated").and_then(Value::as_bool),
            sort_order: entry.get("sort_order").and_then(Value::as_i64),
        });
        catalog.models.extend(
            entry
                .get("models")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|model| catalogue_model(&id, model)),
        );
    }
    catalog
}

/// Parse the result of `model/list`:
/// `{ "models": [{ "id", "name", "backend", "modelProvider",
/// "reasoningEfforts", "isDefault" }] }`.
pub fn parse_model_list(result: &Value) -> Catalog {
    let mut catalog = Catalog::default();
    for entry in result
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let (Some(provider), Some(id)) = (text(entry, "modelProvider"), text(entry, "id")) else {
            continue;
        };
        if hidden(&provider) {
            continue;
        }
        if entry.get("isDefault").and_then(Value::as_bool) == Some(true) {
            let backend = text(entry, "backend").unwrap_or_else(|| DEFAULT_BACKEND.into());
            catalog.default_model = Some(reference(&backend, &provider, &id));
        }
        catalog.provider_mut(&provider);
        catalog.models.push(Model {
            provider,
            id,
            name: text(entry, "name"),
            context_window: None,
            reasoning: efforts(entry.get("reasoningEfforts")),
        });
    }
    catalog
}

/// Parse `models-cache.json`:
/// `{ "providers": { "<id>": { "fetched_at", "base_url", "models": […] } } }`.
pub fn parse_models_cache(text: &str) -> Option<Catalog> {
    let root: Value = serde_json::from_str(text).ok()?;
    let providers = root.get("providers")?.as_object()?;
    let mut catalog = Catalog::default();
    for (id, entry) in providers {
        if hidden(id) {
            continue;
        }
        catalog.provider_mut(id);
        catalog.models.extend(
            entry
                .get("models")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|model| catalogue_model(id, model)),
        );
    }
    Some(catalog)
}

/// Read `models-cache.json` from Roder's data (then config) directory.
pub fn read_models_cache(home: &RoderHome) -> Option<Catalog> {
    [&home.data_dir, &home.config_dir]
        .into_iter()
        .find_map(|dir| std::fs::read_to_string(dir.join("models-cache.json")).ok())
        .as_deref()
        .and_then(parse_models_cache)
}

/// Providers with a sign-in file (`auth/<provider>.json`), from the file
/// *names* only. Backups (`codex.json.bak`) and logs are not sign-ins.
pub fn signed_in_providers(home: &RoderHome) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(home.data_dir.join("auth")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            let stem = name.strip_suffix(".json")?;
            (!stem.is_empty() && !stem.contains('.') && !stem.starts_with('.'))
                .then(|| stem.to_owned())
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Options for [`list_from_app_server`].
#[derive(Clone, Debug)]
pub struct ListOptions {
    /// The user's Roder directories; `None` = resolve from the environment.
    pub roder_home: Option<RoderHome>,
    /// Create the sandbox under this directory (tests).
    pub sandbox_parent: Option<PathBuf>,
    pub timeout: Duration,
}

impl Default for ListOptions {
    fn default() -> Self {
        Self {
            roder_home: None,
            sandbox_parent: None,
            timeout: LIST_TIMEOUT,
        }
    }
}

/// What the app-server is sent: `initialize`, then both listings. Stdin is
/// closed afterwards; the server answers what it read and exits.
fn requests() -> String {
    [(1, "initialize"), (2, "providers/list"), (3, "model/list")]
        .into_iter()
        .map(|(id, method)| {
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": {}})
                .to_string()
                + "\n"
        })
        .collect()
}

/// Ask `roder app-server` for its providers and models. Blocking (at most
/// `options.timeout`); the child is always killed and reaped and the
/// sandbox deleted.
pub fn list_from_app_server(roder: &Path, options: &ListOptions) -> Result<Catalog, String> {
    let sandbox = Sandbox::create(&SandboxOptions {
        roder_home: options.roder_home.clone(),
        parent_dir: options.sandbox_parent.clone(),
        keep: false,
        reasoning: None,
    })
    .map_err(|e| format!("could not prepare a sandbox: {e}"))?;
    let spec = RunSpec {
        program: roder.to_path_buf(),
        args: ["app-server", "--listen", "stdio://"]
            .into_iter()
            .map(Into::into)
            .collect(),
        env: sandbox.env().to_vec(),
        cwd: sandbox.work_dir(),
        stdin: requests(),
        timeout: options.timeout,
    };
    let mut answers: HashMap<u64, Option<Value>> = HashMap::new();
    let end = process::run(&spec, &CancelToken::new(), |line| {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return Flow::Continue;
        };
        if let Some(id) = message.get("id").and_then(Value::as_u64) {
            answers.insert(id, message.get("result").cloned());
        }
        if answers.contains_key(&2) && answers.contains_key(&3) {
            Flow::Stop
        } else {
            Flow::Continue
        }
    });
    let _ = sandbox.close();
    let mut catalog = Catalog::default();
    if let Some(Some(result)) = answers.get(&2) {
        catalog.merge(parse_providers_list(result));
    }
    if let Some(Some(result)) = answers.get(&3) {
        catalog.merge(parse_model_list(result));
    }
    if catalog.default_model.is_none()
        && let Some(Some(result)) = answers.get(&1)
        && let (Some(provider), Some(model)) = (text(result, "provider"), text(result, "model"))
    {
        let backend = text(result, "backend").unwrap_or_else(|| DEFAULT_BACKEND.into());
        catalog.default_model = Some(reference(&backend, &provider, &model));
    }
    if catalog.models.is_empty() {
        return Err(match end {
            RunEnd::TimedOut => "the app-server did not answer in time".into(),
            RunEnd::SpawnFailed(e) => e,
            RunEnd::Exited { code, .. } => format!(
                "the app-server listed no models (exit status {})",
                code.map_or_else(|| "signal".into(), |c| c.to_string())
            ),
            _ => "the app-server listed no models".into(),
        });
    }
    catalog.from_app_server = true;
    Ok(catalog)
}

/// Everything that can be learned without a model call: the app-server's
/// lists (when `roder` is given and answers in time), then the cache, then
/// the sign-in file names. Blocking; call off the UI thread.
pub fn load_catalog(roder: Option<&Path>, home: Option<&RoderHome>) -> Catalog {
    let mut catalog = match roder {
        Some(roder) => {
            let options = ListOptions {
                roder_home: home.cloned(),
                ..ListOptions::default()
            };
            list_from_app_server(roder, &options).unwrap_or_else(|error| {
                tracing::debug!(%error, "Roder's app-server did not list models");
                Catalog::default()
            })
        }
        None => Catalog::default(),
    };
    if let Some(home) = home {
        if let Some(cache) = read_models_cache(home) {
            catalog.merge(cache);
        }
        catalog.apply_sign_ins(&signed_in_providers(home));
    }
    catalog
}

/// The model that sorts mail into channels for someone who uses `provider`:
/// its quick one. A provider without one, or none at all: GPT-6 Luna at ChatGPT.
pub fn sorter_for(provider: &str) -> String {
    match provider {
        "claude-code" | "anthropic" => format!("roder/{provider}/claude-haiku-5-5"),
        "gemini" => "roder/gemini/gemini-3.8-flash".into(),
        "xai" | "supergrok" => format!("roder/{provider}/grok-4.7"),
        "openrouter" => reference(DEFAULT_BACKEND, provider, DECISION_MODELS[0].0),
        "openai" | "opencode" | "opencode-go" => format!("roder/{provider}/gpt-6-luna"),
        _ => "roder/codex/gpt-6-luna".into(),
    }
}

/// The model that sorts mail into channels: the one set for it, else the quick
/// one of the AI in use. That is the model chosen in Settings, else what the
/// user's Roder is set to.
pub fn sorter(config: &AppConfig) -> String {
    if let Some(model) = &config.channels.model {
        return model.clone();
    }
    let chosen = config.ai.model.as_deref().and_then(parse_reference);
    let provider = match chosen {
        Some((_, provider, _)) => Some(provider.to_owned()),
        // The demo and tests know nothing of this computer.
        None if config.demo => None,
        None => RoderHome::from_env().and_then(|home| home.configured_provider()),
    };
    sorter_for(provider.as_deref().unwrap_or(rumomail_roder::PROVIDER))
}

/// Use `model` for the assistant. Sorting follows to the quick model of the
/// new provider, unless the user set a sorter of their own.
pub fn set_model(config: &mut AppConfig, model: Option<String>) {
    let provider = |model: &Option<String>| {
        let (_, provider, _) = parse_reference(model.as_deref()?)?;
        Some(provider.to_owned())
    };
    if let Some(before) = provider(&config.ai.model)
        && provider(&model).as_ref() != Some(&before)
        && config.channels.model == Some(sorter_for(&before))
    {
        config.channels.model = None;
    }
    config.ai.model = model;
}

/// Whether a model answers at the reasoning effort `none` (`None`: Roder's
/// default model). OpenAI refuses it for GPT-6.1 Sol and takes it for Luna and
/// Terra, whatever Roder's catalogue says (asked on 2026-12-25). An OpenAI
/// model not known to take it counts as one that does not: all take `low`.
pub fn can_skip_reasoning(reference: Option<&str>) -> bool {
    match reference.map(parse_reference) {
        Some(Some((_, "codex" | "openai", id))) => id.contains("luna") || id.contains("terra"),
        Some(_) => true,
        None => false,
    }
}

/// The model that writes summaries for someone who uses `provider`, asked
/// without reasoning: as good at it as the provider's best and much quicker.
/// `None`: the user's own model.
pub fn summary_model(provider: &str) -> Option<String> {
    let id = match provider {
        "codex" | "openai" => "gpt-6.1-terra",
        "claude-code" | "anthropic" => "claude-sonnet-5-6",
        _ => return None,
    };
    Some(reference(DEFAULT_BACKEND, provider, id))
}

/// Decisions models at OpenRouter: they choose between options and write
/// nothing. All have endpoints that keep nothing of a request. The first sorts
/// mail for OpenRouter users: the most accurate of 13 (`examples/channel_eval.rs`).
const DECISION_MODELS: [(&str, &str); 3] = [
    ("google/gemini-decision-2", "Gemini Decision 2"),
    ("typesafe/jev-1.16", "Jev 1.16"),
    ("cloudflare/clef-2", "Clef 2"),
];

/// What OpenRouter users' notes on channels are written with.
pub(crate) const OPENROUTER_TEXT_MODEL: &str = "roder/openrouter/openai/gpt-6-luna";

/// The name of the decisions model `reference` is, if it is one.
pub(crate) fn decision_model(reference: &str) -> Option<(&str, &'static str)> {
    let (_, provider, id) = parse_reference(reference)?;
    let (_, name) = DECISION_MODELS.iter().find(|(model, _)| *model == id)?;
    (provider == "openrouter").then_some((id, *name))
}

/// What the sorter is called where the user agrees to it: model and company.
pub fn sorter_name(reference: Option<&str>) -> (&'static str, &'static str) {
    if let Some((_, name)) = reference.and_then(decision_model) {
        return (name, "OpenRouter");
    }
    match reference.and_then(parse_reference) {
        Some((_, "claude-code" | "anthropic", _)) => ("Claude Haiku 5.5", "Anthropic"),
        Some((_, "gemini", _)) => ("Gemini 3.8 Flash", "Google"),
        Some((_, "xai" | "supergrok", _)) => ("Grok 4.7", "xAI"),
        Some((_, "openrouter", _)) => ("GPT-6 Luna", "OpenRouter"),
        _ => ("GPT-6 Luna", "OpenAI"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sorter_is_the_quick_model_of_the_ai_in_use() {
        let mut config = AppConfig {
            demo: true,
            ..AppConfig::default()
        };
        assert_eq!(sorter(&config), "roder/codex/gpt-6-luna");
        // Chosen in Settings, not in "Choose your AI…".
        set_model(
            &mut config,
            Some("roder/claude-code/claude-opus-5-6".into()),
        );
        assert_eq!(sorter(&config), "roder/claude-code/claude-haiku-5-5");
        set_model(
            &mut config,
            Some("roder/anthropic/claude-sonnet-5-6".into()),
        );
        assert_eq!(sorter(&config), "roder/anthropic/claude-haiku-5-5");

        set_model(&mut config, Some("roder/openrouter/any/model".into()));
        let openrouter = sorter(&config);
        assert_eq!(openrouter, "roder/openrouter/google/gemini-decision-2");
        assert_eq!(
            sorter_name(Some(&openrouter)),
            ("Gemini Decision 2", "OpenRouter")
        );

        // RumoMail 0.6.0 wrote the sorter down: it follows all the same.
        config.ai.model = Some("roder/codex/gpt-6.3-astra".into());
        config.channels.model = Some("roder/codex/gpt-6-luna".into());
        set_model(
            &mut config,
            Some("roder/claude-code/claude-sonnet-5-6".into()),
        );
        assert_eq!(sorter(&config), "roder/claude-code/claude-haiku-5-5");

        // One of the user's own stays.
        config.channels.model = Some("roder/openrouter/mine".into());
        set_model(&mut config, None);
        assert_eq!(sorter(&config), "roder/openrouter/mine");
    }

    #[test]
    fn references_keep_slashes_in_the_model_id() {
        assert_eq!(
            parse_reference("roder/openrouter/~google/gemini-helium-latest"),
            Some(("roder", "openrouter", "~google/gemini-helium-latest"))
        );
        assert_eq!(
            parse_reference("roder/codex/gpt-6.3-astra"),
            Some(("roder", "codex", "gpt-6.3-astra"))
        );
        assert_eq!(parse_reference("roder/codex"), None);
        assert_eq!(parse_reference("roder//x"), None);
        assert_eq!(parse_reference("auto"), None);
        let model = Model {
            provider: "openrouter".into(),
            id: "google/gemini-helium".into(),
            ..Model::default()
        };
        assert_eq!(model.reference(), "roder/openrouter/google/gemini-helium");
    }

    #[test]
    fn the_cache_lists_every_provider_and_keeps_ids_with_slashes() {
        let text = r#"{ "providers": {
            "openrouter": { "fetched_at": 1797646625, "base_url": "https://openrouter.ai/api/v1",
              "models": [
                { "id": "~google/gemini-helium-latest", "name": "Google: Gemini Helium Latest",
                  "context_window": 1048576, "default_reasoning": "medium",
                  "supported_reasoning": [ {"effort": "none", "description": "off"},
                                           {"effort": "high", "description": "deep"} ] },
                { "id": "meta/llama", "name": "Meta: Llama", "context_window": null }
              ] },
            "opencode": { "fetched_at": 1, "base_url": "x",
              "models": [ { "id": "big-pickle", "name": "Big Pickle", "context_window": null } ] },
            "mock": { "models": [ { "id": "mock", "name": "Mock" } ] }
        } }"#;
        let catalog = parse_models_cache(text).expect("parses");
        let ids: Vec<&str> = catalog.providers.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains(&"openrouter") && ids.contains(&"opencode"));
        assert!(!ids.contains(&"mock"), "the test provider is hidden");
        let gemini = catalog
            .model_for("roder/openrouter/~google/gemini-helium-latest")
            .expect("found by reference");
        assert_eq!(gemini.name.as_deref(), Some("Google: Gemini Helium Latest"));
        assert_eq!(gemini.context_window, Some(1_048_576));
        assert!(gemini.reasons());
        let llama = catalog.model("openrouter", "meta/llama").unwrap();
        assert_eq!(llama.context_window, None);
        assert!(!llama.reasons());
        assert!(parse_models_cache("not json").is_none());
        assert!(parse_models_cache("{}").is_none());
    }

    fn providers_list() -> Value {
        serde_json::json!({
            "active_backend": "roder", "active_provider": "codex", "active_model": "gpt-6.3-astra",
            "providers": [
                { "id": "codex", "name": "Codex", "auth_type": "o_auth", "authenticated": true,
                  "sort_order": 10, "models": [
                    { "id": "gpt-6.3-astra", "name": "GPT-6.3 Astra", "context_window": 500000,
                      "default_reasoning": "medium",
                      "supported_reasoning": [{"effort": "low"}, {"effort": "high"}] } ] },
                { "id": "openrouter", "name": "OpenRouter", "authenticated": false, "sort_order": 18,
                  "models": [ { "id": "~google/gemini-helium-latest", "name": "Gemini Helium",
                                "context_window": 1048576 } ] },
                { "id": "mock", "name": "Mock", "authenticated": true, "models": [ { "id": "mock" } ] }
            ]
        })
    }

    #[test]
    fn providers_list_names_providers_sign_ins_and_the_default() {
        let catalog = parse_providers_list(&providers_list());
        assert_eq!(
            catalog.default_model.as_deref(),
            Some("roder/codex/gpt-6.3-astra")
        );
        assert_eq!(
            catalog.provider("codex"),
            Some(&Provider {
                id: "codex".into(),
                name: Some("Codex".into()),
                signed_in: Some(true),
                sort_order: Some(10),
            })
        );
        assert_eq!(
            catalog.provider("openrouter").unwrap().signed_in,
            Some(false)
        );
        assert!(catalog.provider("mock").is_none());
        let astra = catalog.model_for("roder/codex/gpt-6.3-astra").unwrap();
        assert_eq!(astra.context_window, Some(500_000));
        assert_eq!(astra.reasoning, ["low", "high"]);
        assert!(
            catalog
                .model_for("roder/openrouter/~google/gemini-helium-latest")
                .is_some()
        );
    }

    #[test]
    fn model_list_is_a_fallback_with_less_detail() {
        let result = serde_json::json!({ "models": [
            { "id": "gpt-6.3-astra", "name": "GPT-6.3 Astra", "backend": "roder",
              "modelProvider": "codex", "reasoningEfforts": ["low", "medium"], "isDefault": true },
            { "id": "mock", "name": "Mock", "backend": "roder", "modelProvider": "mock",
              "reasoningEfforts": ["none"], "isDefault": false },
            { "id": "grok-4.7", "name": "Grok 4.7", "backend": "roder",
              "modelProvider": "supergrok", "reasoningEfforts": [], "isDefault": false }
        ] });
        let catalog = parse_model_list(&result);
        assert_eq!(
            catalog.default_model.as_deref(),
            Some("roder/codex/gpt-6.3-astra")
        );
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[0].reasoning, ["low", "medium"]);
        assert_eq!(catalog.models[1].provider, "supergrok");
    }

    #[test]
    fn merging_fills_gaps_without_overwriting() {
        let mut catalog = parse_providers_list(&providers_list());
        let cache = parse_models_cache(
            r#"{ "providers": {
                "codex": { "models": [ { "id": "gpt-6.3-astra", "name": "Other name",
                                         "context_window": 1 } ] },
                "supergrok": { "models": [ { "id": "grok-4.7", "name": "Grok 4.7",
                                             "context_window": 500000 } ] } } }"#,
        )
        .unwrap();
        catalog.merge(cache);
        let astra = catalog.model_for("roder/codex/gpt-6.3-astra").unwrap();
        assert_eq!(astra.name.as_deref(), Some("GPT-6.3 Astra"));
        assert_eq!(astra.context_window, Some(500_000));
        assert_eq!(
            catalog
                .models
                .iter()
                .filter(|m| m.id == "gpt-6.3-astra")
                .count(),
            1,
            "no duplicates"
        );
        assert!(catalog.model("supergrok", "grok-4.7").is_some());
        assert_eq!(catalog.provider("supergrok").unwrap().signed_in, None);
        catalog.apply_sign_ins(&["supergrok".into(), "openrouter".into(), "kimi".into()]);
        assert_eq!(catalog.provider("supergrok").unwrap().signed_in, Some(true));
        assert_eq!(
            catalog.provider("openrouter").unwrap().signed_in,
            Some(false),
            "the app-server's answer wins"
        );
        assert_eq!(catalog.provider("kimi").unwrap().signed_in, Some(true));
    }

    #[test]
    fn sign_ins_come_from_file_names_only() {
        let dir = tempfile::tempdir().unwrap();
        let auth = dir.path().join("auth");
        std::fs::create_dir(&auth).unwrap();
        for name in [
            "codex.json",
            "codex.json.bak",
            "codex.audit.jsonl",
            "supergrok.json",
            "kimi-code-device-id",
            ".hidden.json",
        ] {
            // Unreadable contents: only names are looked at.
            std::fs::write(auth.join(name), [0xff, 0xfe]).unwrap();
        }
        let home = RoderHome::at(dir.path());
        assert_eq!(signed_in_providers(&home), ["codex", "supergrok"]);
        assert!(signed_in_providers(&RoderHome::at(dir.path().join("none"))).is_empty());
    }
}

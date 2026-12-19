//! What Settings > Assistant knows about Roder (audit A21): the provider it
//! is signed in with and the models it offers, read off the UI thread.
//!
//! * the provider and the default model come from the user's Roder
//!   configuration (`provider = …`, `model = …`), read only;
//! * whether that provider is signed in comes from `roder auth status
//!   <provider>`, whose account id is dropped (it never reaches the UI or a
//!   log);
//! * the model list is the default model plus the model references the
//!   configuration names (`[models]`, `[model_profiles]`), with the one in
//!   Romail's config kept even when Roder does not list it; free text stays
//!   the fallback for anything else.
//!
//! Under `--demo` and in tests nothing is run: [`RoderInfo::demo`].

use romail_core::config::AiConfig;
use std::io::Read as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// What the Assistant page shows about Roder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoderInfo {
    /// The configured provider (`codex`, `claude`, …).
    pub provider: Option<String>,
    /// `Some(true)` signed in, `Some(false)` signed out, `None` unknown.
    pub signed_in: Option<bool>,
    /// Roder's own default model reference.
    pub default_model: Option<String>,
    /// Model references to offer, in order, without duplicates.
    pub models: Vec<String>,
}

impl RoderInfo {
    /// Fixed values for `--demo` (nothing is run).
    pub fn demo() -> Self {
        Self {
            provider: Some("codex".into()),
            signed_in: Some(true),
            default_model: Some("roder/codex/gpt-6.3-astra".into()),
            models: vec![
                "roder/codex/gpt-6.3-astra".into(),
                "roder/claude/claude-opus-5-5".into(),
            ],
        }
    }

    /// "Signed in with Codex", "Codex: signed out", "" when unknown.
    pub fn sign_in_text(&self) -> String {
        let Some(provider) = &self.provider else {
            return String::new();
        };
        let name = provider_name(provider);
        match self.signed_in {
            Some(true) => format!("Signed in with {name}"),
            Some(false) => format!("{name}: signed out (run `roder auth login {provider}`)"),
            None => format!("Uses {name}"),
        }
    }
}

/// A provider id as people write it.
pub fn provider_name(id: &str) -> String {
    match id {
        "codex" => "Codex".into(),
        "claude" | "claude-code" | "anthropic" => "Claude".into(),
        "openai" => "OpenAI".into(),
        "gemini" => "Gemini".into(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    }
}

/// Parse `roder auth status [provider]` output (`codex: signed in (<id>)`,
/// `codex: signed out`). The account id in parentheses is dropped.
pub fn parse_auth_status(output: &str, provider: &str) -> Option<bool> {
    output.lines().find_map(|line| {
        let (name, state) = line.split_once(':')?;
        if !name.trim().eq_ignore_ascii_case(provider) {
            return None;
        }
        let state = state.trim().to_ascii_lowercase();
        if state.starts_with("signed in") {
            Some(true)
        } else if state.starts_with("signed out") || state.starts_with("not signed") {
            Some(false)
        } else {
            None
        }
    })
}

fn unquote(value: &str) -> Option<String> {
    let value = value.trim();
    let inner = value
        .strip_prefix('"')
        .and_then(|v| v.split_once('"'))
        .map(|(v, _)| v)?;
    (!inner.is_empty()).then(|| inner.to_owned())
}

/// The provider, default model and model references named in a Roder
/// `config.toml` (a small line reader: top-level `provider`/`model`, and
/// keys or sub-tables of `[models]` and `[model_profiles]` that read as a
/// model reference `<backend>/<provider>/<model>`, or a `model = "…"`
/// inside them). Nothing else of the file is looked at.
pub fn parse_config(text: &str) -> (Option<String>, Option<String>, Vec<String>) {
    let (mut provider, mut default_model) = (None, None);
    let mut models: Vec<String> = Vec::new();
    let mut section = String::new();
    let mut push = |model: String| {
        if model.split('/').count() == 3 && !models.contains(&model) {
            models.push(model);
        }
    };
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = header.trim().trim_matches('[').trim_matches(']').to_owned();
            if let Some(name) = section
                .strip_prefix("models.")
                .or_else(|| section.strip_prefix("model_profiles."))
            {
                push(name.trim_matches('"').to_owned());
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().trim_matches('"');
        match section.as_str() {
            "" if key == "provider" => provider = unquote(value),
            "" if key == "model" => default_model = unquote(value),
            s if s == "models"
                || s == "model_profiles"
                || s.starts_with("models.")
                || s.starts_with("model_profiles.") =>
            {
                if key == "model" {
                    if let Some(model) = unquote(value) {
                        push(model);
                    }
                } else {
                    push(key.to_owned());
                }
            }
            _ => {}
        }
    }
    (provider, default_model, models)
}

/// Run `roder auth status <provider>` with a deadline; `None` when it could
/// not be run or did not answer in time (the child is always reaped).
fn auth_status(roder: &std::path::Path, provider: &str) -> Option<bool> {
    let mut child = Command::new(roder)
        .args(["auth", "status", provider])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    parse_auth_status(&out, provider)
}

/// Read what Roder reports. Blocking: call on the background executor.
pub fn probe(config: &AiConfig) -> RoderInfo {
    let home = romail_ai::RoderHome::from_env();
    let text = home.as_ref().and_then(|h| h.read_user_config());
    let (provider, default_model, mut models) =
        text.as_deref().map(parse_config).unwrap_or_default();
    if let Some(default) = &default_model
        && !models.contains(default)
    {
        models.insert(0, default.clone());
    }
    let signed_in = match (&provider, romail_ai::find_roder(config)) {
        (Some(provider), Some(roder)) => auth_status(&roder, provider),
        _ => None,
    };
    RoderInfo {
        provider,
        signed_in,
        default_model,
        models,
    }
}

/// The model picker's options: Roder's default first, then the listed
/// models, then the configured one if Roder does not list it. Returns the
/// options (values, `None` = Roder's default) and the selected index.
pub fn model_options(info: &RoderInfo, configured: Option<&str>) -> (Vec<Option<String>>, usize) {
    let mut options: Vec<Option<String>> = vec![None];
    options.extend(info.models.iter().cloned().map(Some));
    if let Some(configured) = configured
        && !info.models.iter().any(|m| m == configured)
    {
        options.push(Some(configured.to_owned()));
    }
    let selected = configured
        .and_then(|c| options.iter().position(|o| o.as_deref() == Some(c)))
        .unwrap_or(0);
    (options, selected)
}

/// The label of a model option.
pub fn model_label(option: &Option<String>, info: &RoderInfo) -> String {
    match option {
        None => match &info.default_model {
            Some(model) => format!("Roder's default ({})", short_model(model)),
            None => "Roder's default".to_owned(),
        },
        Some(model) => short_model(model).to_owned(),
    }
}

/// `roder/codex/gpt-6.3-astra` → `codex/gpt-6.3-astra`.
pub fn short_model(model: &str) -> &str {
    model.strip_prefix("roder/").unwrap_or(model)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_status_drops_the_account_id() {
        let out = "codex: signed in (acct_1234)\nclaude: signed out\n";
        assert_eq!(parse_auth_status(out, "codex"), Some(true));
        assert_eq!(parse_auth_status(out, "claude"), Some(false));
        assert_eq!(parse_auth_status(out, "gemini"), None);
        let info = RoderInfo {
            provider: Some("codex".into()),
            signed_in: Some(true),
            ..RoderInfo::default()
        };
        assert_eq!(info.sign_in_text(), "Signed in with Codex");
        assert!(!info.sign_in_text().contains("acct"));
    }

    #[test]
    fn the_config_names_provider_default_and_models_only() {
        let text = r#"
backend = "roder"
model = "roder/codex/gpt-6.3-astra"
provider = "codex"
api_key = "sk-secret"   # never read

[providers.codex]
token = "secret"

[models]
"roder/claude/claude-opus-5-5" = { reasoning = "high" }

[model_profiles.fast]
model = "roder/codex/gpt-6.3-mini"

[tui.keymap]
model = "not/a/model"
"#;
        let (provider, default, models) = parse_config(text);
        assert_eq!(provider.as_deref(), Some("codex"));
        assert_eq!(default.as_deref(), Some("roder/codex/gpt-6.3-astra"));
        assert_eq!(
            models,
            ["roder/claude/claude-opus-5-5", "roder/codex/gpt-6.3-mini"]
        );
    }

    #[test]
    fn the_picker_keeps_a_configured_model_roder_does_not_list() {
        let info = RoderInfo::demo();
        let (options, selected) = model_options(&info, None);
        assert_eq!(selected, 0);
        assert_eq!(options[0], None);
        assert_eq!(
            model_label(&options[0], &info),
            "Roder's default (codex/gpt-6.3-astra)"
        );
        let (options, selected) = model_options(&info, Some("roder/x/custom"));
        assert_eq!(options.last().unwrap().as_deref(), Some("roder/x/custom"));
        assert_eq!(selected, options.len() - 1);
        let (_, selected) = model_options(&info, Some("roder/claude/claude-opus-5-5"));
        assert_eq!(selected, 2);
    }
}

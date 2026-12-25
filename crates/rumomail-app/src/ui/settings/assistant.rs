//! What Settings > Assistant knows about Roder (audit A21): the provider it
//! is signed in with and the models it offers, read off the UI thread.
//!
//! * the provider and the default model come from the user's Roder
//!   configuration (`provider = …`, `model = …`), read only;
//! * the models come from Roder itself ([`rumomail_ai::models`]): its
//!   app-server's `providers/list` (names, sign-in state, context windows),
//!   `models-cache.json`, and the *names* of its sign-in files;
//! * the model references the configuration names (`[models]`,
//!   `[model_profiles]`) and the one in RumoMail's config are always offered,
//!   even when Roder does not list them;
//! * whether the configured provider is signed in comes from the
//!   app-server, or else from `roder auth status <provider>`, whose account
//!   id is dropped (it never reaches the UI or a log).
//!
//! What was read is kept for the session ([`RoderInfoCache`]): Settings
//! and the model picker open with it at once and refresh in the
//! background. Under `--demo` and in tests nothing is run:
//! [`RoderInfo::demo`].
//!
//! The model picker's data is built here ([`model_menu`], [`filter_menu`]);
//! the view is [`super::model_picker`].

use gpui::{App, AppContext as _, Global};
use rumomail_ai::models::{Catalog, Model, Provider, parse_reference};
use rumomail_core::config::AiConfig;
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
    /// Model references the Roder configuration names, in order, without
    /// duplicates.
    pub models: Vec<String>,
    /// The providers and models Roder offers.
    pub catalog: Catalog,
}

fn demo_model(provider: &str, id: &str, name: &str, context: u64, reasons: bool) -> Model {
    Model {
        provider: provider.into(),
        id: id.into(),
        name: Some(name.into()),
        context_window: Some(context),
        reasoning: if reasons {
            vec!["low".into(), "medium".into(), "high".into()]
        } else {
            Vec::new()
        },
    }
}

fn demo_provider(id: &str, name: &str, signed_in: bool, order: i64) -> Provider {
    Provider {
        id: id.into(),
        name: Some(name.into()),
        signed_in: Some(signed_in),
        sort_order: Some(order),
    }
}

impl RoderInfo {
    /// Fixed values for `--demo` and tests (nothing is run).
    pub fn demo() -> Self {
        let catalog = Catalog {
            providers: vec![
                demo_provider("codex", "Codex", true, 10),
                demo_provider("openrouter", "OpenRouter", false, 18),
                demo_provider("claude-code", "Claude Code", true, 19),
                demo_provider("supergrok", "SuperGrok", true, 55),
            ],
            models: vec![
                demo_model("codex", "gpt-6.3-astra", "GPT-6.3 Astra", 500_000, true),
                demo_model("codex", "gpt-6.2-sol", "GPT-6.2 Sol", 500_000, true),
                demo_model(
                    "openrouter",
                    "~google/gemini-helium-latest",
                    "Google: Gemini Helium Latest",
                    1_048_576,
                    true,
                ),
                demo_model(
                    "openrouter",
                    "anthropic/claude-opus-5-5",
                    "Anthropic: Claude Opus 5.5",
                    1_000_000,
                    true,
                ),
                demo_model(
                    "openrouter",
                    "meta/llama-5-70b",
                    "Meta: Llama 5 70B",
                    131_072,
                    false,
                ),
                demo_model(
                    "claude-code",
                    "claude-opus-5-5",
                    "Claude Code Opus 5.5",
                    1_000_000,
                    true,
                ),
                demo_model(
                    "claude-code",
                    "claude-sonnet-5-5",
                    "Claude Code Sonnet 5.5",
                    1_000_000,
                    true,
                ),
                demo_model("supergrok", "grok-4.7", "Grok 4.7", 500_000, true),
            ],
            default_model: Some("roder/codex/gpt-6.3-astra".into()),
            from_app_server: true,
        };
        Self {
            provider: Some("codex".into()),
            signed_in: Some(true),
            default_model: Some("roder/codex/gpt-6.3-astra".into()),
            models: vec![
                "roder/codex/gpt-6.3-astra".into(),
                "roder/claude/claude-opus-5-5".into(),
            ],
            catalog,
        }
    }

    /// "Signed in with Codex", "Codex: signed out", "" when unknown.
    /// `model` is the reference RumoMail uses; without one, Roder's default.
    pub fn sign_in_text(&self, model: Option<&str>) -> String {
        let chosen = model
            .and_then(parse_reference)
            .map(|(_, provider, _)| provider);
        let Some(provider) = chosen.or(self.provider.as_deref()) else {
            return String::new();
        };
        let signed_in = if self.provider.as_deref() == Some(provider) {
            self.signed_in
        } else {
            self.catalog.provider(provider).and_then(|p| p.signed_in)
        };
        let name = provider_name(provider);
        match signed_in {
            Some(true) => format!("Signed in with {name}"),
            Some(false) => format!("{name}: signed out"),
            None => format!("Uses {name}"),
        }
    }

    /// A provider's name as people write it: Roder's own, else ours.
    pub fn provider_display(&self, id: &str) -> String {
        self.catalog
            .provider(id)
            .and_then(|p| p.name.clone())
            .unwrap_or_else(|| provider_name(id))
    }
}

/// A provider id as people write it.
pub fn provider_name(id: &str) -> String {
    match id {
        "codex" => "Codex".into(),
        "claude" | "anthropic" => "Claude".into(),
        "claude-code" => "Claude Code".into(),
        "openai" => "OpenAI".into(),
        "gemini" => "Gemini".into(),
        "openrouter" => "OpenRouter".into(),
        "opencode" => "OpenCode".into(),
        "opencode-go" => "OpenCode Go".into(),
        "supergrok" => "SuperGrok".into(),
        "xai" => "xAI".into(),
        "roder-cloud" => "Roder Cloud".into(),
        other => other
            .split(['-', '_'])
            .filter(|word| !word.is_empty())
            .map(|word| {
                let mut chars = word.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().chain(chars).collect(),
                    None => String::new(),
                }
            })
            .collect::<Vec<String>>()
            .join(" "),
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

/// Whether `text` reads as a model reference `<backend>/<provider>/<model>`
/// (the model id may contain `/`).
pub fn is_model_reference(text: &str) -> bool {
    parse_reference(text).is_some() && !text.contains(char::is_whitespace)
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
        if is_model_reference(&model) && !models.contains(&model) {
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

/// Read what Roder reports. Blocking (the app-server has 5 s): call on the
/// background executor.
pub fn probe(config: &AiConfig) -> RoderInfo {
    let home = rumomail_ai::RoderHome::from_env();
    let text = home.as_ref().and_then(|h| h.read_user_config());
    let (provider, default_model, mut models) =
        text.as_deref().map(parse_config).unwrap_or_default();
    let roder = rumomail_ai::find_roder(config);
    let catalog = rumomail_ai::models::load_catalog(roder.as_deref(), home.as_ref());
    let default_model = default_model.or_else(|| catalog.default_model.clone());
    if let Some(default) = &default_model
        && !models.contains(default)
    {
        models.insert(0, default.clone());
    }
    let signed_in = match (&provider, &roder) {
        (Some(provider), _) if catalog.from_app_server && catalog.provider(provider).is_some() => {
            catalog.provider(provider).and_then(|p| p.signed_in)
        }
        (Some(provider), Some(roder)) => auth_status(roder, provider),
        _ => None,
    };
    RoderInfo {
        provider,
        signed_in,
        default_model,
        models,
        catalog,
    }
}

// ---- the session cache ----

/// What Roder reported, kept for the whole session so Settings and the
/// model picker open with it at once.
#[derive(Clone, Debug, Default)]
pub struct RoderInfoCache {
    pub info: Option<RoderInfo>,
    pub loading: bool,
    pub loaded_at: Option<Instant>,
}

impl Global for RoderInfoCache {}

/// A refresh is not started more often than this unless asked for.
pub const REFRESH_AFTER: Duration = Duration::from_secs(30);

impl RoderInfoCache {
    pub fn get(cx: &App) -> Option<&RoderInfo> {
        cx.try_global::<Self>()
            .and_then(|cache| cache.info.as_ref())
    }

    pub fn is_loading(cx: &App) -> bool {
        cx.try_global::<Self>().is_some_and(|cache| cache.loading)
    }

    /// Read Roder again, off the UI thread, unless a read is running or
    /// (without `force`) one finished a moment ago. Nothing is run under
    /// `--demo`, or when the assistant is off.
    pub fn refresh(force: bool, cx: &mut App) {
        let config = crate::state::AppState::get(cx).config.clone();
        if config.demo || !config.ai.enabled {
            if config.demo && Self::get(cx).is_none() {
                cx.set_global(Self {
                    info: Some(RoderInfo::demo()),
                    loading: false,
                    loaded_at: Some(Instant::now()),
                });
            }
            return;
        }
        let cache = cx.default_global::<Self>();
        let fresh = cache
            .loaded_at
            .is_some_and(|at| at.elapsed() < REFRESH_AFTER);
        if cache.loading || (fresh && !force) {
            return;
        }
        cache.loading = true;
        let ai = config.ai.clone();
        cx.spawn(async move |cx| {
            let info = cx.background_spawn(async move { probe(&ai) }).await;
            cx.update(|cx| {
                cx.set_global(Self {
                    info: Some(info),
                    loading: false,
                    loaded_at: Some(Instant::now()),
                });
            });
        })
        .detach();
    }
}

// ---- the model picker's data ----

/// What a row of the model picker sets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Roder's default (`config.ai.model = None`).
    Default,
    /// A model reference.
    Model(String),
    /// "Use a custom model reference…": edit the reference by hand.
    CustomPrompt,
    /// The text typed in the filter, as a reference.
    Custom(String),
}

/// One choosable row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelEntry {
    pub choice: Choice,
    /// The model's display name.
    pub title: String,
    /// Faint text after the title: the model id.
    pub id: String,
    /// The provider group (`None`: pinned at the top).
    pub group: Option<usize>,
    /// "1M", "500K", when known.
    pub context: Option<String>,
    pub reasoning: bool,
    /// The configured choice.
    pub current: bool,
    /// Lower-cased fields the filter looks at.
    name_key: String,
    id_key: String,
    provider_key: String,
}

/// A provider's section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelGroup {
    pub provider: String,
    pub name: String,
    pub signed_in: Option<bool>,
}

/// Everything the picker can list, in display order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelMenu {
    pub groups: Vec<ModelGroup>,
    pub entries: Vec<ModelEntry>,
}

/// One line of the picker's list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuLine {
    /// A provider's name (not choosable).
    Header(usize),
    /// An entry of [`ModelMenu::entries`].
    Entry(usize),
    /// The custom reference row (always last).
    Custom(Choice),
}

impl MenuLine {
    pub fn is_choosable(&self) -> bool {
        !matches!(self, MenuLine::Header(_))
    }
}

/// `1048576` → "1M", `500000` → "500K", `1500000` → "1.5M".
pub fn context_label(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let millions = format!("{:.1}", tokens as f64 / 1_000_000.);
        format!("{}M", millions.trim_end_matches(".0"))
    } else if tokens >= 1_000 {
        format!("{}K", (tokens as f64 / 1_000.).round() as u64)
    } else {
        tokens.to_string()
    }
}

/// How groups are ordered: signed in first, then unknown, then signed out;
/// within each by Roder's sort order, then by name.
fn group_rank(group: &ModelGroup, catalog: &Catalog) -> (u8, i64, String) {
    let signed = match group.signed_in {
        Some(true) => 0,
        None => 1,
        Some(false) => 2,
    };
    let order = catalog
        .provider(&group.provider)
        .and_then(|p| p.sort_order)
        .unwrap_or(i64::MAX);
    (signed, order, group.name.to_lowercase())
}

/// The picker's rows: Roder's default pinned first, then every provider's
/// models (signed-in providers first), with the configured model and the
/// references Roder's configuration names kept even when Roder does not
/// list them.
pub fn model_menu(info: &RoderInfo, configured: Option<&str>) -> ModelMenu {
    let catalog = &info.catalog;
    // Groups: providers with models (or a configured reference).
    let mut groups: Vec<ModelGroup> = Vec::new();
    let mut models: Vec<Vec<(String, Option<&Model>)>> = Vec::new();
    let group_of = |provider: &str,
                    groups: &mut Vec<ModelGroup>,
                    models: &mut Vec<Vec<(String, Option<&Model>)>>|
     -> usize {
        if let Some(at) = groups.iter().position(|g| g.provider == provider) {
            return at;
        }
        groups.push(ModelGroup {
            provider: provider.to_owned(),
            name: info.provider_display(provider),
            signed_in: catalog.provider(provider).and_then(|p| p.signed_in),
        });
        models.push(Vec::new());
        groups.len() - 1
    };
    for model in &catalog.models {
        let at = group_of(&model.provider, &mut groups, &mut models);
        models[at].push((model.reference(), Some(model)));
    }
    let extra = info
        .default_model
        .iter()
        .chain(&info.models)
        .map(String::as_str)
        .chain(configured);
    for reference in extra {
        let reference = reference.trim();
        if reference.is_empty() || models.iter().flatten().any(|(r, _)| r == reference) {
            continue;
        }
        // A listed model under another backend name is the same model.
        if let Some(model) = catalog.model_for(reference)
            && models
                .iter()
                .flatten()
                .any(|(_, m)| m.is_some_and(|m| m == model))
            && configured != Some(reference)
        {
            continue;
        }
        let provider = parse_reference(reference).map_or("", |(_, p, _)| p);
        let at = group_of(provider, &mut groups, &mut models);
        if provider.is_empty() {
            groups[at].name = "Other".into();
        }
        models[at].push((reference.to_owned(), None));
    }

    let mut order: Vec<usize> = (0..groups.len()).collect();
    order.sort_by_key(|&at| group_rank(&groups[at], catalog));

    let configured = configured.map(str::trim).filter(|c| !c.is_empty());
    let mut menu = ModelMenu::default();
    let default_model = info.default_model.as_deref();
    let default_listed = default_model.and_then(|r| catalog.model_for(r));
    let (title, id) = match (default_model, default_listed) {
        (_, Some(model)) => (
            format!(
                "Roder's default ({})",
                model.name.clone().unwrap_or_else(|| model.id.clone())
            ),
            short_model(&model.reference()).to_owned(),
        ),
        (Some(reference), None) => (
            format!("Roder's default ({})", short_model(reference)),
            String::new(),
        ),
        (None, None) => ("Roder's default".to_owned(), String::new()),
    };
    menu.entries.push(ModelEntry {
        choice: Choice::Default,
        name_key: format!("{title} default").to_lowercase(),
        id_key: id.to_lowercase(),
        provider_key: default_listed
            .map(|m| info.provider_display(&m.provider).to_lowercase())
            .unwrap_or_default(),
        title,
        id,
        group: None,
        context: default_listed
            .and_then(|m| m.context_window)
            .map(context_label),
        reasoning: default_listed.is_some_and(Model::reasons),
        current: configured.is_none(),
    });
    for at in order {
        let group = groups[at].clone();
        let index = menu.groups.len();
        let provider_key = format!("{} {}", group.name, group.provider).to_lowercase();
        for (reference, model) in &models[at] {
            let id = match parse_reference(reference) {
                Some((_, _, id)) => id.to_owned(),
                None => reference.clone(),
            };
            let title = model.and_then(|m| m.name.clone()).unwrap_or(id.clone());
            menu.entries.push(ModelEntry {
                choice: Choice::Model(reference.clone()),
                name_key: title.to_lowercase(),
                id_key: id.to_lowercase(),
                provider_key: provider_key.clone(),
                title,
                id,
                group: Some(index),
                context: model.and_then(|m| m.context_window).map(context_label),
                reasoning: model.is_some_and(|m| m.reasons()),
                current: configured == Some(reference.as_str()),
            });
        }
        menu.groups.push(group);
    }
    menu
}

/// How well one query word matches an entry: 0 a name or id starts with
/// it, 1 a word of them does, 2 it occurs anywhere (provider included), 3
/// its letters occur in order in the name or id (`gpt63`, `op55`).
fn word_rank(entry: &ModelEntry, word: &str) -> Option<u8> {
    let fields = [entry.name_key.as_str(), entry.id_key.as_str()];
    if fields.iter().any(|f| f.starts_with(word)) {
        return Some(0);
    }
    let word_start = |field: &str| {
        field
            .split(|c: char| !c.is_alphanumeric())
            .any(|part| part.starts_with(word))
    };
    if fields.iter().any(|f| word_start(f)) {
        return Some(1);
    }
    if fields.iter().any(|f| f.contains(word)) || entry.provider_key.contains(word) {
        return Some(2);
    }
    let in_order = |field: &str| {
        let mut chars = field.chars();
        word.chars().all(|w| chars.any(|c| c == w))
    };
    (word.chars().count() >= 2 && fields.iter().any(|f| in_order(f))).then_some(3)
}

/// The rank of an entry for `query` (lower is better), `None` when some
/// word does not match.
pub fn entry_rank(entry: &ModelEntry, query: &str) -> Option<u8> {
    let query = query.trim().to_lowercase();
    query
        .split_whitespace()
        .map(|word| word_rank(entry, word))
        .try_fold(0, |worst, rank| rank.map(|rank| worst.max(rank)))
}

/// The lines shown for `query`, and the line to highlight first (the best
/// match). Every word must match the name, id or provider; within a
/// provider better matches come first; empty providers are left out. The
/// custom reference row is always last.
pub fn filter_menu(menu: &ModelMenu, query: &str) -> (Vec<MenuLine>, usize) {
    let query = query.trim();
    let mut lines = Vec::new();
    let mut best: Option<(u8, usize)> = None;
    let note = |rank: u8, line: usize, best: &mut Option<(u8, usize)>| {
        if best.is_none_or(|(r, _)| rank < r) {
            *best = Some((rank, line));
        }
    };
    let mut current_group: Option<usize> = None;
    let mut pending: Vec<(u8, usize)> = Vec::new();
    let flush = |group: Option<usize>,
                 pending: &mut Vec<(u8, usize)>,
                 lines: &mut Vec<MenuLine>,
                 best: &mut Option<(u8, usize)>| {
        if pending.is_empty() {
            return;
        }
        pending.sort_by_key(|&(rank, at)| (rank, at));
        if let Some(group) = group {
            lines.push(MenuLine::Header(group));
        }
        for &(rank, at) in pending.iter() {
            note(rank, lines.len(), best);
            lines.push(MenuLine::Entry(at));
        }
        pending.clear();
    };
    for (at, entry) in menu.entries.iter().enumerate() {
        if entry.group != current_group {
            flush(current_group, &mut pending, &mut lines, &mut best);
            current_group = entry.group;
        }
        if let Some(rank) = entry_rank(entry, query) {
            pending.push((rank, at));
        }
    }
    flush(current_group, &mut pending, &mut lines, &mut best);
    // A typed reference can be used as it is; anything else opens the
    // reference field (with what was typed).
    lines.push(MenuLine::Custom(if is_model_reference(query) {
        Choice::Custom(query.to_owned())
    } else {
        Choice::CustomPrompt
    }));
    let first = if query.is_empty() {
        // Nothing typed: start on the configured choice.
        lines
            .iter()
            .position(|line| matches!(line, MenuLine::Entry(at) if menu.entries[*at].current))
            .unwrap_or(0)
    } else {
        best.map_or(lines.len() - 1, |(_, line)| line)
    };
    (lines, first)
}

/// The Model row's value and detail: "GPT-6.3 Astra" · "Codex";
/// "Roder's default (GPT-6.3 Astra)" · "Codex" when unset.
pub fn current_model_text(info: &RoderInfo, configured: Option<&str>) -> (String, String) {
    let configured = configured.map(str::trim).filter(|c| !c.is_empty());
    let describe = |reference: &str| -> (String, String) {
        let provider = parse_reference(reference)
            .map(|(_, p, _)| info.provider_display(p))
            .unwrap_or_default();
        match info.catalog.model_for(reference) {
            Some(model) => (
                model.name.clone().unwrap_or_else(|| model.id.clone()),
                provider,
            ),
            None => (
                parse_reference(reference)
                    .map(|(_, _, id)| id)
                    .unwrap_or(reference)
                    .to_owned(),
                provider,
            ),
        }
    };
    match (configured, info.default_model.as_deref()) {
        (Some(reference), _) => describe(reference),
        (None, Some(default)) => {
            let (name, provider) = describe(default);
            (format!("Roder's default ({name})"), provider)
        }
        (None, None) => ("Roder's default".to_owned(), String::new()),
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
        assert_eq!(info.sign_in_text(None), "Signed in with Codex");
        assert!(!info.sign_in_text(None).contains("acct"));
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
"roder/openrouter/~google/gemini-helium-latest" = { reasoning = "low" }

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
            [
                "roder/claude/claude-opus-5-5",
                "roder/openrouter/~google/gemini-helium-latest",
                "roder/codex/gpt-6.3-mini"
            ]
        );
    }

    #[test]
    fn provider_names_read_well() {
        assert_eq!(provider_name("openrouter"), "OpenRouter");
        assert_eq!(provider_name("claude-code"), "Claude Code");
        assert_eq!(provider_name("kimi-code"), "Kimi Code");
        assert_eq!(provider_name("acme"), "Acme");
        let info = RoderInfo::demo();
        assert_eq!(info.provider_display("supergrok"), "SuperGrok");
        assert_eq!(info.provider_display("opencode-go"), "OpenCode Go");
    }

    #[test]
    fn context_windows_are_short() {
        assert_eq!(context_label(1_048_576), "1M");
        assert_eq!(context_label(2_000_000), "2M");
        assert_eq!(context_label(1_500_000), "1.5M");
        assert_eq!(context_label(500_000), "500K");
        assert_eq!(context_label(131_072), "131K");
        assert_eq!(context_label(900), "900");
    }

    fn titles(menu: &ModelMenu, lines: &[MenuLine]) -> Vec<String> {
        lines
            .iter()
            .map(|line| match line {
                MenuLine::Header(g) => format!("# {}", menu.groups[*g].name),
                MenuLine::Entry(e) => menu.entries[*e].title.clone(),
                MenuLine::Custom(c) => format!("{c:?}"),
            })
            .collect()
    }

    #[test]
    fn the_menu_pins_the_default_and_groups_signed_in_providers_first() {
        let info = RoderInfo::demo();
        let menu = model_menu(&info, None);
        let (lines, first) = filter_menu(&menu, "");
        let all = titles(&menu, &lines);
        assert_eq!(all[0], "Roder's default (GPT-6.3 Astra)");
        assert_eq!(first, 0, "the current choice: Roder's default");
        let headers: Vec<&str> = all.iter().filter_map(|t| t.strip_prefix("# ")).collect();
        // Signed in by Roder's order (Codex 10, Claude Code 19, SuperGrok
        // 55), then signed out; "claude" from the config is its own group.
        assert_eq!(
            headers,
            ["Codex", "Claude Code", "SuperGrok", "Claude", "OpenRouter"]
        );
        assert_eq!(all.last().unwrap(), "CustomPrompt");
        let gemini = menu
            .entries
            .iter()
            .find(|e| e.id == "~google/gemini-helium-latest")
            .unwrap();
        assert_eq!(
            gemini.choice,
            Choice::Model("roder/openrouter/~google/gemini-helium-latest".into())
        );
        assert_eq!(gemini.context.as_deref(), Some("1M"));
        assert!(gemini.reasoning);
        assert!(!menu.entries[1..].iter().any(|e| e.choice
            == Choice::Model("roder/codex/gpt-6.3-astra".into())
            && e.group.is_none()),);
        assert_eq!(
            menu.entries
                .iter()
                .filter(|e| e.choice == Choice::Model("roder/codex/gpt-6.3-astra".into()))
                .count(),
            1,
            "the default is listed once in its group"
        );
    }

    #[test]
    fn a_configured_model_roder_does_not_list_is_kept_and_current() {
        let info = RoderInfo::demo();
        let menu = model_menu(&info, Some("roder/acme/large"));
        let (lines, first) = filter_menu(&menu, "");
        let MenuLine::Entry(at) = lines[first] else {
            panic!("{:?}", lines[first]);
        };
        assert_eq!(
            menu.entries[at].choice,
            Choice::Model("roder/acme/large".into())
        );
        assert!(menu.entries[at].current);
        assert!(!menu.entries[0].current, "not Roder's default");
        assert_eq!(menu.groups[menu.entries[at].group.unwrap()].name, "Acme");
        let (value, detail) = current_model_text(&info, Some("roder/acme/large"));
        assert_eq!((value.as_str(), detail.as_str()), ("large", "Acme"));
    }

    #[test]
    fn filtering_matches_name_id_and_provider_best_first() {
        let info = RoderInfo::demo();
        let menu = model_menu(&info, None);
        let show = |query: &str| {
            let (lines, first) = filter_menu(&menu, query);
            (titles(&menu, &lines), first)
        };
        // By name: both Opus models, each under its provider.
        let (all, first) = show("opus");
        assert_eq!(
            all,
            [
                "# Claude Code",
                "Claude Code Opus 5.5",
                "# Claude",
                "claude-opus-5-5",
                "# OpenRouter",
                "Anthropic: Claude Opus 5.5",
                "CustomPrompt"
            ]
        );
        assert_eq!(first, 1);
        // By id, slashes included.
        let (all, _) = show("~google/gem");
        assert!(
            all.contains(&"Google: Gemini Helium Latest".to_owned()),
            "{all:?}"
        );
        // By provider.
        let (all, _) = show("supergrok");
        assert_eq!(all[..2], ["# SuperGrok", "Grok 4.7"]);
        // Letters in order.
        let (all, _) = show("gpt63");
        assert!(all.contains(&"GPT-6.3 Astra".to_owned()), "{all:?}");
        // Every word must match.
        let (all, _) = show("opus openrouter");
        assert_eq!(
            all,
            ["# OpenRouter", "Anthropic: Claude Opus 5.5", "CustomPrompt"]
        );
        // Nothing matches: only the custom row, highlighted.
        let (all, first) = show("zzqq");
        assert_eq!(all, ["CustomPrompt"]);
        assert_eq!(first, 0);
        // A typed reference can be used as it is.
        let (all, first) = show("roder/acme/large-2");
        assert_eq!(all, ["Custom(\"roder/acme/large-2\")"]);
        assert_eq!(first, 0);
        // The default is found by what it is.
        let (all, _) = show("default");
        assert_eq!(all[0], "Roder's default (GPT-6.3 Astra)");
    }

    #[test]
    fn the_model_row_says_what_is_chosen() {
        let info = RoderInfo::demo();
        assert_eq!(
            current_model_text(&info, None),
            ("Roder's default (GPT-6.3 Astra)".into(), "Codex".into())
        );
        assert_eq!(
            current_model_text(&info, Some("roder/claude-code/claude-opus-5-5")),
            ("Claude Code Opus 5.5".into(), "Claude Code".into())
        );
        assert_eq!(
            current_model_text(&RoderInfo::default(), None),
            ("Roder's default".into(), String::new())
        );
    }

    #[test]
    fn a_large_catalogue_filters_quickly() {
        let mut info = RoderInfo::demo();
        for at in 0..700 {
            info.catalog.models.push(Model {
                provider: "openrouter".into(),
                id: format!("vendor{}/model-{at}", at % 40),
                name: Some(format!("Vendor {}: Model {at}", at % 40)),
                context_window: Some(128_000),
                reasoning: vec!["high".into()],
            });
        }
        let menu = model_menu(&info, None);
        assert!(menu.entries.len() > 700);
        let begin = Instant::now();
        for query in ["m", "mo", "mod", "model 69", "vendor3 model"] {
            let (lines, _) = filter_menu(&menu, query);
            assert!(lines.len() > 1, "{query}");
        }
        assert!(
            begin.elapsed() < Duration::from_millis(250),
            "{:?}",
            begin.elapsed()
        );
    }
}

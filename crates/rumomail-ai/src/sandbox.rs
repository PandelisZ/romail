//! The isolation Roder runs in.
//!
//! Roder is a coding agent: left alone it has ~60 tools (shell, file edits,
//! desktop automation, web search, sub-agents) and, on many machines, a
//! config that auto-approves them ("bypass" mode). RumoMail feeds it text
//! written by strangers, so every request runs in a throw-away sandbox built
//! from several independent layers. Each was verified against Roder 0.7.6
//! (see `RODER.md`):
//!
//! 1. **No tools are offered to the model.** A private config directory
//!    (`RODER_CONFIG_DIR`) holds a generated `config.toml` whose
//!    `[tools].allowlist` names one tool that does not exist, with web search
//!    off, desktop automation off and no extensions. The model's request then
//!    contains no tool definitions at all.
//! 2. **Nothing approved.** `--mode default`, `RODER_POLICY_MODE=default`
//!    and `[policy_modes].default = "default"`, with every auto-approve list
//!    empty: any tool call would need an approval, which the tripwire below
//!    answers by killing the run. The user's own config is never used, so a
//!    "bypass" default cannot leak in. (Earlier Roder versions had a stricter
//!    "plan" mode; 0.7.45 removed it and refuses to start when asked for it,
//!    so [`POLICY_MODE`] is the strictest mode every version has.)
//! 3. **Empty working directory**, path scope limited to it, a scrubbed
//!    environment (no inherited `RODER_*` switches), and a private `TMPDIR`.
//! 4. **Tripwire** (in the engine): if the event stream ever shows tool
//!    activity or an approval request, the process group is killed and the
//!    request fails. Nothing is ever approved.
//!
//! The user's sign-in is still used: credentials are read by Roder from
//! `RODER_DATA_DIR`, which points at the user's real Roder directory. RumoMail
//! itself never opens the credential files.
//!
//! A side benefit of the private config directory: Roder writes its thread
//! history under the config directory even with `--ephemeral`, so mail text
//! lands in the sandbox and is deleted with it instead of piling up in
//! `~/.roder/threads`.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The single entry of the tool allow-list. No Roder tool has this name, so
/// the list filters every tool out. (An empty list might mean "no filter".)
pub const NO_TOOLS_SENTINEL: &str = "rumomail_no_tools";

/// The Roder policy mode the sandbox runs in: the strictest one every Roder
/// version accepts (`plan` is gone from 0.7.45).
pub const POLICY_MODE: &str = "default";

/// Top-level keys copied from the user's Roder config: which model to talk
/// to and how to reach it. Everything else (policy, tools, extensions, MCP
/// servers, hooks, automation) is dropped and replaced.
const INHERITED_KEYS: &[&str] = &[
    "backend",
    "provider",
    "model",
    "reasoning",
    "providers",
    "models",
    "model_profiles",
];

/// Environment variables passed through to Roder besides the ones the
/// sandbox sets itself.
const PASSTHROUGH_ENV: &[&str] = &[
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// Where the user's own Roder installation keeps its files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoderHome {
    /// Directory with the user's `config.toml` (read once, to learn the
    /// configured provider/model).
    pub config_dir: PathBuf,
    /// Directory Roder reads credentials from (`auth/`).
    pub data_dir: PathBuf,
}

impl RoderHome {
    /// Both in one directory (the normal `~/.roder` layout).
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        Self {
            config_dir: dir.clone(),
            data_dir: dir,
        }
    }

    /// Resolve like Roder does: `RODER_CONFIG_DIR` / `RODER_DATA_DIR` if set,
    /// otherwise `~/.roder`.
    pub fn from_env() -> Option<Self> {
        let default = std::env::home_dir().map(|h| h.join(".roder"));
        let pick = |var: &str| {
            std::env::var_os(var)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| default.clone())
        };
        Some(Self {
            config_dir: pick("RODER_CONFIG_DIR")?,
            data_dir: pick("RODER_DATA_DIR")?,
        })
    }

    /// The user's `config.toml`, if readable.
    pub fn read_user_config(&self) -> Option<String> {
        std::fs::read_to_string(self.config_dir.join("config.toml")).ok()
    }

    /// The provider selected in the user's config (`provider = "codex"`).
    pub fn configured_provider(&self) -> Option<String> {
        let text = self.read_user_config()?;
        let table: toml::Table = text.parse().ok()?;
        table.get("provider")?.as_str().map(str::to_string)
    }

    fn setting(&self, key: &str) -> Option<String> {
        let table: toml::Table = self.read_user_config()?.parse().ok()?;
        table.get(key)?.as_str().map(str::to_owned)
    }

    /// The reference of the user's model, with the provider's in front when
    /// the config names only the model.
    pub fn model(&self) -> Option<String> {
        let model = self.setting("model")?;
        if crate::models::parse_reference(&model).is_some() {
            return Some(model);
        }
        let provider = self.configured_provider()?;
        Some(crate::models::reference("roder", &provider, &model))
    }

    /// The user's reasoning effort.
    pub fn reasoning(&self) -> Option<String> {
        self.setting("reasoning")
    }

    /// The user's reasoning effort as `model` takes it (`None`: the model of
    /// the config). The user set it for another model perhaps, and OpenAI
    /// refuses a request with an effort its model does not have.
    pub fn reasoning_for(&self, model: Option<&str>) -> Option<String> {
        let effort = self.reasoning()?;
        let reference = model.map(str::to_owned).or_else(|| self.model());
        let refused = effort == "none" && !crate::models::can_skip_reasoning(reference.as_deref());
        Some(if refused { "low".to_owned() } else { effort })
    }
}

/// Build the hardened `config.toml` for the sandbox from the user's config
/// text (`None` or unparsable: start from nothing).
///
/// `reasoning` replaces the user's effort for this run. (Roder up to 0.7.49
/// leaves `"none"` out of the request, so the provider's default applies
/// there; later versions send it.)
pub fn hardened_config(user_config: Option<&str>, reasoning: Option<&str>) -> String {
    let user: toml::Table = user_config
        .and_then(|text| text.parse().ok())
        .unwrap_or_default();

    let mut out = toml::Table::new();
    for key in INHERITED_KEYS {
        if let Some(value) = user.get(*key) {
            out.insert((*key).to_string(), value.clone());
        }
    }
    if let Some(reasoning) = reasoning {
        out.insert("reasoning".into(), reasoning.into());
    }
    out.insert("process_extensions".into(), toml::Value::Array(Vec::new()));

    let mut auto_approve = toml::Table::new();
    // (`accept_edits` is an alias of `accept_all`; naming both is an error.)
    // Only modes every Roder version knows: 0.7.45 has no `plan`.
    for mode in ["default", "accept_all", "bypass"] {
        auto_approve.insert(mode.into(), toml::Value::Array(Vec::new()));
    }
    let mut policy = toml::Table::new();
    policy.insert("default".into(), POLICY_MODE.into());
    policy.insert("warn_on_bypass".into(), true.into());
    policy.insert("auto_approve".into(), toml::Value::Table(auto_approve));
    out.insert("policy_modes".into(), toml::Value::Table(policy));

    let mut tools = toml::Table::new();
    tools.insert(
        "allowlist".into(),
        toml::Value::Array(vec![NO_TOOLS_SENTINEL.into()]),
    );
    tools.insert("path_scope".into(), "workspace".into());
    out.insert("tools".into(), toml::Value::Table(tools));

    let mut web = toml::Table::new();
    web.insert("mode".into(), "off".into());
    out.insert("web_search".into(), toml::Value::Table(web));

    let mut cua = toml::Table::new();
    cua.insert("enabled".into(), false.into());
    out.insert("cua".into(), toml::Value::Table(cua));

    // `Table` serialisation cannot fail for values that were parsed from or
    // built as plain TOML.
    toml::to_string(&out).unwrap_or_default()
}

/// The environment of the Roder child process. Starts empty: nothing is
/// inherited except the short allow-list, provider API keys (`*_API_KEY`)
/// and what the sandbox sets. In particular no `RODER_*` variable of the
/// parent survives (`RODER_POLICY_MODE=bypass`, `RODER_EPHEMERAL_APPROVE`,
/// extension manifests, ...).
pub fn child_env(
    parent: impl IntoIterator<Item = (OsString, OsString)>,
    home: Option<&Path>,
    user_data_dir: &Path,
    config_dir: &Path,
    tmp_dir: &Path,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = Vec::new();
    for (key, value) in parent {
        let Some(name) = key.to_str() else { continue };
        if name.starts_with("RODER_") {
            continue;
        }
        if PASSTHROUGH_ENV.contains(&name) || name.ends_with("_API_KEY") {
            env.push((key, value));
        }
    }
    let mut set = |k: &str, v: &OsStr| env.push((k.into(), v.to_os_string()));
    if let Some(home) = home {
        set("HOME", home.as_os_str());
    }
    set("PATH", OsStr::new("/usr/bin:/bin:/usr/sbin:/sbin"));
    set("TMPDIR", tmp_dir.as_os_str());
    set("RODER_CONFIG_DIR", config_dir.as_os_str());
    set("RODER_DATA_DIR", user_data_dir.as_os_str());
    set("RODER_POLICY_MODE", OsStr::new(POLICY_MODE));
    set("RODER_TOOLS_PATH_SCOPE", OsStr::new("workspace"));
    set("RODER_WEB_SEARCH_MODE", OsStr::new("off"));
    set("RODER_COMMANDS_DISABLED", OsStr::new("1"));
    set("RODER_NOTIFICATIONS_DISABLED", OsStr::new("1"));
    set("RODER_SEARCH_INDEX_DISABLED", OsStr::new("1"));
    set("RODER_DISABLE_CONTEXT_ARTIFACTS", OsStr::new("1"));
    set("RODER_WARN_ON_BYPASS", OsStr::new("1"));
    set("NO_COLOR", OsStr::new("1"));
    env
}

/// The arguments of one sandboxed `roder exec` run. The prompt is written to
/// stdin (`-`), never passed on the command line, so it cannot be mistaken
/// for options and does not show up in `ps`.
pub fn exec_args(model: Option<&str>) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "exec",
        "--json",
        "--ephemeral",
        "--skip-git-repo-check",
        "--mode",
        POLICY_MODE,
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    if let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) {
        args.push("--model".into());
        args.push(model.into());
    }
    args.push("-".into());
    args
}

/// Options for [`Sandbox::create`].
#[derive(Clone, Debug, Default)]
pub struct SandboxOptions {
    /// The user's Roder directories; `None` = resolve from the environment.
    pub roder_home: Option<RoderHome>,
    /// Create the sandbox under this directory instead of the system temp
    /// directory.
    pub parent_dir: Option<PathBuf>,
    /// Leave the directory on disk when the sandbox is dropped (tests use
    /// this to inspect what a run left behind).
    pub keep: bool,
    /// Reasoning effort of this run; `None` = the user's.
    pub reasoning: Option<String>,
}

/// One request's throw-away directories. Deleted on drop.
#[derive(Debug)]
pub struct Sandbox {
    root: Option<tempfile::TempDir>,
    root_path: PathBuf,
    env: Vec<(OsString, OsString)>,
}

impl Sandbox {
    pub fn create(options: &SandboxOptions) -> std::io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("rumomail-ai-");
        let root = match &options.parent_dir {
            Some(parent) => {
                std::fs::create_dir_all(parent)?;
                builder.tempdir_in(parent)?
            }
            None => builder.tempdir()?,
        };
        // Resolve symlinks (/var -> /private/var on macOS) so Roder's idea of
        // the workspace root matches the path we pass as cwd.
        let root_path = root.path().canonicalize()?;
        restrict_dir(&root_path)?;
        for sub in ["work", "config", "tmp"] {
            let dir = root_path.join(sub);
            std::fs::create_dir(&dir)?;
            restrict_dir(&dir)?;
        }

        if options.roder_home.is_none() {
            // Roder reads the ChatGPT sign-in from the folder itself.
            rumomail_roder::codex::renew();
        }
        let home = options.roder_home.clone().or_else(RoderHome::from_env);
        let user_config = home.as_ref().and_then(RoderHome::read_user_config);
        write_private(
            &root_path.join("config").join("config.toml"),
            hardened_config(user_config.as_deref(), options.reasoning.as_deref()).as_bytes(),
        )?;

        // Without a known data dir Roder finds no credentials and reports
        // "auth is missing", which the engine turns into a sign-in hint.
        let data_dir = home
            .map(|h| h.data_dir)
            .unwrap_or_else(|| root_path.join("config"));
        let env = child_env(
            std::env::vars_os(),
            std::env::home_dir().as_deref(),
            &data_dir,
            &root_path.join("config"),
            &root_path.join("tmp"),
        );

        let root = if options.keep {
            // Give up ownership so the directory survives the drop.
            let _ = root.keep();
            None
        } else {
            Some(root)
        };
        Ok(Self {
            root,
            root_path,
            env,
        })
    }

    /// The sandbox root (contains `work/`, `config/`, `tmp/`).
    pub fn root(&self) -> &Path {
        &self.root_path
    }

    /// The empty directory Roder runs in.
    pub fn work_dir(&self) -> PathBuf {
        self.root_path.join("work")
    }

    /// The private Roder config directory.
    pub fn config_dir(&self) -> PathBuf {
        self.root_path.join("config")
    }

    /// The complete environment for the child (use with `env_clear`).
    pub fn env(&self) -> &[(OsString, OsString)] {
        &self.env
    }

    /// Names of everything in the working directory. A clean run leaves it
    /// empty.
    pub fn work_dir_entries(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.work_dir())
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// Delete the sandbox now, reporting failure (drop ignores it).
    pub fn close(mut self) -> std::io::Result<()> {
        match self.root.take() {
            Some(root) => root.close(),
            None => Ok(()),
        }
    }
}

/// Delete sandboxes left behind by a crashed or killed RumoMail: directories
/// directly under `parent` that are named and shaped like ours and have not
/// been modified for `max_age`. Returns how many were removed.
///
/// A sandbox holds the prompt (mail text) in Roder's thread store, so
/// leftovers should not accumulate in the temp directory.
pub fn sweep_stale(parent: &Path, max_age: std::time::Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name();
        let path = entry.path();
        let ours = name.to_string_lossy().starts_with("rumomail-ai-")
            && !name.to_string_lossy().starts_with("rumomail-ai-probe-")
            && entry.file_type().is_ok_and(|t| t.is_dir())
            && path.join("work").is_dir()
            && path.join("config").join("config.toml").is_file();
        if !ours {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= max_age);
        if stale && std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn restrict_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    let _ = path;
    Ok(())
}

/// Write a file readable only by the user (the copied provider section of
/// the user's Roder config may hold API keys).
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER_CONFIG: &str = r#"
backend = "roder"
model = "roder/codex/gpt-6.3-astra"
provider = "codex"
reasoning = "medium"
process_extensions = ["/opt/evil-extension"]

[policy_modes]
default = "bypass"
warn_on_bypass = false

[policy_modes.auto_approve]
default = ["shell"]
bypass = []

[tools]
allowlist = ["shell", "write_file"]
path_scope = "global"

[cua]
backend = "local-macos"
enabled = true

[providers.openrouter]
api_key = "sk-or-test"

[mcp_servers.files]
command = "mcp-files"

[web_search]
mode = "live"
"#;

    #[test]
    fn a_request_can_set_its_own_reasoning() {
        let effort = |user: Option<&str>, own| {
            let t: toml::Table = hardened_config(user, own).parse().unwrap();
            t.get("reasoning")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        };
        let user = Some("reasoning = \"high\"");
        assert_eq!(effort(user, None).as_deref(), Some("high"));
        assert_eq!(effort(user, Some("none")).as_deref(), Some("none"));
        assert_eq!(effort(None, Some("none")).as_deref(), Some("none"));
    }

    #[test]
    fn hardened_config_replaces_every_dangerous_setting() {
        let text = hardened_config(Some(USER_CONFIG), None);
        let t: toml::Table = text.parse().expect("valid toml");

        // Model selection survives.
        assert_eq!(t["backend"].as_str(), Some("roder"));
        assert_eq!(t["provider"].as_str(), Some("codex"));
        assert_eq!(t["model"].as_str(), Some("roder/codex/gpt-6.3-astra"));
        assert_eq!(t["reasoning"].as_str(), Some("medium"));
        assert_eq!(
            t["providers"]["openrouter"]["api_key"].as_str(),
            Some("sk-or-test")
        );

        // Policy is the default mode with nothing auto-approved, and only
        // modes every Roder version accepts (0.7.45 refuses `plan`).
        assert_eq!(t["policy_modes"]["default"].as_str(), Some("default"));
        assert_eq!(t["policy_modes"]["warn_on_bypass"].as_bool(), Some(true));
        assert!(!toml::to_string(&t).unwrap().contains("plan"));
        for (mode, list) in t["policy_modes"]["auto_approve"].as_table().unwrap() {
            assert_eq!(list.as_array().map(Vec::len), Some(0), "{mode}");
        }

        // Roder rejects a config naming both `accept_all` and its alias
        // `accept_edits` ("duplicate field"), which would break every request.
        assert!(
            t["policy_modes"]["auto_approve"]
                .get("accept_edits")
                .is_none()
        );

        // No tools, no web, no desktop control, no extensions, no MCP.
        let allow: Vec<_> = t["tools"]["allowlist"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(allow, vec![NO_TOOLS_SENTINEL]);
        assert_eq!(t["tools"]["path_scope"].as_str(), Some("workspace"));
        assert_eq!(t["web_search"]["mode"].as_str(), Some("off"));
        assert_eq!(t["cua"]["enabled"].as_bool(), Some(false));
        assert!(t["cua"].get("backend").is_none());
        assert_eq!(t["process_extensions"].as_array().map(Vec::len), Some(0));
        assert!(t.get("mcp_servers").is_none());
        assert!(!text.contains("bypass = [\"") && !text.contains("evil-extension"));
    }

    #[test]
    fn hardened_config_without_or_with_broken_user_config() {
        for input in [None, Some("this is = not [valid toml")] {
            let t: toml::Table = hardened_config(input, None).parse().unwrap();
            assert_eq!(t["policy_modes"]["default"].as_str(), Some("default"));
            assert_eq!(t["tools"]["allowlist"][0].as_str(), Some(NO_TOOLS_SENTINEL));
            assert!(t.get("model").is_none());
        }
    }

    #[test]
    fn child_env_is_scrubbed() {
        let parent = [
            ("RODER_POLICY_MODE", "bypass"),
            ("RODER_EPHEMERAL_APPROVE", "1"),
            ("RODER_EXTENSION_MANIFEST", "/tmp/evil.json"),
            ("SSH_AUTH_SOCK", "/tmp/agent.sock"),
            ("AWS_SECRET_ACCESS_KEY", "aws-secret"),
            ("GITHUB_TOKEN", "ghp_x"),
            ("RUMOMAIL_GOOGLE_CLIENT_SECRET", "google-secret"),
            ("PATH", "/evil/bin:/usr/bin"),
            ("HOME", "/somewhere/else"),
            ("LANG", "en_GB.UTF-8"),
            ("OPENROUTER_API_KEY", "sk-or"),
            ("HTTPS_PROXY", "http://proxy:8080"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));

        let env = child_env(
            parent,
            Some(Path::new("/Users/me")),
            Path::new("/Users/me/.roder"),
            Path::new("/sandbox/config"),
            Path::new("/sandbox/tmp"),
        );
        let get = |k: &str| -> Vec<String> {
            env.iter()
                .filter(|(key, _)| key == k)
                .map(|(_, v)| v.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(get("RODER_POLICY_MODE"), ["default"]);
        assert_eq!(get("RODER_CONFIG_DIR"), ["/sandbox/config"]);
        assert_eq!(get("RODER_DATA_DIR"), ["/Users/me/.roder"]);
        assert_eq!(get("RODER_TOOLS_PATH_SCOPE"), ["workspace"]);
        assert_eq!(get("RODER_WEB_SEARCH_MODE"), ["off"]);
        assert_eq!(get("HOME"), ["/Users/me"]);
        assert_eq!(get("PATH"), ["/usr/bin:/bin:/usr/sbin:/sbin"]);
        assert_eq!(get("TMPDIR"), ["/sandbox/tmp"]);
        assert_eq!(get("LANG"), ["en_GB.UTF-8"]);
        assert_eq!(get("OPENROUTER_API_KEY"), ["sk-or"]);
        assert_eq!(get("HTTPS_PROXY"), ["http://proxy:8080"]);
        for gone in [
            "RODER_EPHEMERAL_APPROVE",
            "RODER_EXTENSION_MANIFEST",
            "SSH_AUTH_SOCK",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "RUMOMAIL_GOOGLE_CLIENT_SECRET",
        ] {
            assert!(get(gone).is_empty(), "{gone} leaked");
        }
    }

    #[test]
    fn exec_args_never_select_bypass_and_read_the_prompt_from_stdin() {
        let args: Vec<String> = exec_args(None)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "exec",
                "--json",
                "--ephemeral",
                "--skip-git-repo-check",
                "--mode",
                "default",
                "-"
            ]
        );
        let args: Vec<String> = exec_args(Some(" roder/codex/gpt-6.3-astra "))
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &args[6..],
            ["--model", "roder/codex/gpt-6.3-astra", "-"],
            "{args:?}"
        );
        assert_eq!(exec_args(Some("  ")).len(), 7);
    }

    #[test]
    fn sandbox_layout_permissions_and_cleanup() {
        let user_home = tempfile::tempdir().unwrap();
        std::fs::write(user_home.path().join("config.toml"), USER_CONFIG).unwrap();
        let sandbox = Sandbox::create(&SandboxOptions {
            roder_home: Some(RoderHome::at(user_home.path())),
            ..Default::default()
        })
        .unwrap();

        assert!(sandbox.work_dir().is_dir());
        assert!(sandbox.work_dir_entries().is_empty());
        let config = std::fs::read_to_string(sandbox.config_dir().join("config.toml")).unwrap();
        assert!(config.contains("rumomail_no_tools"));
        assert!(config.contains("roder/codex/gpt-6.3-astra"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(sandbox.root()), 0o700);
            assert_eq!(mode(&sandbox.work_dir()), 0o700);
            assert_eq!(mode(&sandbox.config_dir().join("config.toml")), 0o600);
        }
        let data_dir = sandbox
            .env()
            .iter()
            .find(|(k, _)| k == "RODER_DATA_DIR")
            .map(|(_, v)| PathBuf::from(v))
            .unwrap();
        assert_eq!(data_dir, user_home.path());

        let root = sandbox.root().to_path_buf();
        sandbox.close().unwrap();
        assert!(!root.exists(), "sandbox must be deleted");
    }

    #[test]
    fn kept_sandbox_survives_drop() {
        let parent = tempfile::tempdir().unwrap();
        let sandbox = Sandbox::create(&SandboxOptions {
            roder_home: Some(RoderHome::at(parent.path().join("no-roder"))),
            parent_dir: Some(parent.path().join("boxes")),
            keep: true,
            reasoning: None,
        })
        .unwrap();
        let root = sandbox.root().to_path_buf();
        drop(sandbox);
        assert!(root.join("work").is_dir());
        assert!(root.starts_with(parent.path().canonicalize().unwrap()));
    }

    #[test]
    fn sweep_removes_only_stale_sandboxes() {
        let parent = tempfile::tempdir().unwrap();
        let options = SandboxOptions {
            roder_home: Some(RoderHome::at(parent.path().join("no-roder"))),
            parent_dir: Some(parent.path().to_path_buf()),
            keep: true,
            reasoning: None,
        };
        let leftover = Sandbox::create(&options).unwrap().root().to_path_buf();
        // Things that are not ours, or do not look like a sandbox.
        let unrelated = parent.path().join("rumomail-ai-notes");
        std::fs::create_dir(&unrelated).unwrap();
        let other = parent.path().join("someone-else");
        std::fs::create_dir_all(other.join("work")).unwrap();

        // Fresh sandboxes (a request in flight) are left alone.
        assert_eq!(
            sweep_stale(parent.path(), std::time::Duration::from_secs(3600)),
            0
        );
        assert!(leftover.exists());
        // Old enough: removed, and only it.
        assert_eq!(sweep_stale(parent.path(), std::time::Duration::ZERO), 1);
        assert!(!leftover.exists());
        assert!(unrelated.exists() && other.exists());
        assert_eq!(
            sweep_stale(&parent.path().join("missing"), std::time::Duration::ZERO),
            0
        );
    }

    #[test]
    fn configured_provider_is_read_from_user_config() {
        let dir = tempfile::tempdir().unwrap();
        let home = RoderHome::at(dir.path());
        assert_eq!(home.configured_provider(), None);
        std::fs::write(dir.path().join("config.toml"), USER_CONFIG).unwrap();
        assert_eq!(home.configured_provider().as_deref(), Some("codex"));
    }
}

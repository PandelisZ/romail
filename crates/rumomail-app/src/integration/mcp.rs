//! The built-in MCP server, hosted by the app (`ARCHITECTURE.md` §15).
//!
//! [`AppMcpHost`] hands the server the *same* service facade the windows
//! use, so an agent's changes go through the same store and outbox and show
//! up live in the UI. [`McpRuntime`] starts and stops the listener as the
//! `[mcp]` settings change; permissions (read-only, per-action policies) are
//! re-read from the live configuration on every request.
//!
//! **Canvas profile** (round 4, `docs/CANVAS.md` section 3): the canvas
//! engine mints its own bearer tokens; [`AppMcpHost::canvas_principal`] and
//! [`AppMcpHost::canvas_tools`] delegate to the installed engine. The server
//! runs whenever the user's MCP server is on **or** the Canvas is on; with
//! only the Canvas on it listens on a free loopback port and refuses every
//! other client (the user's token is checked against `enabled`, which stays
//! false).

use super::SharedConfig;
use parking_lot::{Mutex, RwLock};
use rumomail_canvas::Canvas;
use rumomail_core::Result;
use rumomail_core::canvas::{CanvasPrincipal, CanvasToolHost};
use rumomail_core::mcp::{
    ConfirmationBroker, McpConfig, McpEvent, McpHost, McpServerStatus, SecretStore,
};
use rumomail_core::otp::OneTimeCodeScanner;
use rumomail_core::service::MailService;
use rumomail_mcp::McpServer;
use std::path::PathBuf;
use std::sync::Arc;

pub struct AppMcpHost {
    service: Arc<dyn MailService>,
    config: SharedConfig,
    secrets: Arc<dyn SecretStore>,
    broker: Arc<ConfirmationBroker>,
    scanner: Arc<dyn OneTimeCodeScanner>,
    /// The canvas engine, once it is open.
    canvas: RwLock<Option<Arc<dyn Canvas>>>,
    /// The stand-in token while the user's server is off.
    closed_token: std::sync::OnceLock<String>,
    /// The local activity log (agents' actions are recorded as theirs).
    activity: RwLock<Option<Arc<dyn rumomail_core::learn::ActivitySink>>>,
}

impl AppMcpHost {
    /// The engine while the Canvas is switched on.
    fn live_canvas(&self) -> Option<Arc<dyn Canvas>> {
        let canvas = self.canvas.read().clone()?;
        self.config.read().canvas.enabled.then_some(canvas)
    }
}

impl McpHost for AppMcpHost {
    fn service(&self) -> Arc<dyn MailService> {
        self.service.clone()
    }

    fn config(&self) -> McpConfig {
        self.config.read().mcp.clone()
    }

    fn bearer_token(&self) -> Result<String> {
        if !self.config.read().mcp.enabled {
            // Serving the canvas alone: no external client is let in, so
            // the user's token is neither needed nor created (the Keychain
            // is not touched). A random in-memory value nobody knows stands
            // in for it.
            return Ok(self
                .closed_token
                .get_or_init(rumomail_mcp::token::generate_token)
                .clone());
        }
        rumomail_mcp::token::load_or_create_token(self.secrets.as_ref())
    }

    fn confirmations(&self) -> Arc<ConfirmationBroker> {
        self.broker.clone()
    }

    fn code_scanner(&self) -> Option<Arc<dyn OneTimeCodeScanner>> {
        Some(self.scanner.clone())
    }

    fn canvas_principal(&self, presented_token: &str) -> Option<CanvasPrincipal> {
        self.live_canvas()?.principal_for_token(presented_token)
    }

    fn canvas_tools(&self) -> Option<Arc<dyn CanvasToolHost>> {
        Some(self.live_canvas()?.tool_host())
    }

    fn activity_sink(&self) -> Option<Arc<dyn rumomail_core::learn::ActivitySink>> {
        self.activity.read().clone()
    }
}

struct Running {
    server: McpServer,
    port: u16,
}

pub struct McpRuntime {
    host: Arc<AppMcpHost>,
    running: Mutex<Option<Running>>,
    status: Mutex<McpServerStatus>,
}

impl McpRuntime {
    pub fn new(
        service: Arc<dyn MailService>,
        config: SharedConfig,
        secrets: Arc<dyn SecretStore>,
        scanner: Arc<dyn OneTimeCodeScanner>,
    ) -> Self {
        Self {
            host: Arc::new(AppMcpHost {
                service,
                config,
                secrets,
                closed_token: std::sync::OnceLock::new(),
                broker: Arc::new(ConfirmationBroker::new()),
                scanner,
                canvas: RwLock::new(None),
                activity: RwLock::new(None),
            }),
            running: Mutex::new(None),
            status: Mutex::new(McpServerStatus::Stopped),
        }
    }

    /// Record agents' mail actions in the local activity log.
    pub fn set_activity_sink(&self, sink: Option<Arc<dyn rumomail_core::learn::ActivitySink>>) {
        *self.host.activity.write() = sink;
    }

    /// Serve (or stop serving) the canvas agent's tokens. Call
    /// [`Self::apply`] afterwards: the listener runs for the canvas too.
    pub fn set_canvas(&self, canvas: Option<Arc<dyn Canvas>>) {
        *self.host.canvas.write() = canvas;
    }

    /// Whether the listener has to run for the canvas agent alone. It starts
    /// before the engine opens (the engine is given its address), and
    /// refuses canvas calls until [`McpRuntime::set_canvas`] (no principal).
    fn canvas_only(&self) -> bool {
        let config = self.host.config.read();
        !config.mcp.enabled && config.canvas.enabled
    }

    /// Confirmation requests, status changes and audit notices for the UI.
    pub fn broker(&self) -> Arc<ConfirmationBroker> {
        self.host.broker.clone()
    }

    pub fn status(&self) -> McpServerStatus {
        self.status.lock().clone()
    }

    /// The port actually bound (differs from the configured one when that
    /// was 0, as in tests).
    pub fn port(&self) -> Option<u16> {
        self.running.lock().as_ref().map(|running| running.port)
    }

    /// Where the canvas agent reaches the server, while it listens.
    pub fn local_url(&self) -> Option<String> {
        self.port().map(|port| {
            format!(
                "http://{}:{port}{}",
                rumomail_core::mcp::MCP_BIND_ADDR,
                rumomail_core::mcp::MCP_HTTP_PATH
            )
        })
    }

    pub fn url(&self) -> String {
        match self.port() {
            Some(port) => format!(
                "http://{}:{port}{}",
                rumomail_core::mcp::MCP_BIND_ADDR,
                rumomail_core::mcp::MCP_HTTP_PATH
            ),
            None => self.host.config().endpoint_url(),
        }
    }

    /// Blocking (Keychain). Creates the token on first use.
    pub fn token(&self) -> Result<String> {
        self.host.bearer_token()
    }

    /// Blocking. Existing clients stop working until reconfigured.
    pub fn regenerate_token(&self) -> Result<String> {
        rumomail_mcp::token::regenerate_token(self.host.secrets.as_ref())
    }

    /// Bring the listener in line with the configuration: start it when the
    /// server is enabled, stop it when disabled, rebind when the port moved.
    /// Blocking (binds a socket, may touch the Keychain); call off the UI
    /// thread.
    pub fn apply(&self) {
        let config = self.host.config();
        let canvas_only = self.canvas_only();
        let mut running = self.running.lock();
        let wanted = config.enabled || canvas_only;
        // Only for the canvas: any free port, so it never competes with the
        // port the user chose (or another RumoMail) for nothing.
        let port = if config.enabled { config.port } else { 0 };
        let rebind = running
            .as_ref()
            .is_some_and(|r| port != 0 && r.port != port);
        if (!wanted || rebind)
            && let Some(mut old) = running.take()
        {
            old.server.stop();
            self.set_status(McpServerStatus::Stopped);
        }
        if wanted && running.is_none() {
            // The token must exist before the first request is checked. Only
            // the user's server needs it (Keychain): serving the canvas alone
            // refuses every external client and never creates one.
            if config.enabled
                && let Err(error) = self.host.bearer_token()
            {
                self.set_status(McpServerStatus::Failed {
                    message: format!("The access token could not be stored: {error}"),
                });
                return;
            }
            match McpServer::start_on_port(self.host.clone(), port) {
                Ok(server) => {
                    let port = server.port();
                    *running = Some(Running { server, port });
                    // Settings reports the user's server, not the canvas's.
                    if config.enabled {
                        self.set_status(McpServerStatus::Listening { port });
                    }
                }
                Err(error) if config.enabled => self.set_status(McpServerStatus::Failed {
                    message: error.to_string(),
                }),
                Err(error) => {
                    tracing::warn!(%error, "canvas: the MCP listener could not start");
                }
            }
        }
        if !config.enabled && running.is_some() {
            // Serving the canvas only: the user's server is off.
            self.set_status(McpServerStatus::Stopped);
        }
    }

    pub fn stop(&self) {
        if let Some(mut old) = self.running.lock().take() {
            old.server.stop();
            self.set_status(McpServerStatus::Stopped);
        }
    }

    fn set_status(&self, status: McpServerStatus) {
        let mut current = self.status.lock();
        if *current != status {
            *current = status.clone();
            self.host.broker.publish(McpEvent::StatusChanged { status });
        }
    }

    /// Ready-to-paste client configuration for Settings: `(title, text)`.
    pub fn snippets(&self, token: &str) -> Vec<(String, String)> {
        let bridge = bridge_path();
        rumomail_mcp::client_snippets(&self.url(), token, &bridge.to_string_lossy())
            .into_iter()
            .map(|snippet| (snippet.title.to_owned(), snippet.text))
            .collect()
    }
}

/// Where the `rumomail-mcp` stdio bridge lives: next to this executable (in the
/// bundle: `RumoMail.app/Contents/MacOS/rumomail-mcp`; in a build tree:
/// `target/<profile>/rumomail-mcp`).
pub fn bridge_path() -> PathBuf {
    let name = format!("rumomail-mcp{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(&name)))
        .unwrap_or_else(|| PathBuf::from(name))
}

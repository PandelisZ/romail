//! The built-in MCP server, hosted by the app (`ARCHITECTURE.md` §15).
//!
//! [`AppMcpHost`] hands the server the *same* service facade the windows
//! use, so an agent's changes go through the same store and outbox and show
//! up live in the UI. [`McpRuntime`] starts and stops the listener as the
//! `[mcp]` settings change; permissions (read-only, per-action policies) are
//! re-read from the live configuration on every request.

use super::SharedConfig;
use parking_lot::Mutex;
use romail_core::Result;
use romail_core::mcp::{
    ConfirmationBroker, McpConfig, McpEvent, McpHost, McpServerStatus, SecretStore,
};
use romail_core::otp::OneTimeCodeScanner;
use romail_core::service::MailService;
use romail_mcp::McpServer;
use std::path::PathBuf;
use std::sync::Arc;

pub struct AppMcpHost {
    service: Arc<dyn MailService>,
    config: SharedConfig,
    secrets: Arc<dyn SecretStore>,
    broker: Arc<ConfirmationBroker>,
    scanner: Arc<dyn OneTimeCodeScanner>,
}

impl McpHost for AppMcpHost {
    fn service(&self) -> Arc<dyn MailService> {
        self.service.clone()
    }

    fn config(&self) -> McpConfig {
        self.config.read().mcp.clone()
    }

    fn bearer_token(&self) -> Result<String> {
        romail_mcp::token::load_or_create_token(self.secrets.as_ref())
    }

    fn confirmations(&self) -> Arc<ConfirmationBroker> {
        self.broker.clone()
    }

    fn code_scanner(&self) -> Option<Arc<dyn OneTimeCodeScanner>> {
        Some(self.scanner.clone())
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
                broker: Arc::new(ConfirmationBroker::new()),
                scanner,
            }),
            running: Mutex::new(None),
            status: Mutex::new(McpServerStatus::Stopped),
        }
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

    pub fn url(&self) -> String {
        match self.port() {
            Some(port) => format!(
                "http://{}:{port}{}",
                romail_core::mcp::MCP_BIND_ADDR,
                romail_core::mcp::MCP_HTTP_PATH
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
        romail_mcp::token::regenerate_token(self.host.secrets.as_ref())
    }

    /// Bring the listener in line with the configuration: start it when the
    /// server is enabled, stop it when disabled, rebind when the port moved.
    /// Blocking (binds a socket, may touch the Keychain); call off the UI
    /// thread.
    pub fn apply(&self) {
        let config = self.host.config();
        let mut running = self.running.lock();
        let wanted = config.enabled;
        let rebind = running
            .as_ref()
            .is_some_and(|r| config.port != 0 && r.port != config.port);
        if (!wanted || rebind)
            && let Some(mut old) = running.take()
        {
            old.server.stop();
            self.set_status(McpServerStatus::Stopped);
        }
        if wanted && running.is_none() {
            // The token must exist before the first request is checked.
            if let Err(error) = self.host.bearer_token() {
                self.set_status(McpServerStatus::Failed {
                    message: format!("The access token could not be stored: {error}"),
                });
                return;
            }
            match McpServer::start(self.host.clone()) {
                Ok(server) => {
                    let port = server.port();
                    *running = Some(Running { server, port });
                    self.set_status(McpServerStatus::Listening { port });
                }
                Err(error) => self.set_status(McpServerStatus::Failed {
                    message: error.to_string(),
                }),
            }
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
        romail_mcp::client_snippets(&self.url(), token, &bridge.to_string_lossy())
            .into_iter()
            .map(|snippet| (snippet.title.to_owned(), snippet.text))
            .collect()
    }
}

/// Where the `romail-mcp` stdio bridge lives: next to this executable (in the
/// bundle: `Romail.app/Contents/MacOS/romail-mcp`; in a build tree:
/// `target/<profile>/romail-mcp`).
pub fn bridge_path() -> PathBuf {
    let name = format!("romail-mcp{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(&name)))
        .unwrap_or_else(|| PathBuf::from(name))
}

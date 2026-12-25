//! Shared test rig: a fake mailbox, a test MCP server standing in for the
//! canvas profile, a scripted fake Roder app-server, and the engine wired
//! to them exactly as the app wires the real ones.

#![allow(dead_code)]

pub mod fake_roder;
pub mod mail;
pub mod mcp;

use fake_roder::FakeRoder;
use mail::{FakeMail, FakeService};
use mcp::TestMcp;
use rumomail_ai::RoderHome;
use rumomail_canvas::agent::roder::{RoderAppServer, RoderLaunch};
use rumomail_canvas::engine::{
    CanvasDeps, CanvasPaths, EngineOptions, McpEndpoint, RunInfo, SystemClock,
};
use rumomail_canvas::store::SqliteCanvasStore;
use rumomail_canvas::{Canvas, CanvasEngine, CanvasEvent, DocId, RunId, RunState};
use rumomail_core::canvas::CanvasConfig;
use rumomail_core::config::AiConfig;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct RigOptions {
    pub signed_in: bool,
    pub mcp: bool,
    pub config: CanvasConfig,
    /// Run Roder under `sandbox-exec`, protecting the rig's data dir.
    pub sandbox: bool,
    pub idle_stop: Duration,
    /// Use this Roder instead of the fake (the live test).
    pub real_roder: Option<PathBuf>,
}

impl Default for RigOptions {
    fn default() -> Self {
        RigOptions {
            signed_in: true,
            mcp: true,
            config: CanvasConfig::default(),
            sandbox: false,
            idle_stop: Duration::from_secs(600),
            real_roder: None,
        }
    }
}

pub struct Rig {
    pub engine: Arc<CanvasEngine>,
    pub runtime: Arc<RoderAppServer>,
    pub events: async_channel::Receiver<CanvasEvent>,
    pub mail: Arc<FakeMail>,
    pub mcp: Option<TestMcp>,
    pub fake: FakeRoder,
    pub paths: CanvasPaths,
    pub data: PathBuf,
    // Last: removed after everything above is dropped.
    pub tmp: tempfile::TempDir,
}

impl Rig {
    pub fn new(scenario: Value, options: RigOptions) -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let data = root.join("data");
        let paths = CanvasPaths {
            database: data.join("canvas").join("canvas.db"),
            workspaces: data.join("canvas").join("workspaces"),
            runtime: data.join("canvas").join("runtime"),
        };
        // The user's Roder directory (sign-in, model choice).
        let roder_home = root.join("roder-home");
        std::fs::create_dir_all(&roder_home).unwrap();
        std::fs::write(
            roder_home.join("config.toml"),
            "provider = \"codex\"\nmodel = \"roder/codex/test-model\"\nreasoning = \"none\"\n[policy_modes]\ndefault = \"bypass\"\n",
        )
        .unwrap();
        // Something secret-looking in RumoMail's data dir (the mail cache).
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("romail.db"), "mail cache: password=hunter2").unwrap();

        let fake = FakeRoder::new(&root, scenario, options.signed_in);
        let mail = FakeMail::demo();
        let mcp = options.mcp.then(|| TestMcp::start(mail.clone()));
        let live = options.real_roder.is_some();
        let runtime = Arc::new(RoderAppServer::new(RoderLaunch {
            roder: Some(options.real_roder.clone().unwrap_or(fake.binary.clone())),
            ai: AiConfig::default(),
            root: paths.workspaces.clone(),
            runtime_dir: paths.runtime.clone(),
            roder_home: if live {
                None
            } else {
                Some(RoderHome::at(&roder_home))
            },
            web_search: options.config.web_search,
            mcp: mcp.as_ref().map(|m| McpEndpoint {
                url: m.url.clone(),
                bridge: None,
            }),
            protected: if options.sandbox {
                vec![data.clone()]
            } else {
                Vec::new()
            },
        }));
        let store = Arc::new(SqliteCanvasStore::open(&paths.database).unwrap());
        let engine = Arc::new(
            CanvasEngine::open_with(
                paths.clone(),
                options.config.clone(),
                CanvasDeps {
                    service: Arc::new(FakeService(mail.clone())),
                    code_scanner: None,
                    ai: AiConfig::default(),
                    mcp: None,
                },
                store,
                runtime.clone(),
                EngineOptions {
                    schedule: false,
                    idle_stop: options.idle_stop,
                    clock: Arc::new(SystemClock),
                    ..EngineOptions::default()
                },
            )
            .unwrap(),
        );
        if let Some(m) = &mcp {
            m.attach(engine.clone());
        }
        let events = engine.subscribe();
        Rig {
            engine,
            runtime,
            events,
            mail,
            mcp,
            fake,
            paths,
            data,
            tmp,
        }
    }

    pub fn wait_run(&self, doc: &DocId, run: &RunId, secs: u64) -> RunInfo {
        let until = Instant::now() + Duration::from_secs(secs);
        loop {
            let info = self
                .engine
                .runs(doc)
                .unwrap()
                .into_iter()
                .find(|r| &r.id == run)
                .expect("run is stored");
            if matches!(
                info.state,
                RunState::Done | RunState::Failed | RunState::Cancelled
            ) {
                return info;
            }
            assert!(Instant::now() < until, "run did not finish: {info:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn drain_events(&self) -> Vec<CanvasEvent> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            out.push(e);
        }
        out
    }

    pub fn workspace(&self, doc: &DocId) -> PathBuf {
        rumomail_canvas::workspace::workspace_dir(&self.paths.workspaces, doc).unwrap()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.engine.shutdown();
        // The worker stops the app-server; give it a moment so no fake
        // process outlives the test.
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until && agent_processes(&self.fake.dir) > 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Live fake app-server processes of this rig (by their marker directory in
/// the environment): used to check nothing is left running.
pub fn agent_processes(fake_dir: &Path) -> usize {
    // `-E`: show each process's environment, where the fake's marker dir is.
    let out = std::process::Command::new("/bin/ps")
        .args(["-E", "-ww", "-o", "pid=,command="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let marker = format!("FAKE_RODER_DIR={}", fake_dir.display());
    out.lines()
        .filter(|l| l.contains("fake_roder_entry") && l.contains(&marker))
        .count()
}

/// A canvas_emit step.
pub fn emit(ops: Value) -> Value {
    serde_json::json!({"mcp": {"tool": "canvas_emit", "args": {"ops": ops}}})
}

/// Wait until `f` holds, up to `secs`.
pub fn eventually(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

//! Application bootstrap. Owner: shell.
//!
//! Startup order matters for perceived speed: the window opens first and
//! paints immediately; accounts, labels and threads are read on background
//! threads and appear when they arrive.
//!
//! ```text
//! main -> LaunchOptions -> run()
//!           load ui-state.json (tiny, needed for the window bounds)
//!           Application::with_assets(Assets).run(|cx| {
//!               persist::install .. init(options, cx) .. open_main_window
//!           })
//! ```
//!
//! [`init`] is everything that does not need a window; tests call it on a
//! `TestAppContext` and then build a `Shell` themselves.

use crate::integration::{
    self,
    backend::{Backend, BackendParts, DemoOptions},
};
use crate::keymap::{self, Quit};
use crate::persist::{self, UiState};
use crate::state::{AppState, Services};
use crate::theme::{Theme, ThemeMode};
use crate::ui::components::icon::Assets;
use crate::ui::components::toast::ToastStack;
use crate::ui::shell::Shell;
use crate::ui::text_input;
use gpui::{
    App, AppContext as _, Bounds, Keystroke, Pixels, QuitMode, Task, TitlebarOptions, WindowBounds,
    WindowHandle, WindowOptions, point, px, size,
};
use rumomail_core::config::{AppConfig, Paths};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub const USAGE: &str = "\
Usage: rumomail [OPTIONS]

Options:
  --demo                 Run against a built-in mock Gmail server with sample
                         accounts (nothing leaves this machine)
  --demo-threads <N>     Conversations per demo account (default 300; also
                         RUMOMAIL_DEMO_THREADS)
  --demo-code-after <S>  In demo mode, deliver a sign-in code mail S seconds
                         after start-up (shows the one-time-code popup)
  --demo-first-run       Demo mode from the very start: the welcome screen, then
                         the sample accounts once an account is added
  --mcp                  Turn the built-in MCP server on for this run
  --data-dir <DIR>       Store the database, attachments and UI state in DIR
  --light | --dark       Force light or dark appearance (default: follow system)
  --theme <NAME>         Select a colour theme (default, paper, nord, forest,
                         rose-pine, or a custom theme from themes/)
  --window-size <WxH>    Open the window at this size, e.g. 1440x900
  --keys <KEYSTROKES>    After start-up, type these keystrokes (GPUI syntax,
                         space separated, e.g. \"j j enter\"); `hold-cmd`
                         holds ⌘ until the shortcut badges show
  --perf                 Show the frame-time overlay
  --perf-report <SECS>   Move through the list for SECS seconds from the moment
                         the window opens (so during the first sync and the
                         download of older mail), print the frame build times
                         and quit
  --offline              Open the cached mail only: no sync, no MCP server
  --startup-trace        Print how long each start-up stage took, up to the
                         first painted page of mail (also RUMOMAIL_STARTUP_TRACE=1);
                         --startup-trace=exit quits once it is printed
  --screenshot <PATH>    Render the window to a PNG at PATH, then quit
                         (needs a build with `--features screenshot`)
  -h, --help             Show this help

A rumomail:// link given as an argument is opened once the window is up.

Configuration: ~/Library/Application Support/Romail/config.toml
Environment:   RUMOMAIL_GOOGLE_CLIENT_ID, RUMOMAIL_GOOGLE_CLIENT_SECRET, RUMOMAIL_DATA_DIR,
               RUMOMAIL_DEMO_THREADS, RUMOMAIL_MCP_PORT, RUMOMAIL_LOG";

/// Smallest window the layout is designed for. Below about 1000 px the
/// shell shows fewer panes (`Shell::visible_panes`), down to one, and
/// overlays are limited to the window (`modal::modal_max_size`).
pub const MIN_WINDOW: (f32, f32) = (560., 400.);
/// Window size on first launch.
pub const DEFAULT_WINDOW: (f32, f32) = (1280., 800.);

/// Parsed command line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LaunchOptions {
    pub demo: bool,
    pub help: bool,
    pub data_dir: Option<PathBuf>,
    /// `Some(true)` = dark, `Some(false)` = light, `None` = follow the system.
    pub dark: Option<bool>,
    /// Colour theme id (`--theme <NAME>`): overrides saved/config theme name.
    pub theme: Option<String>,
    pub window_size: Option<(f32, f32)>,
    /// Keystrokes to type once the window is up (automation).
    pub keys: Vec<String>,
    pub perf: bool,
    pub screenshot: Option<PathBuf>,
    /// Conversations per demo account (`--demo-threads`).
    pub demo_threads: Option<usize>,
    /// Deliver a code mail this many seconds after start (`--demo-code-after`).
    pub demo_code_after: Option<u64>,
    /// The demo starts without accounts (`--demo-first-run`).
    pub demo_first_run: bool,
    /// Enable the MCP server for this run (`--mcp`).
    pub mcp: bool,
    /// `rumomail://` links given on the command line.
    pub links: Vec<String>,
    /// Measure frame build times for this many seconds, then quit
    /// (`--perf-report`).
    pub perf_report: Option<u64>,
    /// Do not start the sync workers or the MCP server (`--offline`).
    pub offline: bool,
    /// Print the start-up timings (`--startup-trace`); `Some(true)` = quit
    /// afterwards (`--startup-trace=exit`).
    pub startup_trace: Option<bool>,
}

fn parse_window_size(value: &str) -> Result<(f32, f32), String> {
    let parsed = value
        .split_once(['x', 'X'])
        .and_then(|(w, h)| Some((w.trim().parse::<f32>().ok()?, h.trim().parse::<f32>().ok()?)));
    match parsed {
        Some((w, h)) if w >= MIN_WINDOW.0 && h >= MIN_WINDOW.1 && w <= 10_000. && h <= 10_000. => {
            Ok((w, h))
        }
        Some(_) => Err(format!(
            "--window-size must be at least {}x{}",
            MIN_WINDOW.0, MIN_WINDOW.1
        )),
        None => Err(format!("--window-size expects WIDTHxHEIGHT, got `{value}`")),
    }
}

fn parse_keystroke(key: &str) -> Option<Keystroke> {
    Keystroke::parse_with_os(key, gpui::OperatingSystem::Mac).ok()
}

/// `--keys` token that holds ⌘ (Ctrl on Windows) until the hold-⌘ shortcut
/// badges are up, for screenshots of them.
const HOLD_PRIMARY: &str = "hold-cmd";
/// The `--keys` entry that waits a second.
const WAIT: &str = "wait";

fn parse_keys(value: &str) -> Result<Vec<String>, String> {
    value
        .split_whitespace()
        .map(|key| {
            (key == HOLD_PRIMARY)
                .then_some(())
                .or_else(|| parse_keystroke(key).map(|_| ()))
                .map(|()| key.to_owned())
                .ok_or_else(|| format!("--keys: `{key}` is not a keystroke"))
        })
        .collect()
}

impl LaunchOptions {
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut options = LaunchOptions::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            // `romail://`: links saved before the rename (Romail 0.2.x).
            if arg.starts_with("rumomail://") || arg.starts_with("romail://") {
                options.links.push(arg);
                continue;
            }
            // `--name value` and `--name=value` are both accepted.
            let (name, inline) = match arg.split_once('=') {
                Some((name, value)) if name.starts_with("--") => {
                    (name.to_owned(), Some(value.to_owned()))
                }
                _ => (arg.clone(), None),
            };
            let mut value = |what: &str| -> Result<String, String> {
                match inline.clone().or_else(|| args.next()) {
                    Some(value) if !value.is_empty() => Ok(value),
                    _ => Err(format!("{name} needs {what}")),
                }
            };
            match name.as_str() {
                "--data-dir" => options.data_dir = Some(PathBuf::from(value("a directory")?)),
                "--window-size" => {
                    options.window_size = Some(parse_window_size(&value("a size")?)?)
                }
                "--keys" => options.keys = parse_keys(&value("keystrokes")?)?,
                "--screenshot" => options.screenshot = Some(PathBuf::from(value("a file path")?)),
                "--demo-threads" => {
                    let text = value("a number")?;
                    options.demo_threads = Some(
                        text.parse::<usize>()
                            .ok()
                            .filter(|n| *n > 0)
                            .ok_or_else(|| {
                                format!("--demo-threads expects a number, got `{text}`")
                            })?,
                    );
                }
                "--demo-code-after" => {
                    let text = value("seconds")?;
                    options.demo_code_after =
                        Some(text.parse::<u64>().map_err(|_| {
                            format!("--demo-code-after expects seconds, got `{text}`")
                        })?);
                }
                "--startup-trace" if inline.as_deref() == Some("exit") => {
                    options.startup_trace = Some(true);
                }
                _ if inline.is_some() => return Err(format!("unknown argument `{arg}`")),
                "--startup-trace" => options.startup_trace = Some(false),
                "--offline" => options.offline = true,
                "--perf-report" => {
                    let text = value("a number of seconds")?;
                    options.perf_report = Some(text.parse().map_err(|_| {
                        format!("--perf-report expects a number of seconds, got `{text}`")
                    })?);
                }
                "--demo" => options.demo = true,
                "--demo-first-run" => {
                    options.demo = true;
                    options.demo_first_run = true;
                }
                "-h" | "--help" => options.help = true,
                "--dark" => options.dark = Some(true),
                "--light" => options.dark = Some(false),
                "--theme" => options.theme = Some(value("a theme name")?),
                "--perf" => options.perf = true,
                "--mcp" => options.mcp = true,
                _ => return Err(format!("unknown argument `{arg}`")),
            }
        }
        Ok(options)
    }

    /// Where this launch keeps its files, if a location can be determined.
    /// Demo data lives in its own sub-directory so it never mixes with a
    /// real mailbox.
    pub fn paths(&self) -> Option<Paths> {
        let base = match &self.data_dir {
            Some(dir) => Paths {
                data_dir: dir.clone(),
            },
            None => Paths::default_location().ok()?,
        };
        Some(if self.demo { base.demo() } else { base })
    }

    fn theme_mode(
        &self,
        saved: &UiState,
        config: Option<&rumomail_core::config::UiConfig>,
    ) -> ThemeMode {
        match self.dark {
            Some(true) => ThemeMode::Dark,
            Some(false) => ThemeMode::Light,
            None => saved
                .theme
                .as_deref()
                .or_else(|| config.map(|ui| ui.theme.as_str()))
                .map_or(ThemeMode::System, ThemeMode::from_config),
        }
    }

    fn theme_name<'a>(
        &'a self,
        saved: &'a UiState,
        config: Option<&'a rumomail_core::config::UiConfig>,
    ) -> &'a str {
        self.theme
            .as_deref()
            .or(saved.theme_name.as_deref())
            .or_else(|| config.and_then(|ui| ui.theme_name.as_deref()))
            .unwrap_or(crate::theme::DEFAULT_THEME_ID)
    }
}

/// Whether this binary can honour `--screenshot`.
pub const SCREENSHOT_SUPPORTED: bool = cfg!(feature = "screenshot");

/// Build the service stack for this launch: the SQLite cache, the Gmail
/// service, the assistant, the platform pipeline and the MCP runtime; for
/// `--demo` the same stack against an in-process mock Gmail server with its
/// own data directory. Opens the database but starts no network work: that
/// is [`Backend::start`], called once the window is on screen.
///
/// Must run on the main thread before the application starts (the
/// notification delegate is installed here).
pub fn open_backend(options: &LaunchOptions) -> rumomail_core::Result<Backend> {
    let events = Arc::new(rumomail_core::event::EventBus::new());
    let notifier = Arc::new(rumomail_platform::notifications::UserNotifier::new(
        events.clone(),
    ));
    open_backend_with(options, events, notifier)
}

fn open_backend_with(
    options: &LaunchOptions,
    events: Arc<rumomail_core::event::EventBus<rumomail_core::platform::PlatformEvent>>,
    notifier: Arc<dyn rumomail_core::platform::Notifier>,
) -> rumomail_core::Result<Backend> {
    let paths = options.paths().ok_or_else(|| {
        rumomail_core::Error::Config("cannot determine where to keep RumoMail's data".into())
    })?;
    let mut config = AppConfig::load_from(paths, rumomail_core::config::env::var)?;
    if options.mcp {
        config.mcp.enabled = true;
    }
    if options.demo {
        let demo = DemoOptions {
            threads: options.demo_threads,
            code_after: options.demo_code_after.map(Duration::from_secs),
            first_run: options.demo_first_run,
        };
        let mut backend = Backend::open_demo(config, &demo, move |cfg| {
            BackendParts::native_with(cfg, events, notifier)
        })?;
        // Automation needs the same canvas every time: the scripted one.
        let automation = options.screenshot.is_some()
            || options.perf_report.is_some()
            || !options.keys.is_empty()
            || options.startup_trace.is_some();
        backend.demo_canvas =
            integration::canvas::DemoCanvas::from_env(automation, rumomail_core::config::env::var);
        Ok(backend)
    } else {
        let parts = BackendParts::native_with(&config, events, notifier);
        Backend::open(config, parts)
    }
}

/// Start the GPUI application and block until it quits.
pub fn run(options: LaunchOptions) {
    init_logging();
    // Romail 0.2.x's preferences (Sparkle's schedule, ...), once, before
    // Sparkle starts. Not in the demo.
    if !options.demo {
        rumomail_platform::migrate::migrate_app_at_launch();
    }
    if let Some(quit) = options.startup_trace {
        crate::startup::enable(quit);
    }
    crate::startup::set_launching();
    // Install the notification delegate on the main thread before NSApplication
    // finishes launching, then open SQLite + prefetch the first page on a
    // background thread IN PARALLEL with the ~90 ms GPUI / AppKit startup.
    let platform_events = Arc::new(rumomail_core::event::EventBus::new());
    let notifier: Arc<dyn rumomail_core::platform::Notifier> = Arc::new(
        rumomail_platform::notifications::UserNotifier::new(platform_events.clone()),
    );
    let state_file = match options.screenshot {
        Some(_) => None,
        None => options
            .paths()
            .map(|paths| paths.data_dir.join(persist::FILE_NAME)),
    };
    let startup_handle = {
        let options = options.clone();
        let events = platform_events.clone();
        let state_file = state_file.clone();
        std::thread::Builder::new()
            .name("rumomail-startup".into())
            .spawn(move || {
                let saved = state_file.as_deref().map(UiState::load).unwrap_or_default();
                let backend = open_backend_with(&options, events, notifier).map(Arc::new)?;
                crate::startup::mark(crate::startup::BACKEND_OPEN);
                let services = backend.services();
                crate::startup::prefetch_now(
                    services.store,
                    services.service,
                    crate::ui::thread_list::PAGE_SIZE as u32,
                );
                Ok::<_, rumomail_core::Error>((backend, saved))
            })
            .expect("could not spawn startup thread")
    };

    // A2: closing the window keeps RumoMail running (sync, notifications,
    // the one-time-code popup, the canvas schedule); the Dock icon, a link
    // or a notification brings the window back, and cmd-q quits.
    let application = gpui_platform::application()
        .with_assets(Assets)
        .with_quit_mode(QuitMode::Explicit);
    {
        let reopen = options.clone();
        application.on_reopen(move |cx| reopen_main_window(&reopen, cx));
    }
    crate::startup::mark("gpui_created");
    // `rumomail://` links (widget rows, other apps) arrive here.
    let link_events = platform_events;
    application.on_open_urls(move |urls| {
        rumomail_platform::urls::dispatch(&urls, &link_events);
    });
    let mut startup_handle = Some(startup_handle);
    application.run(move |cx: &mut App| {
        crate::startup::mark(crate::startup::APP_READY);
        let (backend, saved) = match startup_handle
            .take()
            .expect("startup handle")
            .join()
            .expect("startup thread panicked")
        {
            Ok(ready) => ready,
            Err(error) => {
                eprintln!("rumomail: cannot start: {error}");
                std::process::exit(1);
            }
        };
        persist::install(state_file, saved, cx);
        AppState::install(backend.services(), cx);
        if !options.offline {
            crate::ui::canvas::expect(cx);
        }
        crate::startup::mark("state_installed");
        init(&options, cx);
        // Remote images of mail shown as designed (full HTML), with their
        // disk cache in the data directory.
        crate::ui::reader::designed::images::install_remote(
            Arc::new(crate::ui::reader::designed::images::RemoteImages::new(
                Some(backend.config().paths.mail_image_cache_dir()),
            )),
            cx,
        );
        crate::startup::mark("init_done");
        integration::ui::install_core(backend.clone(), cx);
        {
            let reopen = options.clone();
            integration::ui::set_reopen(move |cx| reopen_main_window(&reopen, cx), cx);
        }
        crate::startup::mark(crate::startup::APP_INIT);
        let first_frame = crate::startup::on_first_frame();
        let open = open_main_window(&options, cx);
        cx.spawn(async move |cx| match open.await {
            Ok(window) => {
                // Wait for the first frame to paint & present before running
                // AppKit menu bar setup (20-30 ms), avatars DB, observers,
                // Sparkle, learning, and background sync workers. Bounded so
                // an occluded window still finishes initializing.
                let fallback = cx.background_executor().timer(Duration::from_millis(250));
                futures::future::select(
                    std::pin::pin!(first_frame.recv()),
                    std::pin::pin!(fallback),
                )
                .await;
                let starting = backend.clone();
                let offline = options.offline;
                let started = std::thread::Builder::new()
                    .name("rumomail-start".into())
                    .spawn(move || {
                        if offline {
                            tracing::info!("--offline: showing the cache, nothing is synced");
                            return;
                        }
                        if let Err(error) = starting.start() {
                            tracing::error!(%error, "background services failed to start");
                        }
                    });
                if let Err(error) = started {
                    tracing::error!(%error, "could not start the background services");
                }
                cx.update(|cx| {
                    cx.activate(true);
                    install_menus(cx);
                    crate::theme::watch_system(cx);
                    integration::ui::install_deferred(cx);
                    crate::updates::install(&options, cx);
                    integration::ui::main_window_ready(window, cx);
                    let events = backend.pipeline.events().clone();
                    rumomail_platform::urls::dispatch(&options.links, &events);
                    integration::avatars::install(backend.clone(), cx);
                    install_canvas_when_ready(&backend, cx);
                    automate(&options, window, Some(backend.clone()), cx);
                })
            }
            Err(error) => {
                tracing::error!(%error, "could not open the main window");
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });
}

/// App-level setup shared by [`run`] and tests: theme, keymaps, state,
/// toasts, global actions, menus. Idempotent pieces that a test installed
/// beforehand (`AppState`, the UI-state store) are left alone.
pub fn init(options: &LaunchOptions, cx: &mut App) {
    let saved = persist::get(cx);
    let (ui_cfg, themes_dir) = cx
        .try_global::<AppState>()
        .map(|s| (Some(s.config.ui.clone()), Some(s.config.paths.themes_dir())))
        .unwrap_or((None, None));
    let mode = options.theme_mode(&saved, ui_cfg.as_ref());
    let theme_id = options.theme_name(&saved, ui_cfg.as_ref());
    let fonts = ui_cfg
        .as_ref()
        .map(crate::theme::FontOverrides::from_ui_config)
        .unwrap_or_default();
    let spec = Arc::new(
        crate::theme::load_theme_by_id(theme_id, themes_dir.as_deref())
            .unwrap_or_else(crate::theme::default_theme),
    );
    Theme::install(
        Theme::resolve_with_fonts(spec, mode, cx.window_appearance(), fonts),
        cx,
    );
    crate::startup::mark("theme_installed");
    keymap::bind_default_keys(cx);
    text_input::bind_keys(cx);
    crate::startup::mark("keys_bound");
    ToastStack::install(cx);
    if !cx.has_global::<AppState>() {
        // No backend was composed (tests): the in-memory sample provider.
        AppState::install(Services::sample(), cx);
    }
    cx.on_action(|_: &Quit, cx: &mut App| quit(cx));
    // However the app ends (menu, cmd-q, a signal), a one-time code must not
    // stay on the clipboard and the popup must not linger; the canvas agent
    // stops with the app.
    cx.on_app_quit(|cx| {
        let backend = integration::ui::backend(cx);
        async move {
            if let Some(backend) = backend {
                backend.pipeline.stop();
                if let Some(canvas) = backend.canvas() {
                    canvas.canvas().shutdown();
                }
            }
        }
    })
    .detach();
    if !crate::startup::launching() {
        install_menus(cx);
    }
}

/// How long cmd-q waits for queued changes (sends, archive, labels) to
/// reach the server before quitting anyway; the rest is sent at the next
/// launch.
pub const QUIT_FLUSH_BUDGET: Duration = Duration::from_secs(5);

/// cmd-q (A2): save the UI state, give the outbox a few seconds to deliver
/// what is queued (off the UI thread), then quit.
fn quit(cx: &mut App) {
    persist::flush(cx);
    let Some(backend) = integration::ui::backend(cx) else {
        cx.quit();
        return;
    };
    cx.spawn(async move |cx| {
        let flushed = cx
            .background_spawn(async move {
                use rumomail_core::service::MailService as _;
                backend.service.flush_before_quit(QUIT_FLUSH_BUDGET)
            })
            .await;
        if let Err(error) = flushed {
            tracing::warn!(%error, "quit: the outbox was not flushed");
        }
        cx.update(|cx| cx.quit());
    })
    .detach();
}

/// The Dock icon (or a link, a notification) with no window open: open the
/// main window again on the running app.
fn reopen_main_window(options: &LaunchOptions, cx: &mut App) {
    if let Some(window) = integration::ui::main_window(cx)
        && window
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }
    let open = open_main_window(options, cx);
    cx.spawn(async move |cx| {
        if let Ok(window) = open.await {
            cx.update(|cx| {
                cx.activate(true);
                integration::ui::main_window_ready(window, cx);
            });
        }
    })
    .detach();
}

/// Install the canvas in the UI once [`Backend::start`] has opened it.
fn install_canvas_when_ready(backend: &Arc<Backend>, cx: &mut App) {
    let ready = backend.canvas_ready();
    cx.spawn(async move |cx| {
        if let Ok(canvas) = ready.recv().await {
            cx.update(|cx| {
                crate::ui::canvas::install(canvas, cx);
                integration::ui::with_main_shell(cx, |shell, _, cx| shell.canvas_installed(cx));
            });
        }
    })
    .detach();
}

/// Build the menu bar. Costs 20 to 30 ms in AppKit, so at launch it waits
/// until the window is open ([`run`]); everywhere else `init` does it.
pub fn install_menus(cx: &mut App) {
    // app-items (A4): the menu description lives in `ui::help::menu`
    // (minimal change, reported to the integrator).
    crate::ui::help::menu::install(cx);
}

/// Saved bounds are only reused if they still land on a connected display
/// (the external monitor may be gone) and are not smaller than the minimum.
fn restored_bounds(saved: &UiState, cx: &App) -> Option<Bounds<Pixels>> {
    let window = saved.window?;
    if window.width < MIN_WINDOW.0 || window.height < MIN_WINDOW.1 {
        return None;
    }
    let bounds = Bounds::new(
        point(px(window.x), px(window.y)),
        size(px(window.width), px(window.height)),
    );
    // Enough of the title bar must be reachable to drag the window back.
    let grab = Bounds::new(bounds.origin, size(px(120.), px(40.)));
    cx.displays()
        .iter()
        .any(|display| display.bounds().intersects(&grab))
        .then_some(bounds)
}

pub fn main_window_options(options: &LaunchOptions, cx: &App) -> WindowOptions {
    let saved = persist::get(cx);
    let window_bounds = match options.window_size {
        Some((width, height)) => {
            WindowBounds::Windowed(Bounds::centered(None, size(px(width), px(height)), cx))
        }
        None => match restored_bounds(&saved, cx) {
            Some(bounds) if saved.fullscreen => WindowBounds::Fullscreen(bounds),
            Some(bounds) => WindowBounds::Windowed(bounds),
            None => WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(DEFAULT_WINDOW.0), px(DEFAULT_WINDOW.1)),
                cx,
            )),
        },
    };
    WindowOptions {
        window_bounds: Some(window_bounds),
        titlebar: Some(TitlebarOptions {
            title: Some("RumoMail".into()),
            // GPUI uses the system caption buttons on Windows. The unified
            // toolbar sits beneath that caption.
            appears_transparent: !cfg!(windows),
            traffic_light_position: Some(point(px(TRAFFIC_LIGHTS.0), px(TRAFFIC_LIGHTS.1))),
        }),
        window_min_size: Some(size(px(MIN_WINDOW.0), px(MIN_WINDOW.1))),
        // Blurred (a real behind-window `NSVisualEffectView` under the
        // content view) while the theme's glass is on; opaque under Reduce
        // Transparency. `Theme::apply` keeps it in step afterwards.
        window_background: Theme::get(cx).window_background(),
        ..Default::default()
    }
}

/// Where the traffic lights sit: vertically centred in the 44 px toolbar
/// (`Theme::titlebar_height`), inset like a system sidebar window.
pub const TRAFFIC_LIGHTS: (f32, f32) = (15., 15.);

fn open_main_window(
    options: &LaunchOptions,
    cx: &mut App,
) -> Task<anyhow::Result<WindowHandle<Shell>>> {
    // G1: adopt the system's appearance (dark/light, accent colour, Reduce
    // Transparency, Increase Contrast, Reduce Motion) before the window is
    // created, so it opens blurred or opaque as the theme needs, and keep
    // following it. A `--screenshot` run renders the scene without a
    // desktop behind it, so it stays solid.
    let ui = integration::ui::backend(cx).map(|backend| backend.config().ui);
    let (translucency, high_contrast) = match (&options.screenshot, ui) {
        (Some(_), ui) => (Some(false), ui.and_then(|ui| ui.high_contrast)),
        (None, Some(ui)) => (ui.translucency, ui.high_contrast),
        (None, None) => (None, None),
    };
    if crate::startup::launching() {
        crate::theme::apply_system_snapshot(translucency, high_contrast, cx);
    } else {
        crate::theme::follow_system(translucency, high_contrast, cx);
    }
    crate::startup::mark("system_theme_followed");
    let window_options = main_window_options(options, cx);
    crate::startup::mark(crate::startup::WINDOW_REQUESTED);
    cx.open_window(window_options, |window, cx| {
        crate::startup::mark(crate::startup::WINDOW_OPENED);
        window.on_window_should_close(cx, |_, cx| {
            persist::flush(cx);
            true
        });
        tracing::info!("main window opened");
        let shell = cx.new(|cx| Shell::new(window, cx));
        crate::startup::mark("shell_built");
        shell
    })
}

/// `--keys`, `--perf` and `--screenshot`: drive the window after start-up.
fn automate(
    options: &LaunchOptions,
    window: WindowHandle<Shell>,
    backend: Option<Arc<Backend>>,
    cx: &mut App,
) {
    let keys = options.keys.clone();
    let perf = options.perf;
    let screenshot = options.screenshot.clone();
    if let Some(seconds) = options.perf_report {
        perf_report(seconds, window, cx);
        return;
    }
    if keys.is_empty() && !perf && screenshot.is_none() {
        return;
    }
    // The untyped handle: updating through `WindowHandle<Shell>` would lease
    // the root view, and dispatching a key redraws it.
    let window: gpui::AnyWindowHandle = window.into();
    cx.spawn(async move |cx| {
        let executor = cx.background_executor().clone();
        let pause = |millis: u64| executor.timer(Duration::from_millis(millis));
        // Let the first data load and the first frames happen; with a
        // backend, also the sign-ins and the first sync (bounded).
        if let Some(backend) = backend {
            for _ in 0..600 {
                let probe = backend.clone();
                if cx.background_spawn(async move { probe.is_settled() }).await {
                    break;
                }
                pause(100).await;
            }
        }
        pause(700).await;
        if perf {
            window
                .update(cx, |_, window, cx| {
                    window.dispatch_action(Box::new(keymap::TogglePerfOverlay), cx);
                })
                .ok();
        }
        for key in keys {
            if key == HOLD_PRIMARY {
                use crate::ui::components::shortcut_hints;
                let primary = if cfg!(windows) {
                    gpui::Modifiers {
                        control: true,
                        ..Default::default()
                    }
                } else {
                    gpui::Modifiers::command()
                };
                // Start-up can still move focus and cancel a hold (the window
                // becoming key): hold again until the badges are up.
                for _ in 0..4 {
                    window
                        .update(cx, |_, window, cx| {
                            shortcut_hints::modifiers_changed(primary, window, cx);
                        })
                        .ok();
                    pause(shortcut_hints::HOLD.as_millis() as u64 + 300).await;
                    let up = window
                        .update(cx, |_, window, cx| shortcut_hints::visible(window, cx))
                        .unwrap_or(true);
                    if up {
                        break;
                    }
                }
                // A window the system is not showing frames for (covered,
                // another Space) would keep the frame from before the hold:
                // draw the badges once the fade is over.
                pause(300).await;
                window
                    .update(cx, |_, window, cx| window.draw(cx).clear(cx))
                    .ok();
                continue;
            }
            if key == WAIT {
                pause(1000).await;
                continue;
            }
            let Some(keystroke) = parse_keystroke(&keymap::platform_keys(&key)) else {
                continue;
            };
            window
                .update(cx, |_, window, cx| {
                    window.dispatch_keystroke(keystroke, cx);
                })
                .ok();
            pause(120).await;
        }
        if let Some(path) = screenshot {
            pause(600).await;
            let result = window
                .update(cx, |_, window, cx| capture(window, cx))
                .and_then(|image| image);
            let outcome = match result {
                Ok(image) => {
                    cx.background_spawn(async move { image.save(&path).map(|()| path) })
                        .await
                }
                Err(error) => Err(error),
            };
            match outcome {
                Ok(path) => println!("screenshot written to {}", path.display()),
                Err(error) => eprintln!("rumomail: screenshot failed: {error:#}"),
            }
            cx.update(|cx| cx.quit());
        }
    })
    .detach();
}

/// `--perf-report` with `RUMOMAIL_PERF_SCENARIO=canvas`: today's briefing
/// made long (sections of paragraphs, to-dos and bullets).
fn lengthen_briefing(canvas: &dyn rumomail_canvas::Canvas) {
    use rumomail_canvas::blocks::{Block, Span};
    use rumomail_canvas::doc::Position;
    let day = crate::ui::canvas::model::today();
    let Ok(doc) = canvas.briefing_doc(day) else {
        return;
    };
    let mut blocks = Vec::new();
    for n in 0..100 {
        blocks.push((
            None,
            Block::Heading {
                level: 2,
                text: vec![Span::plain(format!("Section {n}"))],
            },
        ));
        blocks.push((
            None,
            Block::Paragraph {
                text: vec![Span::plain(
                    "A longer paragraph of the briefing, the kind the agent writes when a \
                     conversation needs context: who asked, what is due and what was said.",
                )],
            },
        ));
        blocks.push((
            None,
            Block::Bullet {
                depth: 0,
                text: vec![Span::plain(format!("Point {n}"))],
            },
        ));
    }
    let _ = canvas.apply_user_ops(
        &doc.id,
        vec![rumomail_canvas::CanvasOp::Insert {
            position: Position::End,
            blocks,
        }],
    );
}

/// `--perf-report` with `RUMOMAIL_PERF_LABELS=N`: N user labels for the first
/// account, written to the store off the UI thread and then shown.
async fn add_perf_labels(count: usize, cx: &mut gpui::AsyncApp) {
    use rumomail_core::{LabelId, LabelKind, backend::RemoteLabel};
    let (store, mailbox) = cx.update(|cx| (AppState::store(cx), AppState::mailbox(cx)));
    // The accounts load off the UI thread: wait for them (up to 10 s).
    let mut account = None;
    for _ in 0..100 {
        account = mailbox.read_with(cx, |m, _| m.accounts().first().map(|a| a.id));
        if account.is_some() {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
    }
    let Some(account) = account else {
        eprintln!("rumomail: RUMOMAIL_PERF_LABELS: no account to add labels to");
        return;
    };
    cx.background_spawn(async move {
        for n in 0..count {
            let label = RemoteLabel {
                // `local:` ids survive the next label sync (`replace_labels`).
                id: LabelId::new(format!("local:perf-label-{n}")),
                name: format!("Project {n:04}"),
                kind: LabelKind::User,
                color: None,
                show_in_sidebar: true,
            };
            let _ = store.upsert_label(account, &label);
        }
    })
    .await;
    mailbox.update(cx, |mailbox, cx| mailbox.reload_labels(account, cx));
    println!("perf: {count} more labels for the first account");
}

/// `--perf-report`: with the overlay on (so every frame rebuilds the whole
/// window), move the cursor through the list for `seconds` while whatever
/// the backend is doing goes on, then print the distribution and quit.
fn perf_report(seconds: u64, window: WindowHandle<Shell>, cx: &mut App) {
    let any: gpui::AnyWindowHandle = window.into();
    cx.spawn(async move |cx| {
        let executor = cx.background_executor().clone();
        executor.timer(Duration::from_millis(300)).await;
        let monitor = window
            .update(cx, |shell, _, cx| {
                shell.set_perf_overlay_visible(true, cx);
                let monitor = shell.perf().clone();
                monitor.keep_everything();
                monitor
            })
            .ok();
        // `RUMOMAIL_PERF_LABELS=N`: give the first account N more user labels
        // first (the sidebar of a mailbox with hundreds of labels).
        let extra_labels = rumomail_core::config::env::var_result("RUMOMAIL_PERF_LABELS")
            .ok()
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or(0);
        if extra_labels > 0 {
            add_perf_labels(extra_labels, cx).await;
            executor.timer(Duration::from_millis(300)).await;
        }
        // `RUMOMAIL_PERF_SCENARIO`: what to exercise (default: the list).
        let scenario =
            rumomail_core::config::env::var_result("RUMOMAIL_PERF_SCENARIO").unwrap_or_default();
        let setup: &[&str] = match scenario.as_str() {
            // The Canvas on a long briefing (300 more blocks).
            "canvas" => {
                cx.update(|cx| {
                    if let Some(canvas) = crate::ui::canvas::canvas(cx) {
                        lengthen_briefing(canvas.as_ref());
                    }
                });
                &["g b"]
            }
            // Contacts: a picture on every row.
            "contacts" => &["g c"],
            _ => &[],
        };
        for keys in setup {
            for part in keys.split(' ') {
                if let Some(keystroke) = parse_keystroke(part) {
                    any.update(cx, |_, window, cx| {
                        window.dispatch_keystroke(keystroke, cx);
                    })
                    .ok();
                }
            }
            executor.timer(Duration::from_millis(300)).await;
        }
        let started = std::time::Instant::now();
        let mut step = 0u64;
        while started.elapsed() < Duration::from_secs(seconds) {
            let key = match (scenario.as_str(), step % 40) {
                // Open the palette, let its spring settle, close it.
                ("palette", n) if n % 2 == 0 => "cmd-k",
                ("palette", _) => "escape",
                // The sidebar and the assistant sliding out and back in.
                ("panes", n) if n % 4 < 2 => "cmd-ctrl-s",
                ("panes", _) => "cmd-j",
                // Down a long list (or document) and back up.
                ("canvas" | "contacts", 0..=24) => "j",
                ("canvas" | "contacts", _) => "k",
                // Mostly down, sometimes back up, now and then another list.
                (_, 30..=37) => "k",
                (_, 38) => "g s",
                (_, 39) => "g i",
                _ => "j",
            };
            for part in key.split(' ') {
                if let Some(keystroke) = parse_keystroke(part) {
                    any.update(cx, |_, window, cx| {
                        window.dispatch_keystroke(keystroke, cx);
                    })
                    .ok();
                }
            }
            step += 1;
            let pause = if matches!(scenario.as_str(), "palette" | "panes") {
                400
            } else {
                40
            };
            executor.timer(Duration::from_millis(pause)).await;
        }
        if let Some(monitor) = monitor {
            println!("frame build times, {seconds} s: {}", monitor.report());
        }
        cx.update(|cx| {
            persist::flush(cx);
            cx.quit();
        });
    })
    .detach();
}

/// A captured frame: tightly packed RGBA8.
pub struct Capture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Capture {
    /// Encode as PNG. Blocking; call on the background executor.
    #[cfg(feature = "screenshot")]
    pub fn save(&self, path: &std::path::Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        image::save_buffer_with_format(
            path,
            &self.rgba,
            self.width,
            self.height,
            image::ExtendedColorType::Rgba8,
            image::ImageFormat::Png,
        )?;
        Ok(())
    }

    #[cfg(not(feature = "screenshot"))]
    pub fn save(&self, _path: &std::path::Path) -> anyhow::Result<()> {
        anyhow::bail!("this build has no screenshot support")
    }
}

/// BGRA8 (what the renderer produces) to RGBA8, forcing the result opaque:
/// the window is opaque on screen, the offscreen target just has no backdrop.
pub fn bgra_to_rgba(bgra: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(bgra.len());
    for pixel in bgra.as_chunks::<4>().0 {
        rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
    }
    rgba
}

/// Render the window's current scene offscreen. No screen-recording
/// permission is involved: this reads GPUI's own frame, not the display.
#[cfg(feature = "screenshot")]
fn capture(window: &mut gpui::Window, _cx: &mut App) -> anyhow::Result<Capture> {
    let image = window.render_to_image()?;
    let size = image.size();
    Ok(Capture {
        width: u32::try_from(size.width.0)?,
        height: u32::try_from(size.height.0)?,
        rgba: bgra_to_rgba(image.as_bytes()),
    })
}

#[cfg(not(feature = "screenshot"))]
fn capture(_window: &mut gpui::Window, _cx: &mut App) -> anyhow::Result<Capture> {
    anyhow::bail!(
        "--screenshot needs a build with `--features screenshot` \
         (or capture the window with `screencapture`, see UI_GUIDE.md)"
    )
}

/// Third-party log targets that would print mail text or HTTP traffic below
/// `warn`.
pub const QUIET_LOG_TARGETS: [&str; 9] = [
    "html5ever",
    "markup5ever",
    "ureq",
    "ureq_proto",
    "rustls",
    "tiny_http",
    "selectors",
    "mail_parser",
    "rusqlite",
];

fn init_logging() {
    use tracing_subscriber::EnvFilter;
    let mut filter = rumomail_core::config::env::var("RUMOMAIL_LOG")
        .and_then(|spec| EnvFilter::try_new(spec).ok())
        .unwrap_or_else(|| EnvFilter::new("info"));
    // Libraries that log what passes through them at debug level (the HTML
    // parser prints mail text, the HTTP client prints requests) are capped
    // whatever RUMOMAIL_LOG says: mail content, one-time codes and tokens must
    // not reach the log.
    for target in QUIET_LOG_TARGETS {
        if let Ok(directive) = format!("{target}=warn").parse() {
            filter = filter.add_directive(directive);
        }
    }
    // `try_init` so a second call (tests) is harmless.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<LaunchOptions, String> {
        LaunchOptions::from_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses_flags() {
        assert_eq!(parse(&[]).unwrap(), LaunchOptions::default());
        let o = parse(&["--demo", "--data-dir", "/tmp/x", "--dark", "--perf"]).unwrap();
        assert!(o.demo && o.perf);
        assert_eq!(o.data_dir, Some(PathBuf::from("/tmp/x")));
        assert_eq!(o.dark, Some(true));
        assert_eq!(
            parse(&["--data-dir=/a b"]).unwrap().data_dir,
            Some(PathBuf::from("/a b"))
        );
        assert_eq!(parse(&["--light"]).unwrap().dark, Some(false));
        assert!(parse(&["-h"]).unwrap().help);
    }

    #[test]
    fn parses_automation_flags() {
        let o = parse(&[
            "--window-size",
            "1440x900",
            "--keys",
            "j j enter cmd-k",
            "--screenshot=/tmp/shot.png",
        ])
        .unwrap();
        assert_eq!(o.window_size, Some((1440., 900.)));
        assert_eq!(o.keys, vec!["j", "j", "enter", "cmd-k"]);
        assert_eq!(o.screenshot, Some(PathBuf::from("/tmp/shot.png")));
        assert_eq!(
            parse(&["--window-size=800X600"]).unwrap().window_size,
            Some((800., 600.))
        );
    }

    #[test]
    fn rejects_bad_arguments() {
        assert!(parse(&["--nope"]).unwrap_err().contains("--nope"));
        assert!(
            parse(&["--data-dir"])
                .unwrap_err()
                .contains("needs a directory")
        );
        assert!(parse(&["--data-dir="]).is_err());
        assert!(parse(&["--demo=1"]).unwrap_err().contains("--demo=1"));
        assert!(
            parse(&["--window-size", "big"])
                .unwrap_err()
                .contains("WIDTHxHEIGHT")
        );
        assert!(
            parse(&["--window-size", "100x100"])
                .unwrap_err()
                .contains("at least")
        );
        assert!(parse(&["--keys", "cmd-nonsense-key-"]).is_err());
        assert_eq!(parse(&["--keys", "hold-cmd"]).unwrap().keys, ["hold-cmd"]);
        assert!(parse(&["--screenshot"]).unwrap_err().contains("file path"));
    }

    #[test]
    fn demo_data_is_kept_apart_and_theme_precedence_holds() {
        let real = parse(&["--data-dir", "/tmp/rumomail-x"]).unwrap();
        let demo = parse(&["--data-dir", "/tmp/rumomail-x", "--demo"]).unwrap();
        assert_eq!(
            real.paths().unwrap().data_dir,
            PathBuf::from("/tmp/rumomail-x")
        );
        assert_eq!(
            demo.paths().unwrap().data_dir,
            PathBuf::from("/tmp/rumomail-x/demo")
        );

        let saved = UiState {
            theme: Some("dark".into()),
            theme_name: Some("nord".into()),
            ..UiState::default()
        };
        assert_eq!(
            real.theme_mode(&saved, None),
            ThemeMode::Dark,
            "saved choice"
        );
        assert_eq!(
            real.theme_mode(&UiState::default(), None),
            ThemeMode::System
        );
        let forced = parse(&["--light", "--theme", "paper"]).unwrap();
        assert_eq!(
            forced.theme_mode(&saved, None),
            ThemeMode::Light,
            "flag wins"
        );
        assert_eq!(real.theme_name(&saved, None), "nord");
        assert_eq!(forced.theme_name(&saved, None), "paper", "flag wins");
        assert_eq!(real.theme_name(&UiState::default(), None), "default");
    }

    #[test]
    fn captured_pixels_are_reordered_and_opaque() {
        let bgra = [10, 20, 30, 0, 1, 2, 3, 128];
        assert_eq!(bgra_to_rgba(&bgra), vec![30, 20, 10, 255, 3, 2, 1, 255]);
        assert!(bgra_to_rgba(&[]).is_empty());
    }
}

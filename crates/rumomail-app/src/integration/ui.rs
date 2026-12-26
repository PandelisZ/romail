//! The GPUI side of the integration layer: what has to happen on the UI
//! thread when the backend, the platform or an agent wants something.
//!
//! * platform events (a clicked notification, a click on the notch popup, a
//!   `rumomail://` link) are routed into the main window;
//! * MCP confirmation requests open the approval dialog;
//! * configuration changes made in Settings are applied to the running
//!   services (off the UI thread);
//! * Settings > Agents gets its token/snippet/status hooks;
//! * the assistant gets the one-time-code guard.

use super::backend::Backend;
use crate::state::AppState;
use crate::ui::ai_panel::context::{CodeGuard, set_code_guard};
use crate::ui::command_palette::recent;
use crate::ui::components::toast::{self, Toast};
use crate::ui::settings::mcp_confirm::watch_confirmations;
use crate::ui::settings::prefs::{self, McpHooks};
use crate::ui::shell::Shell;
use gpui::{App, AppContext as _, AsyncApp, Global, Task, WindowHandle};
use rumomail_core::deeplink::DeepLink;
use rumomail_core::ids::ThreadKey;
use rumomail_core::notify::NotificationAction;
use rumomail_core::platform::{NotchInteraction, PlatformEvent};
use std::rc::Rc;
use std::sync::Arc;

/// The running backend and the tasks that connect it to the UI.
pub struct Integration {
    pub backend: Arc<Backend>,
    /// Links that arrived before the window existed (the app was launched
    /// by one, or the window was closed).
    pending_links: Vec<DeepLink>,
    /// Conversations to open (a notification clicked) once the window is
    /// back: `(thread, reply)`.
    pending_threads: Vec<(ThreadKey, bool)>,
    _tasks: Vec<Task<()>>,
    /// Sleep/wake and network-path observers (adaptive polling); removed
    /// when dropped. Installed after the first frame (`install_deferred`).
    _activity: Option<rumomail_platform::activity::ActivityObserver>,
    _subscriptions: Vec<gpui::Subscription>,
    /// When the last `UserInput` was reported to the sync workers.
    last_input: Option<std::time::Instant>,
}

impl Global for Integration {}

/// The main window, so events that arrive from outside any window (the
/// notch popup, a notification, an agent) have somewhere to go.
#[derive(Clone, Copy)]
pub struct MainWindow(pub WindowHandle<Shell>);

impl Global for MainWindow {}

/// Opens the main window again (A2: the app keeps running without one).
struct Reopen(Rc<dyn Fn(&mut App)>);

impl Global for Reopen {}

/// Set how the main window is reopened (`app::run`).
pub fn set_reopen(reopen: impl Fn(&mut App) + 'static, cx: &mut App) {
    cx.set_global(Reopen(Rc::new(reopen)));
}

/// The main window, if it is still open.
pub fn main_window(cx: &mut App) -> Option<WindowHandle<Shell>> {
    let MainWindow(window) = cx.try_global::<MainWindow>().copied()?;
    window.update(cx, |_, _, _| ()).is_ok().then_some(window)
}

/// Bring the main window back if it was closed. Returns whether it is open
/// now (`false`: it is being reopened, and work queued for it runs in
/// [`main_window_ready`]).
fn ensure_main_window(cx: &mut App) -> bool {
    if main_window(cx).is_some() {
        return true;
    }
    if let Some(Reopen(reopen)) = cx.try_global::<Reopen>() {
        let reopen = reopen.clone();
        reopen(cx);
    }
    false
}

/// The backend, when the app runs on the real stack (tests that use the
/// in-memory sample provider have none).
pub fn backend(cx: &App) -> Option<Arc<Backend>> {
    cx.try_global::<Integration>()
        .map(|integration| integration.backend.clone())
}

/// Run `f` on the main window's shell, if the window is open.
pub fn with_main_shell(
    cx: &mut App,
    f: impl FnOnce(&mut Shell, &mut gpui::Window, &mut gpui::Context<Shell>),
) {
    let Some(MainWindow(window)) = cx.try_global::<MainWindow>().copied() else {
        return;
    };
    let _ = window.update(cx, |shell, window, cx| f(shell, window, cx));
}

/// Connect a backend to the app. Requires `AppState` to be installed from
/// the same backend (`backend.services()`).
pub fn install(backend: Arc<Backend>, cx: &mut App) {
    install_core(backend, cx);
    install_deferred(cx);
}

/// Fast startup half of [`install`]: installs the `Integration` global,
/// preferences (from prefetched settings), MCP hooks, and event pumps without
/// starting `nw_path_monitor`, `NSWorkspace` observers, or the learning hub
/// before the first frame.
pub fn install_core(backend: Arc<Backend>, cx: &mut App) {
    prefs::install(cx);
    super::connect::install(backend.connect(), cx);
    super::cloud::install(backend.account(), backend.cloud_settings.clone(), cx);

    // Mail text sent to the assistant is scanned and codes are cut out.
    set_code_guard(
        CodeGuard::new(
            backend.pipeline.scanner(),
            Some(rumomail_platform::otp::redact),
        ),
        cx,
    );

    // Settings and onboarding change `AppState::config`; the services built
    // from the old values are reconfigured here, off the UI thread.
    let for_config = backend.clone();
    prefs::on_config_changed(cx, move |config, cx| {
        let backend = for_config.clone();
        let config = config.clone();
        cx.background_spawn(async move { backend.reconfigure(&config) })
            .detach();
    });

    let mcp = backend.mcp.clone();
    let token_mcp = mcp.clone();
    let regenerate_mcp = mcp.clone();
    let snippets_mcp = mcp.clone();
    prefs::set_mcp_hooks(
        McpHooks {
            token: Some(Arc::new(move || {
                token_mcp.token().map_err(|e| e.to_string())
            })),
            regenerate_token: Some(Arc::new(move || {
                regenerate_mcp.regenerate_token().map_err(|e| e.to_string())
            })),
            snippets: Some(Arc::new(move |token: &str| snippets_mcp.snippets(token))),
            status: Some(Arc::new(move || mcp.status())),
        },
        cx,
    );

    let platform_events = backend.pipeline.events().subscribe();
    let platform_task = cx.spawn(async move |cx: &mut AsyncApp| {
        while let Ok(event) = platform_events.recv().await {
            cx.update(|cx| on_platform_event(event, cx));
        }
    });

    let confirm_task = watch_confirmations(backend.mcp.broker(), cx, |request, broker, cx| {
        cx.activate(true);
        with_main_shell(cx, |shell, window, cx| {
            shell.show_mcp_confirmation(request, broker, window, cx);
        });
    });

    cx.set_global(Integration {
        backend,
        pending_links: Vec::new(),
        pending_threads: Vec::new(),
        _tasks: vec![platform_task, confirm_task],
        _activity: None,
        _subscriptions: Vec::new(),
        last_input: None,
    });
}

/// Post-first-frame half of [`install`]: network/wake observers, command
/// recents, keystroke activity tracking, and the learning hub. Idempotent.
pub fn install_deferred(cx: &mut App) {
    let Some(backend) = backend(cx) else {
        return;
    };
    if cx.global::<Integration>()._activity.is_some() {
        return;
    }
    recent::init(cx);
    let activity = rumomail_platform::activity::ActivityObserver::install(
        backend.pipeline.events().clone(),
        rumomail_platform::activity::ActivityOptions::default(),
    );
    let input = cx.observe_keystrokes(|_, _, cx| note_user_input(cx));

    let pipeline = backend.pipeline.clone();
    crate::ui::learn::install(
        crate::ui::learn::LearnDeps {
            stack: backend.learning.clone(),
            notify: Arc::new(move |text: &str| pipeline.post_note(text)),
            clock: Arc::new(rumomail_core::Timestamp::now),
            launch_delay: rumomail_learn::schedule::LAUNCH_DELAY,
        },
        cx,
    );

    let integration = cx.global_mut::<Integration>();
    integration._activity = Some(activity);
    integration._subscriptions.push(input);
}

/// Tell the sync workers about the user's activity (off the UI thread).
pub fn note_activity(event: rumomail_core::syncpolicy::ActivityEvent, cx: &mut App) {
    let Some(backend) = backend(cx) else {
        return;
    };
    cx.background_spawn(async move {
        use rumomail_core::service::MailService as _;
        backend.service.note_activity(event);
    })
    .detach();
}

/// At most one `UserInput` report every ten seconds.
fn note_user_input(cx: &mut App) {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(10);
    if !cx.has_global::<Integration>() {
        return;
    }
    let now = std::time::Instant::now();
    let integration = cx.global_mut::<Integration>();
    if integration
        .last_input
        .is_some_and(|last| now.duration_since(last) < EVERY)
    {
        return;
    }
    integration.last_input = Some(now);
    note_activity(rumomail_core::syncpolicy::ActivityEvent::UserInput, cx);
}

/// Register the main window and replay links that arrived before it.
pub fn main_window_ready(window: WindowHandle<Shell>, cx: &mut App) {
    cx.set_global(MainWindow(window));
    // Window focus drives the polling pace: fast while the user looks at
    // the app, backing off when it is in the background.
    let focus = window.update(cx, |_, window, cx| {
        cx.observe_window_activation(window, |_, window, cx| {
            let event = if window.is_window_active() {
                super::cloud::look(cx);
                rumomail_core::syncpolicy::ActivityEvent::Focused
            } else {
                rumomail_core::syncpolicy::ActivityEvent::Unfocused
            };
            note_activity(event, cx);
        })
    });
    if let (Ok(focus), true) = (focus, cx.has_global::<Integration>()) {
        cx.global_mut::<Integration>()._subscriptions.push(focus);
        note_activity(rumomail_core::syncpolicy::ActivityEvent::Focused, cx);
    }
    let (pending, threads) = if cx.try_global::<Integration>().is_some() {
        let integration = cx.global_mut::<Integration>();
        (
            std::mem::take(&mut integration.pending_links),
            std::mem::take(&mut integration.pending_threads),
        )
    } else {
        Default::default()
    };
    for link in pending {
        open_link(link, cx);
    }
    for (thread, reply) in threads {
        open_thread(thread, reply, cx);
    }
    // A canvas opened before this window existed.
    if crate::ui::canvas::canvas(cx).is_some() {
        with_main_shell(cx, |shell, _, cx| shell.canvas_installed(cx));
    }
}

/// Navigate the main window to a `rumomail://` link. Accounts are looked up
/// by address, so a link that arrives while they are still loading waits.
pub fn open_link(link: DeepLink, cx: &mut App) {
    let loading = AppState::mailbox(cx).read(cx).loading().accounts;
    let window = cx.has_global::<MainWindow>() && ensure_main_window(cx);
    if !window || loading {
        if cx.has_global::<Integration>() {
            cx.global_mut::<Integration>().pending_links.push(link);
        }
        if loading {
            // Try again when the accounts are there.
            cx.spawn(async move |cx: &mut AsyncApp| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(150))
                    .await;
                cx.update(|cx| {
                    if cx.has_global::<Integration>() {
                        let pending =
                            std::mem::take(&mut cx.global_mut::<Integration>().pending_links);
                        for link in pending {
                            open_link(link, cx);
                        }
                    }
                });
            })
            .detach();
        }
        return;
    }
    cx.activate(true);
    with_main_shell(cx, |shell, window, cx| {
        window.activate_window();
        shell.open_deep_link(link, window, cx);
    });
}

fn open_thread(key: ThreadKey, reply: bool, cx: &mut App) {
    if !ensure_main_window(cx) {
        if cx.has_global::<Integration>() {
            cx.global_mut::<Integration>()
                .pending_threads
                .push((key, reply));
        }
        return;
    }
    cx.activate(true);
    with_main_shell(cx, |shell, window, cx| {
        window.activate_window();
        shell.open_thread(key, reply, window, cx);
    });
}

fn on_platform_event(event: PlatformEvent, cx: &mut App) {
    match event {
        PlatformEvent::NotificationActivated { response } => match response.action {
            NotificationAction::Open => open_thread(response.thread, false, cx),
            NotificationAction::Reply => open_thread(response.thread, true, cx),
            // Archive / Mark as Read were applied by the pipeline thread.
            NotificationAction::Archive | NotificationAction::MarkRead => {}
        },
        PlatformEvent::NotchInteracted {
            interaction: NotchInteraction::Open,
            thread,
            ..
        } => open_thread(thread, false, cx),
        PlatformEvent::DeepLinkOpened { link } => open_link(link, cx),
        // SIGTERM / SIGINT: the code is already off the clipboard; save the
        // UI state and leave before the platform's grace period ends.
        PlatformEvent::Terminating => {
            crate::persist::flush(cx);
            cx.quit();
        }
        PlatformEvent::CodeCopied { .. } => {
            toast::show(Toast::copied("One-time code copied"), cx);
        }
        _ => {}
    }
}

/// `cmd-shift-v`: put the most recent one-time code back on the clipboard.
pub fn copy_last_code(cx: &mut App) {
    let Some(backend) = backend(cx) else {
        toast::show(Toast::new("No one-time code has arrived yet"), cx);
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = cx
            .background_spawn(async move { backend.pipeline.copy_last_code() })
            .await;
        cx.update(|cx| match result {
            // The pipeline's `CodeCopied` event shows the confirmation.
            Ok(Some(_)) => {}
            Ok(None) => {
                toast::show(Toast::new("No one-time code has arrived yet"), cx);
            }
            Err(error) => {
                toast::show(
                    Toast::error(format!("Could not copy the code: {error}")),
                    cx,
                );
            }
        });
    })
    .detach();
}

/// Copy the MCP access token, or (`config = true`) a ready-to-paste client
/// configuration, without ever rendering the token.
pub fn copy_mcp_secret(config: bool, cx: &mut App) {
    let hooks = prefs::mcp_hooks(cx);
    let (Some(token), Some(snippets)) = (hooks.token, hooks.snippets) else {
        toast::show(Toast::new("The agent server is not available here"), cx);
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = cx
            .background_spawn(async move {
                let token = token()?;
                if config {
                    snippets(&token)
                        .into_iter()
                        .next()
                        .ok_or_else(|| "no client configuration is available".to_owned())
                } else {
                    Ok(("Access token".to_owned(), token))
                }
            })
            .await;
        cx.update(|cx| match result {
            Ok((title, text)) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                toast::show(Toast::copied(format!("Copied: {title}")), cx);
            }
            Err(message) => {
                toast::show(Toast::error(format!("Could not copy: {message}")), cx);
            }
        });
    })
    .detach();
}

/// Flip quiet hours and say so.
pub fn toggle_quiet_hours(cx: &mut App) {
    prefs::update_config(cx, |config| {
        config.notifications.quiet_hours.enabled = !config.notifications.quiet_hours.enabled;
    });
    let quiet = AppState::get(cx).config.notifications.quiet_hours;
    let message = if quiet.enabled {
        format!(
            "Quiet hours on ({} to {})",
            prefs::describe_minute(quiet.start_minute),
            prefs::describe_minute(quiet.end_minute)
        )
    } else {
        "Quiet hours off".to_owned()
    };
    toast::show(Toast::new(message), cx);
}

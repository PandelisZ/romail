//! Application bootstrap. Owner: shell agent.
//!
//! Startup order matters for perceived speed: the window is opened first and
//! paints from the local cache; sync and AI probing start afterwards on
//! background threads.

use crate::keymap::{self, Quit};
use crate::theme::Theme;
use crate::ui::shell::Shell;
use gpui::{
    App, AppContext as _, Bounds, Menu, MenuItem, QuitMode, SystemMenuType, TaskExt as _,
    TitlebarOptions, WindowBounds, WindowOptions, point, px, size,
};
use std::path::PathBuf;

pub const USAGE: &str = "\
Usage: romail [OPTIONS]

Options:
  --demo             Run against the built-in mock Gmail server with sample accounts
  --data-dir <DIR>   Store the database, attachments and config in DIR
  --light | --dark   Force a theme
  -h, --help         Show this help

Configuration: ~/Library/Application Support/Romail/config.toml
Environment:   ROMAIL_GOOGLE_CLIENT_ID, ROMAIL_GOOGLE_CLIENT_SECRET, ROMAIL_DATA_DIR";

/// Parsed command line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchOptions {
    pub demo: bool,
    pub help: bool,
    pub data_dir: Option<PathBuf>,
    /// `Some(true)` = dark, `Some(false)` = light, `None` = follow the system.
    pub dark: Option<bool>,
}

impl LaunchOptions {
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut options = LaunchOptions::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--demo" => options.demo = true,
                "-h" | "--help" => options.help = true,
                "--dark" => options.dark = Some(true),
                "--light" => options.dark = Some(false),
                "--data-dir" => {
                    let dir = args.next().ok_or("--data-dir needs a directory")?;
                    options.data_dir = Some(PathBuf::from(dir));
                }
                other => match other.strip_prefix("--data-dir=") {
                    Some(dir) if !dir.is_empty() => options.data_dir = Some(PathBuf::from(dir)),
                    _ => return Err(format!("unknown argument `{other}`")),
                },
            }
        }
        Ok(options)
    }
}

/// Start the GPUI application and block until it quits.
pub fn run(options: LaunchOptions) {
    init_logging();
    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            init(&options, cx);
            open_main_window(cx);
            cx.activate(true);
        });
}

/// App-level setup shared by `run` and tests: theme, keymap, global actions.
pub fn init(options: &LaunchOptions, cx: &mut App) {
    let dark = options.dark.unwrap_or_else(|| {
        matches!(
            cx.window_appearance(),
            gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
        )
    });
    Theme::install(if dark { Theme::dark() } else { Theme::light() }, cx);
    keymap::bind_default_keys(cx);
    cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
    cx.set_menus([Menu::new("Romail").items([
        MenuItem::os_submenu("Services", SystemMenuType::Services),
        MenuItem::separator(),
        MenuItem::action("Settings…", keymap::OpenSettings),
        MenuItem::separator(),
        MenuItem::action("Quit Romail", Quit),
    ])]);
}

pub fn main_window_options(cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("Romail".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(12.), px(11.))),
        }),
        window_min_size: Some(size(px(760.), px(480.))),
        ..Default::default()
    }
}

fn open_main_window(cx: &mut App) {
    let options = main_window_options(cx);
    cx.open_window(options, |window, cx| {
        let shell = cx.new(|cx| Shell::new(window, cx));
        tracing::info!("main window opened");
        shell
    })
    .detach_and_log_err(cx);
}

fn init_logging() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_env("ROMAIL_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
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
        let o = parse(&["--demo", "--data-dir", "/tmp/x", "--dark"]).unwrap();
        assert!(o.demo);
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
    fn rejects_bad_arguments() {
        assert!(parse(&["--nope"]).unwrap_err().contains("--nope"));
        assert!(
            parse(&["--data-dir"])
                .unwrap_err()
                .contains("needs a directory")
        );
        assert!(parse(&["--data-dir="]).is_err());
    }
}

//! RumoMail entry point. Everything interesting lives in the library crate so
//! it can be exercised by `#[gpui::test]`s.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    rumomail_app::startup::begin();
    #[cfg(all(windows, not(debug_assertions)))]
    {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};

        // SAFETY: This only attaches to an existing console. Explorer launches
        // have no parent console, and an unsuccessful attachment is harmless.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
    // The clipboard watchdog's fallback: outside a bundle the app binary is
    // its own helper. Must come before anything else is set up.
    if rumomail_platform::watchdog::run_if_requested() {
        return;
    }
    let options = match rumomail_app::app::LaunchOptions::from_args(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("rumomail: {message}\n\n{}", rumomail_app::app::USAGE);
            std::process::exit(2);
        }
    };
    if options.help {
        println!("{}", rumomail_app::app::USAGE);
        return;
    }
    // The update from Romail 0.2.x installs RumoMail as Romail.app: rename
    // it to RumoMail.app and relaunch from there, before anything opens
    // (rumomail_platform::migrate). The demo never moves the bundle.
    if !options.demo && rumomail_platform::migrate::rename_running_bundle() {
        return;
    }
    if options.screenshot.is_some() && !rumomail_app::app::SCREENSHOT_SUPPORTED {
        eprintln!(
            "rumomail: --screenshot needs a build with `--features screenshot`.\n\
             Without it, capture the window with `screencapture -l <window id>` \
             (see crates/rumomail-app/UI_GUIDE.md)."
        );
        std::process::exit(2);
    }
    rumomail_app::app::run(options);
}

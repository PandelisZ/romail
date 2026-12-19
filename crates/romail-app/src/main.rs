//! Romail entry point. Everything interesting lives in the library crate so
//! it can be exercised by `#[gpui::test]`s.

fn main() {
    romail_app::startup::begin();
    // The clipboard watchdog's fallback: outside a bundle the app binary is
    // its own helper. Must come before anything else is set up.
    if romail_platform::watchdog::run_if_requested() {
        return;
    }
    let options = match romail_app::app::LaunchOptions::from_args(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("romail: {message}\n\n{}", romail_app::app::USAGE);
            std::process::exit(2);
        }
    };
    if options.help {
        println!("{}", romail_app::app::USAGE);
        return;
    }
    if options.screenshot.is_some() && !romail_app::app::SCREENSHOT_SUPPORTED {
        eprintln!(
            "romail: --screenshot needs a build with `--features screenshot`.\n\
             Without it, capture the window with `screencapture -l <window id>` \
             (see crates/romail-app/UI_GUIDE.md)."
        );
        std::process::exit(2);
    }
    romail_app::app::run(options);
}

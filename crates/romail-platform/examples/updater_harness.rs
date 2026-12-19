//! The updater's end-to-end harness (see
//! `romail_platform::updater::harness`). Built and bundled only by
//! `scripts/appcast/verify-local-update.sh`; never shipped.

fn main() {
    #[cfg(target_os = "macos")]
    romail_platform::updater::harness::run();
    #[cfg(not(target_os = "macos"))]
    eprintln!("the updater harness runs on macOS only");
}

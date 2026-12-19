//! `romail-clipboard-watchdog`: clears a copied one-time code if Romail dies
//! before it could. Takes no arguments; reads one line of JSON
//! (`romail_core::platform::ClipboardWatch`) from stdin. Prints nothing.
//! See `romail_platform::watchdog`.

fn main() {
    romail_platform::watchdog::run();
}

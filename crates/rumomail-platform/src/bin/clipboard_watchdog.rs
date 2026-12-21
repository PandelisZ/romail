//! `rumomail-clipboard-watchdog`: clears a copied one-time code if RumoMail dies
//! before it could. Takes no arguments; reads one line of JSON
//! (`rumomail_core::platform::ClipboardWatch`) from stdin. Prints nothing.
//! See `rumomail_platform::watchdog`.

fn main() {
    rumomail_platform::watchdog::run();
}

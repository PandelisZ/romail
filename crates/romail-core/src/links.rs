//! **(Round 4, reader: R3, R15, R17)** Pure link helpers shared by the HTML /
//! plain-text converter (`romail-gmail::mime::render`) and the reader
//! (`romail-app::ui::reader`), so both agree on what a domain is, what a
//! link should be labelled and where a tracking redirect really goes.
//!
//! Owner this round: **reader**. Everything here is pure, bounded in the
//! input length, and never touches the network: redirect unwrapping reads
//! only the URL itself.
//!
//! STUB (reader): the functions below have pass-through bodies (no label
//! shortening, no unwrapping, nothing looks like a domain). They never
//! panic. The existing heuristics in `render.rs` / `reader/body.rs` stay in
//! force until the reader moves them here.

/// Longest URL any helper looks at; longer input is treated as opaque.
pub const MAX_URL_BYTES: usize = 8 * 1024;

/// What a link should show instead of a raw URL (R3): host plus a trimmed
/// path, e.g. `paperline.letters.example/p/the-quiet-econ…`, at most
/// `max_chars` characters. The full destination goes in the tooltip.
pub fn display_label(url: &str, max_chars: usize) -> String {
    let _ = max_chars;
    url.to_owned()
}

/// The real destination of a known tracking redirect (Google `/url?q=`,
/// Outlook SafeLinks `?url=`, urldefense v3 `__…__`, generic
/// `url=`/`u=`/`redirect=` parameters holding an http(s) URL), decoded
/// locally. `None` when `url` is not a redirect we understand. The result
/// has passed the same scheme check as any link (http, https, mailto).
pub fn unwrap_redirect(url: &str) -> Option<String> {
    let _ = url;
    None
}

/// Whether `label` (visible link text) names a domain (R15): its last
/// label is a real TLD and it is not a file name such as `CHANGELOG.md`.
/// Returns the lower-case host it names.
pub fn domain_in_label(label: &str) -> Option<String> {
    let _ = label;
    None
}

/// Whether the visible `label` names a different site than `target`
/// (phishing check, R15). Must stay at least as strict as the round-3
/// heuristic for URL-looking labels.
pub fn link_mismatch(label: &str, target: &str) -> bool {
    let _ = (label, target);
    false
}

/// Whether a bare token in plain text should be linkified as a domain
/// (`northwind.example/onboarding`, R17): known TLD, no spaces.
pub fn bare_domain_link(token: &str) -> Option<String> {
    let _ = token;
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invariants_that_hold_for_stub_and_implementation() {
        let long = "https://example.com/?url=".to_owned() + &"a".repeat(MAX_URL_BYTES * 2);
        assert!(display_label("https://example.com/x", 40).chars().count() <= 40);
        assert!(
            unwrap_redirect(&long).is_none(),
            "oversized input is opaque"
        );
        assert!(
            domain_in_label("CHANGELOG.md").is_none(),
            "file names are not domains"
        );
        assert!(!link_mismatch(
            "https://example.com",
            "https://example.com/x"
        ));
        assert!(bare_domain_link("hello").is_none());
    }
}

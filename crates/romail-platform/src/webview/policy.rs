//! Pure decisions behind the full-HTML web view: navigation, the context
//! menu, and fitting the content to the reading column. No AppKit here, so
//! all of it is unit-tested on any platform.

/// `WKNavigationType`, as far as the policy cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationKind {
    /// The user clicked (or otherwise activated) a link.
    LinkActivated,
    FormSubmitted,
    BackForward,
    Reload,
    FormResubmitted,
    /// Anything else: the app's own `loadHTMLString:`, a meta refresh, a
    /// context-menu "Open Link", a dropped file.
    Other,
}

impl NavigationKind {
    /// From `WKNavigationType`'s raw value.
    pub fn from_raw(raw: isize) -> Self {
        match raw {
            0 => Self::LinkActivated,
            1 => Self::FormSubmitted,
            2 => Self::BackForward,
            3 => Self::Reload,
            4 => Self::FormResubmitted,
            _ => Self::Other,
        }
    }
}

/// One `decidePolicyForNavigationAction:` question.
#[derive(Clone, Copy, Debug)]
pub struct NavigationRequest<'a> {
    /// The request's absolute URL (empty when it has none).
    pub url: &'a str,
    pub kind: NavigationKind,
    /// The navigation targets the main frame (not a subframe and not a new
    /// window).
    pub main_frame: bool,
    /// The app's own load of the message has already been allowed once.
    pub initial_load_allowed: bool,
}

/// The answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NavigationDecision {
    /// The app's own `loadHTMLString:baseURL:nil` of the message.
    AllowInitialLoad,
    /// Never followed, nothing opened.
    Cancel,
    /// Not followed inside the web view; the app opens this URL the way the
    /// readable view opens a clicked link (browser, or the composer for
    /// `mailto:`).
    CancelAndOpen(String),
}

/// The navigation policy of a full-HTML message view.
///
/// Exactly one navigation is ever allowed: the first, main-frame,
/// non-user load of `about:blank` that `loadHTMLString:baseURL:nil`
/// starts. Everything after it is cancelled; a link the user activated is
/// handed back to be opened outside, and only if it is `http:`, `https:`
/// or `mailto:`. Forms, reloads, history, meta refreshes, frames,
/// `file:` drops, `javascript:` and every other scheme are cancelled.
pub fn decide_navigation(request: NavigationRequest<'_>) -> NavigationDecision {
    let url = request.url.trim();
    if !request.initial_load_allowed
        && request.main_frame
        && request.kind == NavigationKind::Other
        && (url.is_empty() || url.eq_ignore_ascii_case("about:blank"))
    {
        return NavigationDecision::AllowInitialLoad;
    }
    if request.kind == NavigationKind::LinkActivated && is_openable_link(url) {
        return NavigationDecision::CancelAndOpen(url.to_owned());
    }
    NavigationDecision::Cancel
}

/// Link targets handed to the system: the same schemes the readable view
/// opens (`reader::body::is_safe_link`). No control characters.
pub fn is_openable_link(url: &str) -> bool {
    let lower = url.trim_start().to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:"))
        && !url.chars().any(char::is_control)
        && url.len() <= 8 * 1024
}

/// The `WKMenuItemIdentifier…` values the context menu keeps: copying,
/// looking up, sharing and speaking the selection. "Open Link", "Open Link
/// in New Window", "Download Linked File", "Download Image", "Reload",
/// "Inspect Element" and anything unknown are removed. Separators (no
/// identifier) are kept and tidied by [`tidy_separators`].
pub fn keep_menu_item(identifier: &str) -> bool {
    matches!(
        identifier,
        "WKMenuItemIdentifierCopy"
            | "WKMenuItemIdentifierCopyImage"
            | "WKMenuItemIdentifierCopyLink"
            | "WKMenuItemIdentifierCopyMediaLink"
            | "WKMenuItemIdentifierLookUp"
            | "WKMenuItemIdentifierSearchWeb"
            | "WKMenuItemIdentifierShareMenu"
            | "WKMenuItemIdentifierSpeechMenu"
            | "WKMenuItemIdentifierTranslate"
    )
}

/// Which of a menu's items to keep, given each item's identifier (`None`
/// for a separator): [`keep_menu_item`], then no separator at either end
/// and never two in a row.
pub fn tidy_separators(items: &[Option<&str>]) -> Vec<bool> {
    let mut keep: Vec<bool> = items
        .iter()
        .map(|item| item.is_none_or(keep_menu_item))
        .collect();
    let mut previous_kept_is_separator = true; // nothing kept yet
    for (index, item) in items.iter().enumerate() {
        if !keep[index] {
            continue;
        }
        let separator = item.is_none();
        if separator && previous_kept_is_separator {
            keep[index] = false;
            continue;
        }
        previous_kept_is_separator = separator;
    }
    // A trailing separator.
    if let Some(last) = (0..items.len()).rev().find(|ix| keep[*ix])
        && items[last].is_none()
    {
        keep[last] = false;
    }
    keep
}

/// Evaluated in the page after it loads (and after each width change) to
/// size the view to its content. Runs in the app's world:
/// `allowsContentJavaScript = false` disables the message's scripts, not
/// `evaluateJavaScript:`. Returns `"scrollWidth,innerWidth,height"` in CSS
/// pixels. The height is where the body's content ends, not the
/// viewport's, so the view can shrink again when the column widens (the
/// document's `scrollHeight` never drops below the viewport, and quirks
/// mode stretches `body` and `html` to it).
pub const MEASURE_SCRIPT: &str = "(function(){\
var d=document.documentElement,b=document.body,se=document.scrollingElement||d,h=0;\
if(b){var r=document.createRange();r.selectNodeContents(b);var c=r.getBoundingClientRect(),s=getComputedStyle(b),\
mb=(parseFloat(s.paddingBottom)||0)+(parseFloat(s.borderBottomWidth)||0)+(parseFloat(s.marginBottom)||0);\
h=c.bottom+window.scrollY+mb;\
if(document.compatMode==='CSS1Compat'){var t=b.getBoundingClientRect().top+window.scrollY;\
h=Math.max(h,t+b.scrollHeight+(parseFloat(s.borderBottomWidth)||0)+(parseFloat(s.marginBottom)||0));}}\
else{h=se.scrollHeight;}\
return Math.ceil(se.scrollWidth)+','+Math.ceil(window.innerWidth)+','+Math.ceil(h);})()";

/// What [`MEASURE_SCRIPT`] found, in CSS pixels at the current zoom.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Measurement {
    /// How wide the content lays out (at least the viewport).
    pub content_width: f64,
    /// The viewport's width.
    pub viewport_width: f64,
    pub height: f64,
}

/// Parse [`MEASURE_SCRIPT`]'s result. `None` for anything malformed,
/// negative or not finite.
pub fn parse_measurement(text: &str) -> Option<Measurement> {
    let mut parts = text
        .trim()
        .split(',')
        .map(|part| part.trim().parse::<f64>());
    let (Some(Ok(content_width)), Some(Ok(viewport_width)), Some(Ok(height)), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    [content_width, viewport_width, height]
        .iter()
        .all(|value| value.is_finite() && *value >= 0.)
        .then_some(Measurement {
            content_width,
            viewport_width,
            height,
        })
}

/// Mail is never shrunk below this zoom to fit the column; what is still
/// wider scrolls sideways inside the view.
pub const MIN_ZOOM: f64 = 0.5;
/// The tallest the view is made, in points (a hostile message cannot ask
/// for an unbounded layer).
pub const MAX_HEIGHT: f64 = 60_000.;

/// The next step in fitting the content to the view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FitStep {
    /// Set the page zoom to this and measure again: the content is wider
    /// than the view (a fixed 600-pixel newsletter in a narrow column).
    Zoom(f64),
    /// Done: make the view this tall (points).
    Height(f64),
}

/// Given a measurement taken at `zoom`, either zoom out so the content's
/// width fits the view, or report the height in points.
pub fn fit_step(measurement: Measurement, zoom: f64) -> FitStep {
    let Measurement {
        content_width,
        viewport_width,
        height,
    } = measurement;
    if viewport_width > 0. && content_width > viewport_width + 1. && zoom > MIN_ZOOM + 0.001 {
        let fitted = (zoom * viewport_width / content_width).clamp(MIN_ZOOM, 1.);
        if (fitted - zoom).abs() > 0.005 {
            return FitStep::Zoom(fitted);
        }
    }
    FitStep::Height((height * zoom).ceil().clamp(1., MAX_HEIGHT))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(url: &str, kind: NavigationKind, initial_done: bool) -> NavigationRequest<'_> {
        NavigationRequest {
            url,
            kind,
            main_frame: true,
            initial_load_allowed: initial_done,
        }
    }

    #[test]
    fn only_the_first_load_of_about_blank_is_allowed() {
        use NavigationDecision::*;
        assert_eq!(
            decide_navigation(request("about:blank", NavigationKind::Other, false)),
            AllowInitialLoad
        );
        assert_eq!(
            decide_navigation(request("", NavigationKind::Other, false)),
            AllowInitialLoad
        );
        // A second load of the same document (a meta refresh to itself).
        assert_eq!(
            decide_navigation(request("about:blank", NavigationKind::Other, true)),
            Cancel
        );
        // The first load must be the app's: not a click, not a subframe.
        assert_eq!(
            decide_navigation(request("about:blank", NavigationKind::LinkActivated, false)),
            Cancel
        );
        let subframe = NavigationRequest {
            main_frame: false,
            ..request("about:blank", NavigationKind::Other, false)
        };
        assert_eq!(decide_navigation(subframe), Cancel);
        // Not a web page either, before or after.
        assert_eq!(
            decide_navigation(request(
                "https://example.com/",
                NavigationKind::Other,
                false
            )),
            Cancel
        );
    }

    #[test]
    fn link_clicks_are_cancelled_and_opened_outside() {
        use NavigationDecision::*;
        for url in [
            "https://example.com/a?b=c",
            "http://example.com/",
            "mailto:someone@example.com?subject=Hi",
            "  HTTPS://Example.com/Caps",
        ] {
            assert_eq!(
                decide_navigation(request(url, NavigationKind::LinkActivated, true)),
                CancelAndOpen(url.trim().to_owned()),
                "{url}"
            );
        }
        // A link in a new window (`target=_blank`) is the same click.
        let new_window = NavigationRequest {
            main_frame: false,
            ..request("https://example.com/", NavigationKind::LinkActivated, true)
        };
        assert_eq!(
            decide_navigation(new_window),
            CancelAndOpen("https://example.com/".into())
        );
    }

    #[test]
    fn everything_else_is_cancelled_without_opening() {
        use NavigationKind::*;
        for (url, kind) in [
            ("javascript:alert(1)", LinkActivated),
            ("file:///etc/passwd", LinkActivated),
            ("file:///Users/me/Downloads/x.html", Other),
            ("data:text/html,<b>x</b>", LinkActivated),
            ("about:blank#section", LinkActivated),
            ("ftp://example.com/", LinkActivated),
            ("x-apple-helpviewer://x", LinkActivated),
            ("https://example.com/form", FormSubmitted),
            ("https://example.com/form", FormResubmitted),
            ("https://example.com/", Reload),
            ("https://example.com/", BackForward),
            // A meta refresh or a context-menu "Open Link".
            ("https://tracker.example/", Other),
            ("https://example.com/\u{0}x", LinkActivated),
        ] {
            assert_eq!(
                decide_navigation(request(url, kind, true)),
                NavigationDecision::Cancel,
                "{url} {kind:?}"
            );
        }
    }

    #[test]
    fn navigation_kinds_map_from_webkit() {
        assert_eq!(NavigationKind::from_raw(0), NavigationKind::LinkActivated);
        assert_eq!(NavigationKind::from_raw(1), NavigationKind::FormSubmitted);
        assert_eq!(NavigationKind::from_raw(2), NavigationKind::BackForward);
        assert_eq!(NavigationKind::from_raw(3), NavigationKind::Reload);
        assert_eq!(NavigationKind::from_raw(4), NavigationKind::FormResubmitted);
        assert_eq!(NavigationKind::from_raw(-1), NavigationKind::Other);
        assert_eq!(NavigationKind::from_raw(99), NavigationKind::Other);
    }

    #[test]
    fn the_context_menu_keeps_copying_and_drops_opening() {
        assert!(keep_menu_item("WKMenuItemIdentifierCopy"));
        assert!(keep_menu_item("WKMenuItemIdentifierCopyLink"));
        assert!(keep_menu_item("WKMenuItemIdentifierLookUp"));
        for gone in [
            "WKMenuItemIdentifierOpenLink",
            "WKMenuItemIdentifierOpenLinkInNewWindow",
            "WKMenuItemIdentifierDownloadLinkedFile",
            "WKMenuItemIdentifierDownloadImage",
            "WKMenuItemIdentifierOpenImageInNewWindow",
            "WKMenuItemIdentifierReload",
            "WKMenuItemIdentifierInspectElement",
            "WKMenuItemIdentifierGoBack",
            "",
            "something-new",
        ] {
            assert!(!keep_menu_item(gone), "{gone}");
        }
        let items = [
            Some("WKMenuItemIdentifierOpenLink"),
            None,
            Some("WKMenuItemIdentifierCopyLink"),
            None,
            None,
            Some("WKMenuItemIdentifierReload"),
            None,
            Some("WKMenuItemIdentifierLookUp"),
            None,
        ];
        assert_eq!(
            tidy_separators(&items),
            vec![false, false, true, true, false, false, false, true, false]
        );
        assert_eq!(tidy_separators(&[None, None]), vec![false, false]);
        assert!(tidy_separators(&[]).is_empty());
    }

    #[test]
    fn measurements_parse_strictly() {
        assert_eq!(
            parse_measurement("600,480,1234"),
            Some(Measurement {
                content_width: 600.,
                viewport_width: 480.,
                height: 1234.
            })
        );
        assert_eq!(parse_measurement(" 1, 2, 3 ").map(|m| m.height), Some(3.));
        for bad in [
            "", "1,2", "1,2,3,4", "a,b,c", "1,-2,3", "NaN,1,1", "inf,1,1",
        ] {
            assert_eq!(parse_measurement(bad), None, "{bad}");
        }
    }

    #[test]
    fn wide_mail_is_zoomed_to_fit_then_measured() {
        let wide = Measurement {
            content_width: 600.,
            viewport_width: 450.,
            height: 2000.,
        };
        assert_eq!(fit_step(wide, 1.), FitStep::Zoom(0.75));
        // At 0.75 the 600-pixel layout fits the (now 600 CSS pixel) view.
        let fitted = Measurement {
            content_width: 600.,
            viewport_width: 600.,
            height: 2000.,
        };
        assert_eq!(fit_step(fitted, 0.75), FitStep::Height(1500.));
        // Never below the floor: a 2000-pixel layout scrolls sideways.
        let huge = Measurement {
            content_width: 2000.,
            viewport_width: 400.,
            height: 100.,
        };
        assert_eq!(fit_step(huge, 1.), FitStep::Zoom(MIN_ZOOM));
        assert_eq!(fit_step(huge, MIN_ZOOM), FitStep::Height(50.));
        // Fluid mail is left alone.
        let fluid = Measurement {
            content_width: 480.,
            viewport_width: 480.,
            height: 321.4,
        };
        assert_eq!(fit_step(fluid, 1.), FitStep::Height(322.));
        // Bounded.
        let tall = Measurement {
            content_width: 10.,
            viewport_width: 10.,
            height: 1e12,
        };
        assert_eq!(fit_step(tall, 1.), FitStep::Height(MAX_HEIGHT));
        let empty = Measurement {
            content_width: 0.,
            viewport_width: 0.,
            height: 0.,
        };
        assert_eq!(fit_step(empty, 1.), FitStep::Height(1.));
    }
}

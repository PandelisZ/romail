//! **(Round 4, reader: R3, R15, R17)** Pure link helpers shared by the HTML /
//! plain-text converter (`rumomail-gmail::mime::render`) and the reader
//! (`rumomail-app::ui::reader`), so both agree on what a domain is, what a
//! link should be labelled and where a tracking redirect really goes.
//!
//! Owner this round: **reader**. Everything here is pure, bounded in the
//! input length ([`MAX_URL_BYTES`]) and never touches the network: redirect
//! unwrapping reads only the URL itself.
//!
//! **Security.** These helpers only *describe* links. They never decide
//! that a link is safe to open (the reader's `is_safe_link` does, on the
//! sanitised target). Unwrapping never yields anything but an `http(s)` URL.
//! The phishing check ([`link_mismatch`]) compares what a label names with
//! the real destination behind any redirect; [`resolve_redirect`] says
//! whether the redirector is a well-known service that surely forwards
//! there (`trusted`), so the reader can name any other redirector next to a
//! label that shows the destination.

/// Longest URL any helper looks at; longer input is treated as opaque.
pub const MAX_URL_BYTES: usize = 8 * 1024;

/// How many redirect layers [`unwrap_redirect`] peels (Google around
/// SafeLinks around a click tracker, and so on).
const MAX_UNWRAP_DEPTH: usize = 4;

// ---------------------------------------------------------------------------
// Parsing (deliberately small: http, https and mailto only)
// ---------------------------------------------------------------------------

/// The pieces of an absolute `http(s)` URL: lower-case scheme and host
/// (user info and port removed), and everything after the authority.
struct WebUrl<'a> {
    host: String,
    /// Path, query and fragment, starting with `/`, `?` or `#` (or empty).
    rest: &'a str,
}

fn parse_web(url: &str) -> Option<WebUrl<'_>> {
    if url.len() > MAX_URL_BYTES {
        return None;
    }
    let url = url.trim();
    let colon = url.find("://")?;
    let scheme = &url[..colon];
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let after = &url[colon + 3..];
    let end = after.find(['/', '?', '#', '\\']).unwrap_or(after.len());
    let authority = &after[..end];
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = if host.starts_with('[') {
        // IPv6 literal: keep the brackets, drop the port.
        host.split(']').next().map(|h| format!("{h}]"))?
    } else {
        host.split(':').next().unwrap_or_default().to_owned()
    };
    let host = host.trim_end_matches('.').to_lowercase();
    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    Some(WebUrl {
        host,
        rest: &after[end..],
    })
}

/// The host a link goes to, `www.` removed, lower case; for `mailto:` the
/// domain of the (first) address.
pub fn target_host(url: &str) -> Option<String> {
    if url.len() > MAX_URL_BYTES {
        return None;
    }
    let trimmed = url.trim();
    if trimmed.len() > 7 && trimmed[..7].eq_ignore_ascii_case("mailto:") {
        let address = trimmed[7..].split(['?', ',']).next().unwrap_or_default();
        let address = percent_decode(address);
        let domain = address.rsplit_once('@')?.1.trim().to_lowercase();
        return (!domain.is_empty()).then_some(domain);
    }
    let web = parse_web(trimmed)?;
    Some(strip_www(&web.host).to_owned())
}

fn strip_www(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `%XX` decoding; invalid sequences stay as they are, invalid UTF-8 is
/// replaced.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The value of query parameter `name` (first occurrence), percent-decoded
/// with `+` as a space.
fn query_param(rest: &str, names: &[&str]) -> Option<String> {
    let query = rest.split_once('?')?.1;
    let query = query.split('#').next().unwrap_or_default();
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if names.iter().any(|name| key.eq_ignore_ascii_case(name)) && !value.is_empty() {
            return Some(percent_decode(&value.replace('+', " ")));
        }
    }
    None
}

/// The result of an unwrap is a link like any other: absolute http(s), a
/// host, no whitespace or control characters.
fn plausible_destination(candidate: &str) -> Option<String> {
    let candidate = candidate.trim();
    if candidate.len() > MAX_URL_BYTES
        || candidate
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let web = parse_web(candidate)?;
    web.host.contains('.').then(|| candidate.to_owned())
}

fn is_google_host(host: &str) -> bool {
    let host = strip_www(host);
    host == "google.com"
        || host.starts_with("google.")
        || host.ends_with(".google.com")
        || (host.contains(".google.") && !host.contains(".google.example"))
}

/// urldefense (Proofpoint) v3: `https://urldefense.com/v3/__<url>__;<b64>!!…`.
/// Characters that would have broken the wrapper are replaced by `*` and
/// listed, base64url-encoded, after `__;`.
fn unwrap_urldefense_v3(rest: &str) -> Option<String> {
    let body = rest.strip_prefix("/v3/__")?;
    let (wrapped, tail) = body.split_once("__;")?;
    if !wrapped.contains('*') {
        return Some(wrapped.to_owned());
    }
    let encoded = tail.split('!').next().unwrap_or_default();
    let replacements = base64url_decode(encoded)?;
    let replacements = String::from_utf8(replacements).ok()?;
    let mut chars = replacements.chars();
    let mut out = String::with_capacity(wrapped.len());
    for c in wrapped.chars() {
        if c == '*' {
            out.push(chars.next()?);
        } else {
            out.push(c);
        }
    }
    Some(out)
}

/// urldefense v2: `?u=https-3A__example.com_path&d=…` (`-XX` is a hex
/// escape, `_` a slash).
fn unwrap_urldefense_v2(rest: &str) -> Option<String> {
    if !rest.starts_with("/v2/url") {
        return None;
    }
    let query = rest.split_once('?')?.1;
    let value = query.split('&').find_map(|pair| pair.strip_prefix("u="))?;
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'_' => {
                out.push(b'/');
                i += 1;
            }
            b'-' => {
                match (
                    bytes.get(i + 1).copied().and_then(hex_value),
                    bytes.get(i + 2).copied().and_then(hex_value),
                ) {
                    (Some(h), Some(l)) => {
                        out.push(h * 16 + l);
                        i += 3;
                    }
                    _ => {
                        out.push(b'-');
                        i += 1;
                    }
                }
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    fn value(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        } as u32)
    }
    let input = input.trim_end_matches('=');
    if input.len() > MAX_URL_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0;
    for &c in input.as_bytes() {
        buffer = (buffer << 6) | value(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// A real Google host (`google.com`, `google.de`, `google.co.uk`,
/// `google.com.au`), not merely one that starts with "google.".
fn is_real_google_host(host: &str) -> bool {
    let host = strip_www(host);
    let Some(suffix) = host.strip_prefix("google.") else {
        return false;
    };
    let country = |cc: &str| cc.len() == 2 && cc.bytes().all(|b| b.is_ascii_lowercase());
    suffix == "com"
        || country(suffix)
        || suffix
            .strip_prefix("co.")
            .or_else(|| suffix.strip_prefix("com."))
            .is_some_and(country)
}

/// Whether one layer, `web`, is a redirect run by a well-known service
/// that really forwards to the destination it carries: Google `/url`,
/// Outlook SafeLinks, Proofpoint URL Defense, LinkedIn's and Facebook's
/// outbound-link pages and Slack's redirect. Any other "redirect" is just a
/// host that names a destination and may go elsewhere.
fn is_trusted_layer(web: &WebUrl<'_>) -> bool {
    let host = strip_www(&web.host);
    let path = web.rest;
    (is_real_google_host(host) && path.starts_with("/url"))
        || host.ends_with(".safelinks.protection.outlook.com")
        || host == "urldefense.com"
        || host == "urldefense.proofpoint.com"
        || (host == "linkedin.com"
            && (path.starts_with("/redir/") || path.starts_with("/safety/go")))
        || (matches!(
            host,
            "l.facebook.com" | "lm.facebook.com" | "l.messenger.com" | "l.instagram.com"
        ) && path.starts_with("/l.php"))
        || (host == "slack-redir.net" && path.starts_with("/link"))
}

/// Whether `url` is a redirect run by a well-known service, every layer of
/// it ([`is_trusted_layer`]). Only for these may the reader show the
/// destination as if it were the link; any other redirect is shown with
/// the host that opens first.
pub fn is_trusted_redirect(url: &str) -> bool {
    resolve_redirect(url).is_some_and(|redirect| redirect.trusted)
}

/// Query parameters that hold the destination of a generic redirect.
const REDIRECT_PARAMS: &[&str] = &[
    "url",
    "u",
    "redirect",
    "redirect_url",
    "redirectUrl",
    "redir",
    "target",
    "dest",
    "destination",
    "goto",
    "link",
    "to",
    "r",
];

/// Paths whose `url=`-style parameter names something other than where
/// the link goes: share buttons ("share this page") and sign-in pages
/// ("come back here afterwards").
fn is_share_or_sign_in(path: &str) -> bool {
    let path = path
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    [
        "share",
        "intent",
        "login",
        "signin",
        "sign-in",
        "sign_in",
        "logout",
        "oauth",
        "authorize",
        "search",
    ]
    .iter()
    .any(|word| path.contains(word))
}

/// The value of a redirect parameter when it holds an `http(s)` URL,
/// decoding a second time when the tracker double-encoded it.
fn http_value(value: String) -> Option<String> {
    let lower = value.trim_start().to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        Some(value)
    } else if lower.starts_with("http%3a") || lower.starts_with("https%3a") {
        let decoded = percent_decode(&value);
        let lower = decoded.trim_start().to_ascii_lowercase();
        (lower.starts_with("http://") || lower.starts_with("https://")).then_some(decoded)
    } else {
        None
    }
}

/// A click tracker that carries its destination base64-encoded as a path
/// segment (`/c/aHR0cHM6Ly9zaG9wLmV4YW1wbGUvc2FsZQ==`). Only a segment
/// that decodes, as a whole, to text starting with `http(s)://` counts:
/// opaque ids decode to noise and are left alone.
fn unwrap_base64_path(rest: &str) -> Option<String> {
    let path = rest.split(['?', '#']).next().unwrap_or_default();
    path.split('/')
        .flat_map(|segment| segment.split('.'))
        .filter(|piece| piece.len() >= 16)
        .find_map(|piece| {
            let bytes = base64url_decode(piece)?;
            let text = String::from_utf8(bytes).ok()?;
            let lower = text.get(..8)?.to_ascii_lowercase();
            (lower.starts_with("http://") || lower.starts_with("https://")).then_some(text)
        })
}

/// One layer of unwrapping.
fn unwrap_once(url: &str) -> Option<String> {
    let web = parse_web(url)?;
    let host = web.host.as_str();
    let candidate = if is_google_host(host) && web.rest.starts_with("/url") {
        query_param(web.rest, &["q", "url"])
    } else if host.ends_with("safelinks.protection.outlook.com") {
        query_param(web.rest, &["url"])
    } else if host == "urldefense.com"
        || host == "urldefense.proofpoint.com"
        || host.split('.').next() == Some("urldefense")
    {
        unwrap_urldefense_v3(web.rest).or_else(|| unwrap_urldefense_v2(web.rest))
    } else if is_share_or_sign_in(web.rest) {
        None
    } else {
        // Generic redirectors: a parameter that holds a whole http(s) URL,
        // or a path segment that is one, base64-encoded.
        query_param(web.rest, REDIRECT_PARAMS)
            .and_then(http_value)
            .or_else(|| unwrap_base64_path(web.rest))
    };
    candidate.and_then(|c| plausible_destination(&c))
}

/// Where a redirect leads, decoded locally (see [`resolve_redirect`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redirect {
    /// The innermost destination: an absolute `http(s)` URL.
    pub destination: String,
    /// The host the original link opens first (lower case, `www.`
    /// removed): the redirector.
    pub via: String,
    /// Every layer is a well-known service that really forwards
    /// ([`is_trusted_layer`]).
    pub trusted: bool,
}

/// The real destination of a tracking redirect, decoded locally with no
/// network: Google `/url?q=`, Outlook SafeLinks `?url=`, urldefense v2 and
/// v3, LinkedIn and Facebook `l.php?u=` outbound pages, Slack's redirect,
/// generic `url=` / `u=` / `redirect=` / `target=` / `dest=` parameters
/// holding an http(s) URL and base64 path segments that decode to one.
/// Nested redirects are peeled up to [`MAX_UNWRAP_DEPTH`] layers. `None`
/// when `url` is not a redirect we understand; the destination is never
/// anything but `http(s)`.
pub fn resolve_redirect(url: &str) -> Option<Redirect> {
    if url.len() > MAX_URL_BYTES {
        return None;
    }
    let first = parse_web(url)?;
    let via = strip_www(&first.host).to_owned();
    let mut trusted = is_trusted_layer(&first);
    let mut current = unwrap_once(url)?;
    for _ in 1..MAX_UNWRAP_DEPTH {
        let Some(next) = unwrap_once(&current) else {
            break;
        };
        trusted &= parse_web(&current).is_some_and(|web| is_trusted_layer(&web));
        current = next;
    }
    Some(Redirect {
        destination: current,
        via,
        trusted,
    })
}

/// The destination of [`resolve_redirect`] alone.
pub fn unwrap_redirect(url: &str) -> Option<String> {
    resolve_redirect(url).map(|redirect| redirect.destination)
}

/// The host a link really leads to: through any redirect we can decode
/// ([`resolve_redirect`]), else the link's own ([`target_host`]).
pub fn destination_host(url: &str) -> Option<String> {
    unwrap_redirect(url)
        .and_then(|real| target_host(&real))
        .or_else(|| target_host(url))
}

// ---------------------------------------------------------------------------
// Labels
// ---------------------------------------------------------------------------

/// Rough advance of `c` in ems of a proportional UI font: enough to keep
/// a label of wide letters ("WWW", CJK) as short on screen as one of
/// average letters.
fn char_em(c: char) -> f32 {
    match c {
        'i' | 'j' | 'l' | 'I' | '.' | ',' | ':' | ';' | '!' | '|' | '\'' | '/' | 'f' | 't'
        | 'r' | '1' | '(' | ')' | '[' | ']' => 0.32,
        'm' | 'w' | 'M' | 'W' | '@' | '%' | '&' | '…' => 0.9,
        'A'..='Z' => 0.7,
        c if c.is_ascii() => 0.56,
        // CJK, emoji and other wide scripts.
        c if (c as u32) >= 0x1100 => 1.0,
        _ => 0.6,
    }
}

/// Whether `text` is at most `max` characters and about `0.6 * max` ems
/// wide: the size of a [`display_label`] of `max` characters.
pub fn label_fits(text: &str, max: usize) -> bool {
    text.chars().count() <= max && text.chars().map(char_em).sum::<f32>() <= max as f32 * 0.6
}

/// Cut `text` to at most `max` characters and about `0.6 * max` ems of
/// width ([`label_fits`]), ending in `…` when cut.
fn ellipsize(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if label_fits(text, max) {
        return text.to_owned();
    }
    let budget = max as f32 * 0.6;
    let room = budget - char_em('…');
    let mut out = String::new();
    let mut width = 0.;
    for (count, c) in text.chars().enumerate() {
        width += char_em(c);
        if count + 1 >= max || width > room {
            break;
        }
        out.push(c);
    }
    // A cut right after a separator reads better without it.
    let trimmed = out.trim_end_matches(['/', '-', '_', '.', ' ']).len();
    out.truncate(trimmed);
    out.push('…');
    out
}

/// What a link should show instead of a raw URL (R3): host plus a trimmed
/// path, e.g. `paperline.letters.example/p/the-quiet-econ…`, at most
/// `max_chars` characters. The full destination goes in the tooltip.
pub fn display_label(url: &str, max_chars: usize) -> String {
    let trimmed = url.trim();
    if trimmed.len() > 7 && trimmed[..7].eq_ignore_ascii_case("mailto:") {
        let address = trimmed[7..].split('?').next().unwrap_or_default();
        return ellipsize(&percent_decode(address), max_chars);
    }
    let Some(web) = parse_web(trimmed) else {
        return ellipsize(trimmed, max_chars);
    };
    let host = strip_www(&web.host);
    // Path only: a query string or fragment is noise in a label.
    let path = web.rest.split(['?', '#']).next().unwrap_or_default();
    let path = percent_decode(path);
    let path = path.trim_end_matches('/');
    let readable: String = path
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    let mut label = format!("{host}{readable}");
    if readable.is_empty() && web.rest.contains('?') {
        label.push_str("/…");
    }
    ellipsize(&label, max_chars)
}

/// Whether a link's visible text is the URL itself (or its display form),
/// so the reader may replace it with [`display_label`].
pub fn label_is_url(label: &str, url: &str) -> bool {
    let label = label.trim();
    if label.is_empty() || label.contains(char::is_whitespace) {
        return false;
    }
    let lower = label.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || (lower.starts_with("www.") && target_host(url).is_some())
        || label == url.trim()
}

// ---------------------------------------------------------------------------
// Domains in visible text (R15, R17)
// ---------------------------------------------------------------------------

/// Generic top-level domains common enough to appear in mail, plus the
/// reserved `example` / `test` names used in documentation and tests.
const GENERIC_TLDS: &[&str] = &[
    "com",
    "net",
    "org",
    "edu",
    "gov",
    "mil",
    "int",
    "info",
    "biz",
    "name",
    "pro",
    "aero",
    "coop",
    "museum",
    "mobi",
    "asia",
    "tel",
    "travel",
    "jobs",
    "cat",
    "post",
    "app",
    "dev",
    "page",
    "blog",
    "shop",
    "store",
    "online",
    "site",
    "tech",
    "xyz",
    "club",
    "top",
    "link",
    "cloud",
    "news",
    "email",
    "live",
    "life",
    "world",
    "today",
    "one",
    "global",
    "agency",
    "digital",
    "network",
    "solutions",
    "services",
    "systems",
    "company",
    "team",
    "studio",
    "design",
    "media",
    "group",
    "social",
    "space",
    "website",
    "web",
    "wiki",
    "zone",
    "works",
    "money",
    "finance",
    "bank",
    "insurance",
    "law",
    "legal",
    "health",
    "care",
    "clinic",
    "tours",
    "events",
    "fun",
    "games",
    "game",
    "help",
    "support",
    "download",
    "review",
    "academy",
    "center",
    "church",
    "city",
    "community",
    "computer",
    "consulting",
    "dating",
    "deals",
    "directory",
    "education",
    "energy",
    "engineering",
    "estate",
    "exchange",
    "expert",
    "express",
    "fashion",
    "financial",
    "fitness",
    "foundation",
    "fund",
    "gallery",
    "gift",
    "gifts",
    "gold",
    "golf",
    "guide",
    "guru",
    "holdings",
    "house",
    "institute",
    "international",
    "investments",
    "kitchen",
    "land",
    "limited",
    "management",
    "marketing",
    "partners",
    "photo",
    "photography",
    "photos",
    "pictures",
    "plus",
    "productions",
    "properties",
    "property",
    "recipes",
    "rentals",
    "repair",
    "report",
    "restaurant",
    "run",
    "sale",
    "school",
    "science",
    "shoes",
    "show",
    "software",
    "style",
    "supply",
    "tax",
    "technology",
    "tips",
    "tools",
    "town",
    "toys",
    "training",
    "university",
    "vacations",
    "ventures",
    "video",
    "vision",
    "watch",
    "wedding",
    "wine",
    "work",
    "art",
    "bike",
    "build",
    "business",
    "careers",
    "chat",
    "codes",
    "coffee",
    "cool",
    "credit",
    "domains",
    "earth",
    "eco",
    "family",
    "film",
    "fit",
    "gmbh",
    "host",
    "hosting",
    "inc",
    "ink",
    "lol",
    "ltd",
    "market",
    "mba",
    "moe",
    "ninja",
    "observer",
    "party",
    "pet",
    "pub",
    "rocks",
    "security",
    "shopping",
    "ski",
    "sucks",
    "systems",
    "tickets",
    "tube",
    "vip",
    "vote",
    "wtf",
    "zip",
    "mov",
    "new",
    "google",
    "amazon",
    "apple",
    "microsoft",
    "example",
    "test",
    "onion",
];

/// Two-letter country-code TLDs in use.
const COUNTRY_TLDS: &str = "ac ad ae af ag ai al am ao aq ar as at au aw ax az ba bb bd be bf bg bh bi bj bm bn bo br bs bt bw by bz ca cc cd cf cg ch ci ck cl cm cn co cr cu cv cw cx cy cz de dj dk dm do dz ec ee eg er es et eu fi fj fk fm fo fr ga gd ge gf gg gh gi gl gm gn gp gq gr gs gt gu gw gy hk hm hn hr ht hu id ie il im in io iq ir is it je jm jo jp ke kg kh ki km kn kp kr kw ky kz la lb lc li lk lr ls lt lu lv ly ma mc md me mg mh mk ml mm mn mo mp mq mr ms mt mu mv mw mx my mz na nc ne nf ng ni nl no np nr nu nz om pa pe pf pg ph pk pl pm pn pr ps pt pw py qa re ro rs ru rw sa sb sc sd se sg sh si sk sl sm sn so sr ss st sv sx sy sz tc td tf tg th tj tk tl tm tn to tr tt tv tw tz ua ug uk us uy uz va vc ve vg vi vn vu wf ws ye yt za zm zw";

/// Common file extensions. A path-less `name.ext` whose extension is one of
/// these is a file name, not a domain, unless the extension is also a
/// country TLD and the name looks like a host (lower case, no `_`).
const FILE_EXTENSIONS: &[&str] = &[
    "md", "mdx", "rs", "py", "txt", "json", "yml", "yaml", "toml", "lock", "js", "mjs", "ts",
    "tsx", "jsx", "c", "h", "cc", "cpp", "hpp", "go", "rb", "java", "kt", "swift", "sh", "bash",
    "zsh", "css", "scss", "html", "htm", "xml", "csv", "log", "ini", "cfg", "conf", "pdf", "png",
    "jpg", "jpeg", "gif", "svg", "zip", "gz", "tar", "tgz", "ics", "eml", "doc", "docx", "xls",
    "xlsx", "ppt", "pptx", "sql", "patch", "diff", "lua", "php", "pl", "dart", "ex", "exs", "erl",
    "hs", "ml", "vue", "rst", "gradle", "plist", "nix", "cs", "bat", "ps1", "exe", "dll", "bin",
    "dmg", "pkg", "iso", "wasm", "env", "o", "a", "so",
];

/// Whether `tld` (lower case) is a top-level domain we recognise.
pub fn is_known_tld(tld: &str) -> bool {
    if tld.starts_with("xn--") && tld.len() > 4 {
        return true;
    }
    if !tld.chars().all(|c| c.is_ascii_lowercase()) {
        return false;
    }
    if tld.len() == 2 {
        return COUNTRY_TLDS.split(' ').any(|cc| cc == tld);
    }
    GENERIC_TLDS.contains(&tld)
}

/// Characters around a token that are punctuation, not part of a domain.
fn trim_token(token: &str) -> &str {
    let token = token.trim_start_matches(|c: char| {
        matches!(
            c,
            '(' | '<' | '[' | '{' | '"' | '\'' | '«' | '“' | '‘' | '*' | '_'
        )
    });
    let mut token = token;
    while let Some(last) = token.chars().next_back() {
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '>' | ']' | '}' | '"' | '\'' | '»' | '”' | '’'
            | '*' | '_' => true,
            ')' => !token.contains('('),
            _ => false,
        };
        if !strip {
            break;
        }
        token = &token[..token.len() - last.len_utf8()];
    }
    token
}

/// The domain a single whitespace-free token names, if it names one.
/// `allow_email`: `support@paypal.com` names `paypal.com`.
fn token_domain(token: &str, allow_email: bool) -> Option<String> {
    let token = trim_token(token);
    if token.is_empty() || token.len() > MAX_URL_BYTES {
        return None;
    }
    let lower = token.to_lowercase();
    let (explicit, rest) = if let Some(rest) = lower.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = lower.strip_prefix("http://") {
        (true, rest)
    } else if lower.contains("://") {
        return None;
    } else {
        (false, lower.as_str())
    };
    let authority_end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let has_path = authority_end < rest.len() && rest.len() > authority_end + 1;
    let host = if authority.contains('@') {
        if !explicit && !allow_email {
            return None;
        }
        authority.rsplit('@').next().unwrap_or_default()
    } else {
        authority
    };
    let host = host.split(':').next().unwrap_or_default();
    let www = host.starts_with("www.");
    let host = strip_www(host).trim_end_matches('.');
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2
        || labels
            .iter()
            .any(|l| l.is_empty() || l.starts_with('-') || l.ends_with('-'))
        || !host
            .chars()
            .all(|c| c.is_alphanumeric() || c == '.' || c == '-')
    {
        return None;
    }
    let tld = *labels.last()?;
    if !is_known_tld(tld) {
        return None;
    }
    // `CHANGELOG.md`, `main.py`: a file name, not a site. Only a bare
    // `name.ext` qualifies; a scheme, `www.` or a path says "web address".
    if !explicit && !www && !has_path && labels.len() == 2 && FILE_EXTENSIONS.contains(&tld) {
        let original_name = trim_token(token).split('.').next().unwrap_or_default();
        let looks_like_host = original_name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        let country = tld.len() == 2 && is_known_tld(tld);
        if !(country && looks_like_host) {
            return None;
        }
    }
    Some(host.to_owned())
}

/// Every domain the visible text of a link names, in order. A URL in the
/// text that is itself a redirect names where it leads.
fn domains_in_label(label: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in label.split_whitespace().take(64) {
        let core = trim_token(token);
        let lower = core.get(..8).unwrap_or(core).to_ascii_lowercase();
        let redirected = (lower.starts_with("http://") || lower.starts_with("https://"))
            .then(|| unwrap_redirect(core))
            .flatten()
            .and_then(|real| target_host(&real));
        if let Some(domain) = redirected.or_else(|| token_domain(token, true))
            && !out.contains(&domain)
        {
            out.push(domain);
        }
    }
    out
}

/// Whether `label` (visible link text) names a domain (R15): its last
/// label is a real TLD and it is not a file name such as `CHANGELOG.md`.
/// Returns the lower-case host it names (`www.` removed). A label with
/// spaces ("Visit paypal.com today") is scanned for a domain-like word.
pub fn domain_in_label(label: &str) -> Option<String> {
    if label.len() > MAX_URL_BYTES {
        return None;
    }
    domains_in_label(label).into_iter().next()
}

/// Whether the visible `label` names a different site than the link goes
/// to (phishing check, R15). The site a link goes to is its real
/// destination, through any redirect we can decode ([`resolve_redirect`]):
/// "docs.example.org" on a Google redirect to docs.example.org is fine,
/// "paypal.com" on a Google redirect to evil.example is not. Through a
/// redirector that is not a well-known one, the redirector's own host is
/// accepted too (the click opens it first; the reader names it next to the
/// link). Any other domain the label names is a mismatch, even inside a
/// sentence ("Visit paypal.com today"); file names are not domains.
pub fn link_mismatch(label: &str, target: &str) -> bool {
    if label.len() > MAX_URL_BYTES {
        return false;
    }
    if label.trim() == target.trim() {
        // The text is the link itself.
        return false;
    }
    let Some(opens) = target_host(target) else {
        return false;
    };
    let redirect = resolve_redirect(target);
    let real = redirect
        .as_ref()
        .and_then(|redirect| target_host(&redirect.destination));
    let accepted = |shown: &str| match (&redirect, &real) {
        (Some(redirect), Some(real)) => shown == real || (!redirect.trusted && shown == opens),
        _ => shown == opens,
    };
    domains_in_label(label).iter().any(|shown| !accepted(shown))
}

/// Whether a bare token in plain text should be linkified as a domain
/// (`northwind.example/onboarding`, R17): known TLD, no spaces, no scheme
/// (those are linked anyway), not an e-mail address or a file name.
/// Returns the `https://` URL to link to.
pub fn bare_domain_link(token: &str) -> Option<String> {
    let token = trim_token(token);
    if token.contains(char::is_whitespace)
        || token.contains('@')
        || token.contains("://")
        || token.len() > MAX_URL_BYTES
        // A leading dot or a version number ("v1.2.io") is not an address.
        || token.starts_with('.')
    {
        return None;
    }
    token_domain(token, false)?;
    Some(format!("https://{token}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn percent_encode_all(text: &str) -> String {
        text.bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b == b'.' || b == b'-' {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect()
    }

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

    #[test]
    fn only_well_known_redirectors_are_trusted() {
        assert!(is_trusted_redirect(
            "https://www.google.com/url?q=https://northwind.example/x&sa=D"
        ));
        assert!(is_trusted_redirect(
            "https://www.google.co.uk/url?q=https://northwind.example/x"
        ));
        assert!(is_trusted_redirect(
            "https://eur01.safelinks.protection.outlook.com/?url=https%3A%2F%2Fnorthwind.example%2Fx&data=1"
        ));
        assert!(is_trusted_redirect(
            "https://urldefense.com/v3/__https://portal.example.com/login__;!!ABC!x$"
        ));
        assert!(is_trusted_redirect(
            "https://www.linkedin.com/redir/redirect?url=https%3A%2F%2Fblog.example%2Fpost&urlhash=x"
        ));
        assert!(is_trusted_redirect(
            "https://l.facebook.com/l.php?u=https%3A%2F%2Fshop.example%2F&h=AT0x"
        ));
        assert!(is_trusted_redirect(
            "https://slack-redir.net/link?url=https%3A%2F%2Fstatus.example%2Fincident"
        ));
        // Trust needs every layer: Google around an unknown tracker is not.
        assert!(!is_trusted_redirect(
            "https://www.google.com/url?q=https%3A%2F%2Fclick.mailer.example%2Ft%3Fu%3Dhttps%253A%252F%252Fshop.example%252F"
        ));
        // Look-alikes and generic parameters name a destination but are
        // not trusted to go there.
        for url in [
            "https://google.evil.example/url?q=https://bank.example/",
            "https://www.google.example/url?q=https://bank.example/",
            "https://evil.example/?url=https://bank.example/",
            "https://safelinks.protection.outlook.com.evil.example/?url=https://bank.example/",
            "https://urldefense.evil.example/v3/__https://bank.example/__;!!x$",
            "https://www.google.com/search?q=https://bank.example/",
            "https://l.facebook.com.evil.example/l.php?u=https://bank.example/",
            "https://evil.example/linkedin.com/redir/redirect?url=https://bank.example/",
        ] {
            assert!(!is_trusted_redirect(url), "{url}");
        }
        let redirect =
            resolve_redirect("https://www.google.example/url?q=https://docs.example.org/d")
                .unwrap();
        assert_eq!(redirect.destination, "https://docs.example.org/d");
        assert_eq!(redirect.via, "google.example");
        assert!(!redirect.trusted);
        // A urldefense-style wrapper under another name still unwraps (for
        // the tooltip), it is just not trusted.
        assert_eq!(
            unwrap_redirect(
                "https://urldefense.example/v3/__https://vendor.example/pricing__;!!AB!x$"
            )
            .as_deref(),
            Some("https://vendor.example/pricing")
        );
    }

    #[test]
    fn display_labels_are_host_and_trimmed_path() {
        assert_eq!(
            display_label(
                "https://paperline.letters.example/p/the-quiet-economics-of-small-things?utm_source=x&token=eyJ1c2VyIjoxfQ",
                44
            ),
            "paperline.letters.example/p/the-quiet-econo…"
        );
        assert_eq!(display_label("https://www.example.com/", 40), "example.com");
        assert_eq!(
            display_label("https://example.com/?a=1", 40),
            "example.com/…"
        );
        assert_eq!(
            display_label("https://example.com/caf%C3%A9/menu", 40),
            "example.com/café/menu"
        );
        assert_eq!(
            display_label("mailto:ada@example.com?subject=Hi", 40),
            "ada@example.com"
        );
        for max in [1, 5, 12, 30] {
            let label = display_label("https://a-very-long-host-name.example.com/and/a/path", max);
            assert!(label.chars().count() <= max, "{label} > {max}");
        }
        // Bidi controls in a decoded path never reach the label.
        assert!(!display_label("https://e.example/%E2%80%AEtxt.exe", 40).contains('\u{202E}'));
    }

    #[test]
    fn known_redirectors_unwrap_locally() {
        assert_eq!(
            unwrap_redirect(
                "https://www.google.com/url?q=https://docs.example.org/guide%3Fpage%3D2&sa=D&ust=1&usg=AOv"
            )
            .as_deref(),
            Some("https://docs.example.org/guide?page=2")
        );
        assert_eq!(
            unwrap_redirect(
                "https://eur01.safelinks.protection.outlook.com/?url=https%3A%2F%2Fnorthwind.example%2Fwiki%2FMail%2BMigration&data=05%7C01&reserved=0"
            )
            .as_deref(),
            Some("https://northwind.example/wiki/Mail+Migration")
        );
        assert_eq!(
            unwrap_redirect(
                "https://urldefense.com/v3/__https://portal.example.com/login?next=*2Fhome__;JQ!!ABC123!xyz$"
            )
            .as_deref(),
            Some("https://portal.example.com/login?next=%2Fhome")
        );
        assert_eq!(
            unwrap_redirect(
                "https://urldefense.proofpoint.com/v2/url?u=https-3A__example.com_path-3Fa-3D1&d=DwMF&c=x"
            )
            .as_deref(),
            Some("https://example.com/path?a=1")
        );
        assert_eq!(
            unwrap_redirect(
                "https://click.mailer.example/track?u=https%3A%2F%2Fshop.example%2Fsale&id=9"
            )
            .as_deref(),
            Some("https://shop.example/sale")
        );
        // Nested: Google around SafeLinks.
        let inner = "https%3A%2F%2Feur01.safelinks.protection.outlook.com%2F%3Furl%3Dhttps%253A%252F%252Fnorthwind.example%252Fx";
        assert_eq!(
            unwrap_redirect(&format!("https://www.google.com/url?q={inner}")).as_deref(),
            Some("https://northwind.example/x")
        );
        // Nested three deep: SafeLinks around urldefense v2 around a tracker.
        let tracker = "https%3A%2F%2Fclick.mailer.example%2Ft%3Fu%3Dhttps%253A%252F%252Fshop.example%252Fsale";
        let defended = format!("https://urldefense.proofpoint.com/v2/url?u={}&d=x", {
            // urldefense v2 spells `%` as `-25` and `/` as `_`.
            "https-3A__click.mailer.example_t-3Fu-3Dhttps-253A-252F-252Fshop.example-252Fsale"
        });
        let safelinks = format!(
            "https://eur01.safelinks.protection.outlook.com/?url={}&data=1",
            defended
                .replace('%', "%25")
                .replace(':', "%3A")
                .replace('/', "%2F")
                .replace('?', "%3F")
                .replace('&', "%26")
                .replace('=', "%3D")
        );
        assert_eq!(
            unwrap_redirect(&safelinks).as_deref(),
            Some("https://shop.example/sale")
        );
        assert_eq!(
            unwrap_redirect(&format!("https://t.example/c?u={tracker}")).as_deref(),
            Some("https://shop.example/sale")
        );
        // LinkedIn, Facebook, Slack.
        assert_eq!(
            unwrap_redirect(
                "https://www.linkedin.com/redir/redirect?url=https%3A%2F%2Fblog.example%2Fpost%3Fid%3D7&urlhash=Ab"
            )
            .as_deref(),
            Some("https://blog.example/post?id=7")
        );
        assert_eq!(
            unwrap_redirect(
                "https://l.facebook.com/l.php?u=https%3A%2F%2Fshop.example%2Fsale&h=AT0x"
            )
            .as_deref(),
            Some("https://shop.example/sale")
        );
        assert_eq!(
            unwrap_redirect(
                "https://slack-redir.net/link?url=https%3A%2F%2Fstatus.example%2Fi%2F42"
            )
            .as_deref(),
            Some("https://status.example/i/42")
        );
        // Generic parameters: redirect=, target=, dest=, and a value the
        // tracker encoded twice.
        for (url, expected) in [
            (
                "https://go.example/out?redirect=https%3A%2F%2Fa.example%2F1",
                "https://a.example/1",
            ),
            (
                "https://go.example/out?id=4&target=https%3A%2F%2Fb.example%2F2",
                "https://b.example/2",
            ),
            (
                "https://go.example/out?dest=https://c.example/3",
                "https://c.example/3",
            ),
            (
                "https://go.example/out?url=https%253A%252F%252Fd.example%252F4",
                "https://d.example/4",
            ),
        ] {
            assert_eq!(unwrap_redirect(url).as_deref(), Some(expected), "{url}");
        }
        // A base64 path segment that decodes to a URL; an opaque one that
        // does not (corpus 15's marketing tracker) stays a tracker.
        assert_eq!(
            unwrap_redirect("https://click.example/c/aHR0cHM6Ly9zaG9wLmV4YW1wbGUvc2FsZT9pZD0x/x")
                .as_deref(),
            Some("https://shop.example/sale?id=1")
        );
        assert_eq!(
            unwrap_redirect(
                "https://click.mlsend.example/link/c/YT0yMjc0MDM5MzkzMzI3MTk2NTI4JmM9ejJ4OSZlPTE3MDUmYj0xNDQ4NjQ3NjQ0JmQ9cDZ3OGM2bg==.WbTzLcSw0oVtRVo_3uvSA5Z0AEHkpvX9BfVf3KZr9-4"
            ),
            None
        );
        // Share buttons and sign-in pages name a page, they do not go there.
        for url in [
            "https://www.facebook.com/sharer/sharer.php?u=https%3A%2F%2Fblog.example%2Fp",
            "https://twitter.example/intent/tweet?url=https%3A%2F%2Fblog.example%2Fp",
            "https://accounts.example/login?redirect=https%3A%2F%2Fapp.example%2F",
        ] {
            assert_eq!(unwrap_redirect(url), None, "{url}");
        }
        // Never to another scheme, at any depth.
        for url in [
            "https://www.google.com/url?q=data:text/html,hi",
            "https://l.facebook.com/l.php?u=javascript%3Aalert(1)",
            "https://slack-redir.net/link?url=mailto%3Aa%40b.example",
            "https://www.google.com/url?q=https%3A%2F%2Fgo.example%2F%3Furl%3Djavascript%253Aalert(1)",
            "https://click.example/c/amF2YXNjcmlwdDphbGVydCgxKS8vLy8v",
        ] {
            let real = unwrap_redirect(url);
            assert!(
                real.as_deref().is_none_or(|r| r.starts_with("https://")),
                "{url} -> {real:?}"
            );
        }
        // Bounded: a chain deeper than MAX_UNWRAP_DEPTH stops there.
        let mut chain = "https://end.example/".to_owned();
        for n in 0..10 {
            chain = format!(
                "https://hop{n}.example/r?url={}",
                percent_encode_all(&chain)
            );
        }
        let real = unwrap_redirect(&chain).unwrap();
        assert!(real.starts_with("https://hop"), "{real}");
        // Opaque click trackers and non-http destinations are left alone.
        assert_eq!(
            unwrap_redirect("https://click.parcel.example/ls/click?upn=u001.Qx8Vx2m"),
            None
        );
        assert_eq!(
            unwrap_redirect("https://www.google.com/url?q=javascript:alert(1)"),
            None
        );
        assert_eq!(
            unwrap_redirect("https://r.example/?url=file:///etc/passwd"),
            None
        );
        assert_eq!(unwrap_redirect("https://example.com/plain/page"), None);
        assert_eq!(unwrap_redirect("not a url"), None);
    }

    #[test]
    fn domains_in_labels_skip_file_names_and_find_words() {
        assert_eq!(domain_in_label("paypal.com").as_deref(), Some("paypal.com"));
        assert_eq!(
            domain_in_label("https://www.PayPal.com/signin").as_deref(),
            Some("paypal.com")
        );
        assert_eq!(
            domain_in_label("Visit paypal.com today").as_deref(),
            Some("paypal.com")
        );
        assert_eq!(
            domain_in_label("northwind.example/help").as_deref(),
            Some("northwind.example")
        );
        assert_eq!(
            domain_in_label("support@paypal.com").as_deref(),
            Some("paypal.com")
        );
        for not_a_domain in [
            "CHANGELOG.md",
            "README.md",
            "notes.txt",
            "app.js",
            "build_script.rs",
            "crates/mailroom-imap/src/idle.rs",
            "Click here",
            "e.g.",
            "v1.2.3",
            "Node.js",
            "3f1c2ab",
            "#812",
            "@mayaokafor",
            "4 files",
        ] {
            assert_eq!(domain_in_label(not_a_domain), None, "{not_a_domain}");
        }
        // A lower-case `name.cc` is a host: strictness wins over file names
        // when the extension is also a country TLD.
        assert_eq!(domain_in_label("docs.rs").as_deref(), Some("docs.rs"));
        assert_eq!(
            domain_in_label("www.config.py").as_deref(),
            Some("config.py")
        );
    }

    #[test]
    fn mismatches_are_flagged_strictly() {
        assert!(link_mismatch(
            "https://www.paypal.com/signin",
            "https://secure-paypa1-review.example/signin?session=1"
        ));
        assert!(link_mismatch(
            "paypal.com/myaccount/security",
            "https://secure-paypa1-review.example/v"
        ));
        assert!(link_mismatch(
            "Visit paypal.com today",
            "https://evil.example/"
        ));
        assert!(link_mismatch(
            "https://bank.example/login",
            "http://bank.example.evil.test/"
        ));
        assert!(link_mismatch(
            "paypal.com",
            "https://evil.example/paypal.com"
        ));
        assert!(link_mismatch(
            "support@paypal.com",
            "mailto:support@evil.example"
        ));
        // The check is against the real destination: a redirect to the
        // named site is fine, one to another site is not, whatever the
        // redirector.
        assert!(!link_mismatch(
            "shop.example",
            "https://click.mailer.example/t?u=https%3A%2F%2Fshop.example%2F"
        ));
        assert!(!link_mismatch(
            "docs.example.org/guide",
            "https://www.google.com/url?q=https://docs.example.org/guide&sa=D"
        ));
        assert!(link_mismatch(
            "paypal.com",
            "https://www.google.com/url?q=https://evil.example/&sa=D"
        ));
        assert!(link_mismatch(
            "paypal.com",
            "https://click.mailer.example/t?u=https%3A%2F%2Fevil.example%2F"
        ));
        // A well-known redirector's own name is not where it goes...
        assert!(link_mismatch(
            "google.com",
            "https://www.google.com/url?q=https://evil.example/"
        ));
        // ...an unknown one opens first, so naming it is not a lie.
        assert!(!link_mismatch(
            "click.mailer.example",
            "https://click.mailer.example/t?u=https%3A%2F%2Fshop.example%2F"
        ));
        // A raw redirect URL as the text names where it leads.
        assert!(!link_mismatch(
            "https://www.google.com/url?q=https://docs.example.org/guide",
            "https://www.google.com/url?q=https://docs.example.org/guide&sa=D&usg=x"
        ));
        assert!(link_mismatch(
            "https://www.google.com/url?q=https://paypal.com/",
            "https://www.google.com/url?q=https://evil.example/"
        ));
        assert!(!link_mismatch(
            "northwind.example/help",
            "https://www.northwind.example/help"
        ));
        assert!(!link_mismatch(
            "www.example.com",
            "https://example.com/welcome"
        ));
        assert!(!link_mismatch(
            "CHANGELOG.md",
            "https://github.com/o/r/files#diff-3"
        ));
        assert!(!link_mismatch("Click here", "https://example.com"));
        assert!(!link_mismatch("ada@example.com", "mailto:ada@example.com"));
        assert!(!link_mismatch("paypal.com", "javascript:alert(1)"));
        assert_eq!(
            target_host("https://user:pw@WWW.Example.com:8443/x").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            target_host("https://paypal.com@evil.example/x").as_deref(),
            Some("evil.example")
        );
    }

    #[test]
    fn bare_domains_link_only_with_a_known_tld() {
        assert_eq!(
            bare_domain_link("northwind.example/onboarding").as_deref(),
            Some("https://northwind.example/onboarding")
        );
        assert_eq!(
            bare_domain_link("(example.com).").as_deref(),
            Some("https://example.com")
        );
        for no in [
            "hello",
            "e.g.",
            "Mr.Smith",
            "CHANGELOG.md",
            "notes.txt",
            "ada@example.com",
            "https://example.com",
            "1.5x",
            "v2.0",
            ".com",
            "file.tar.gz",
        ] {
            assert_eq!(bare_domain_link(no), None, "{no}");
        }
    }

    #[test]
    fn helpers_are_bounded_and_total() {
        let junk = "%".repeat(MAX_URL_BYTES + 10);
        assert_eq!(unwrap_redirect(&junk), None);
        assert!(display_label(&junk, 20).chars().count() <= 20);
        assert_eq!(domain_in_label(&junk), None);
        assert!(!link_mismatch(&junk, "https://example.com"));
        for weird in [
            "",
            "%",
            "%%%",
            "https://",
            "http://[::1",
            "mailto:",
            "https://a.b/%E2",
        ] {
            let _ = display_label(weird, 10);
            let _ = unwrap_redirect(weird);
            let _ = target_host(weird);
            let _ = domain_in_label(weird);
        }
    }
}

//! Where pictures come from, and the lookup plan for one address.
//!
//! Remote sources are blocking functions run on the resolver's single
//! fetcher thread ([`crate::resolver`]); endpoints are overridable for
//! loopback mock servers in tests ([`Endpoints`]).
//!
//! **Plan** ([`plan`]): local sources first, in [`Source::ORDER`]
//! (user-chosen → BIMI header → `Face` → Contacts). Remote ones follow only
//! when `AvatarConfig::remote_lookups` is on (the default):
//!
//! * the user's own accounts: the Google profile photo (OAuth userinfo
//!   `picture`, through [`ProfilePhotoSource`]); without one, the Contacts
//!   "me" card, else the picture the user chose (which always wins);
//! * organisational / automated senders (`no-reply@`, `news@`, … at a
//!   non-consumer domain): BIMI over DNS → Gravatar → the domain's icon;
//! * people: Gravatar → BIMI over DNS (never the domain icon: a company
//!   logo is not a person's face).
//!
//! What is sent where: Gravatar gets only the SHA-256 of the address; BIMI
//! (DNS + logo URL) and icons get only the domain. Consumer mail domains
//! (`gmail.com`, …) are never looked up by domain. There is no documented,
//! unauthenticated way to get another person's Google profile photo, so
//! none is attempted (no scraping).

use crate::net::{Client, Fetch};
use crate::{AvatarKey, decode};
use rumomail_core::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A picture the user chose for one of their own accounts (Settings >
    /// Accounts; app-password accounts have no profile photo).
    UserChosen,
    /// BIMI logo named by the message (`BIMI-Indicator` after the
    /// receiving server's authentication results say it passed, or the
    /// `BIMI-Location` URL in `AvatarKey::bimi_hint`).
    BimiHeader,
    /// `Face:` header (base64 PNG, ≤ 966 bytes by definition).
    Face,
    /// macOS Contacts card image (CNContactStore, thumbnail).
    Contacts,
    /// BIMI over DNS: `default._bimi.<domain>` TXT → `l=` HTTPS SVG
    /// (SVG Tiny PS; ≤ 32 KiB).
    BimiDns,
    /// `https://gravatar.com/avatar/<sha256(email)>?d=404&s=<px>`.
    Gravatar,
    /// The signed-in user's own Google profile photo (OAuth userinfo;
    /// own accounts only).
    GoogleProfile,
    /// The domain's icon (`https://<domain>/apple-touch-icon.png`, then
    /// `/favicon.ico`), only for organisation senders (no-reply, BIMI-less
    /// brands), never for consumer mail domains.
    DomainIcon,
}

impl Source {
    /// Needs the network (governed by `AvatarConfig::remote_lookups`).
    pub fn is_remote(self) -> bool {
        !matches!(
            self,
            Source::UserChosen | Source::BimiHeader | Source::Face | Source::Contacts
        )
    }

    /// Lookup order (the precedence when several sources have a picture).
    pub const ORDER: [Source; 8] = [
        Source::UserChosen,
        Source::BimiHeader,
        Source::Face,
        Source::Contacts,
        Source::BimiDns,
        Source::Gravatar,
        Source::GoogleProfile,
        Source::DomainIcon,
    ];

    /// Rank in [`Source::ORDER`] (lower wins).
    pub fn rank(self) -> usize {
        Source::ORDER
            .iter()
            .position(|s| *s == self)
            .unwrap_or(usize::MAX)
    }

    /// Logos draw on a rounded square, faces on a circle.
    pub fn shape(self) -> crate::AvatarShape {
        match self {
            Source::BimiHeader | Source::BimiDns | Source::DomainIcon => {
                crate::AvatarShape::RoundedSquare
            }
            _ => crate::AvatarShape::Circle,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Source::UserChosen => "user_chosen",
            Source::BimiHeader => "bimi_header",
            Source::Face => "face",
            Source::Contacts => "contacts",
            Source::BimiDns => "bimi_dns",
            Source::Gravatar => "gravatar",
            Source::GoogleProfile => "google_profile",
            Source::DomainIcon => "domain_icon",
        }
    }

    pub fn parse(s: &str) -> Option<Source> {
        Source::ORDER.into_iter().find(|src| src.as_str() == s)
    }
}

/// Remote endpoints (tests point them at `tiny_http` / UDP on 127.0.0.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoints {
    /// Base URL; the hex SHA-256 of the address and `?d=404&s=<px>` follow.
    pub gravatar: String,
    /// `None` = system resolver (libresolv `res_9_query`); `Some("ip:port")`
    /// = a UDP DNS server (tests).
    pub dns_override: Option<String>,
    /// Domain icon URL template with `{domain}` (tests); `None` =
    /// `https://{domain}/apple-touch-icon.png`, then `/favicon.ico`.
    pub icon_template: Option<String>,
    /// Admit plain `http` to loopback hosts (tests only).
    pub allow_loopback_http: bool,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            gravatar: "https://gravatar.com/avatar/".into(),
            dns_override: None,
            icon_template: None,
            allow_loopback_http: false,
        }
    }
}

/// Raw image bytes from a source (decoded by `decode::decode_bounded_with`).
#[derive(Clone, PartialEq, Eq)]
pub struct Fetched {
    pub source: Source,
    pub bytes: Vec<u8>,
    /// `image/svg+xml`, `image/png`, …
    pub content_type: String,
    /// Cache lifetime the server allowed (clamped by the cache).
    pub max_age_secs: u64,
    pub etag: Option<String>,
}

impl std::fmt::Debug for Fetched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Fetched({:?}, {} bytes)", self.source, self.bytes.len())
    }
}

/// The user's own Google profile photo URL (`picture` from OAuth
/// userinfo). Implemented by the integrator over `rumomail-gmail` (the token
/// never enters this crate); called on the fetcher thread.
pub trait ProfilePhotoSource: Send + Sync + 'static {
    /// `Ok(None)` when the account has no photo or is not an OAuth account.
    fn photo_url(&self, account_email: &str) -> Result<Option<String>>;
}

/// macOS Contacts (or a fake in tests). Called on the resolver thread.
pub trait ContactsSource: Send + Sync + 'static {
    /// Thumbnail image data of the card with this address.
    fn picture(&self, email: &str) -> Result<Option<Vec<u8>>>;
    /// The user's own ("me") card image.
    fn me_picture(&self) -> Result<Option<Vec<u8>>>;
}

/// Domains of consumer mail providers: never looked up for icons or BIMI as
/// a person's picture.
pub const CONSUMER_DOMAINS: &[&str] = &[
    "gmail.com",
    "googlemail.com",
    "outlook.com",
    "hotmail.com",
    "hotmail.co.uk",
    "live.com",
    "msn.com",
    "icloud.com",
    "me.com",
    "mac.com",
    "yahoo.com",
    "yahoo.co.uk",
    "ymail.com",
    "proton.me",
    "protonmail.com",
    "pm.me",
    "fastmail.com",
    "fastmail.fm",
    "aol.com",
    "gmx.com",
    "gmx.de",
    "gmx.net",
    "web.de",
    "mail.com",
    "zoho.com",
    "yandex.com",
    "yandex.ru",
    "mail.ru",
    "qq.com",
    "163.com",
    "126.com",
    "naver.com",
    "hey.com",
    "tutanota.com",
    "tuta.io",
];

pub fn is_consumer_domain(domain: &str) -> bool {
    let domain = domain.to_ascii_lowercase();
    CONSUMER_DOMAINS.contains(&domain.as_str())
}

/// Local parts that mark organisational / automated mail.
const AUTOMATED_LOCAL_PARTS: &[&str] = &[
    "noreply",
    "no-reply",
    "no_reply",
    "donotreply",
    "do-not-reply",
    "do_not_reply",
    "notifications",
    "notification",
    "notify",
    "alerts",
    "alert",
    "news",
    "newsletter",
    "newsletters",
    "updates",
    "update",
    "info",
    "hello",
    "hi",
    "team",
    "support",
    "help",
    "billing",
    "invoice",
    "invoices",
    "receipts",
    "receipt",
    "orders",
    "order",
    "shipping",
    "account",
    "accounts",
    "security",
    "marketing",
    "mailer",
    "mailer-daemon",
    "postmaster",
    "digest",
    "contact",
    "admin",
    "service",
    "customerservice",
    "feedback",
    "bounce",
    "bounces",
    "reply",
    "community",
    "events",
    "jobs",
    "careers",
    "press",
    "sales",
    "store",
    "shop",
    "offers",
    "deals",
    "rewards",
    "welcome",
    "verify",
    "verification",
    "calendar",
    "calendar-notification",
    "drive-shares-dm-noreply",
];

/// An address that sends on behalf of an organisation rather than a person:
/// a non-consumer domain and an automated-looking local part.
pub fn is_organisational(email: &str) -> bool {
    let Some((local, domain)) = email.rsplit_once('@') else {
        return false;
    };
    if is_consumer_domain(domain) {
        return false;
    }
    let local = local.to_ascii_lowercase();
    let base = local.split('+').next().unwrap_or(&local);
    AUTOMATED_LOCAL_PARTS.contains(&base)
        || base.starts_with("noreply")
        || base.starts_with("no-reply")
        || base.ends_with("-noreply")
        || base.ends_with("noreply")
        || base.starts_with("notifications")
        || base.starts_with("bounce")
}

/// Second-level suffixes under which an organisation's domain has three
/// labels (`example.co.uk`). Not the full public-suffix list: good enough
/// for picking the domain whose BIMI record / icon to try next.
const TWO_LABEL_SUFFIXES: &[&str] = &[
    "co.uk", "org.uk", "ac.uk", "gov.uk", "com.au", "net.au", "org.au", "co.nz", "co.jp", "ne.jp",
    "or.jp", "co.kr", "com.br", "com.cn", "com.mx", "co.in", "com.sg", "com.tr", "co.za", "com.hk",
    "com.tw",
];

/// The organisational domain of `domain` (`mail.github.com` → `github.com`).
pub fn org_domain(domain: &str) -> String {
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() <= 2 {
        return domain;
    }
    let last_two = labels[labels.len() - 2..].join(".");
    let keep = if TWO_LABEL_SUFFIXES.contains(&last_two.as_str()) {
        3
    } else {
        2
    };
    labels[labels.len().saturating_sub(keep)..].join(".")
}

/// The ordered remote steps for one address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteStep {
    /// `AvatarKey::bimi_hint` (the message's `BIMI-Location`).
    BimiHint,
    GoogleProfile,
    Gravatar,
    BimiDns,
    DomainIcon,
}

/// Remote steps for `key` (`own` = one of the user's own addresses).
pub fn plan(key: &AvatarKey, own: bool) -> Vec<RemoteStep> {
    let mut steps = Vec::with_capacity(4);
    if key.bimi_hint.is_some() {
        steps.push(RemoteStep::BimiHint);
    }
    if own {
        // The user's own picture: the Google profile photo (OAuth
        // accounts); otherwise the Contacts "me" card or a chosen image,
        // which the resolver thread handles.
        steps.push(RemoteStep::GoogleProfile);
        return steps;
    }
    let domain = key.domain().unwrap_or_default();
    let consumer = is_consumer_domain(domain);
    if is_organisational(&key.email) {
        steps.extend([
            RemoteStep::BimiDns,
            RemoteStep::Gravatar,
            RemoteStep::DomainIcon,
        ]);
    } else {
        steps.push(RemoteStep::Gravatar);
        if !consumer && !domain.is_empty() {
            steps.push(RemoteStep::BimiDns);
        }
    }
    steps
}

/// Hex SHA-256 of the normalised address (what Gravatar receives).
pub fn gravatar_hash(email: &str) -> String {
    let digest = Sha256::digest(email.trim().to_lowercase().as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Largest picture body accepted from the network.
pub const MAX_PICTURE_BYTES: usize = 1024 * 1024;

fn from_fetch(source: Source, fetch: Fetch) -> Option<Fetched> {
    match fetch {
        Fetch::Body(body) if !body.bytes.is_empty() => Some(Fetched {
            source,
            bytes: body.bytes,
            content_type: body.content_type,
            max_age_secs: body.max_age_secs.unwrap_or(0),
            etag: body.etag,
        }),
        _ => None,
    }
}

/// Gravatar by hashed address; `Ok(None)` on 404 (`d=404`).
pub fn gravatar(
    client: &Client,
    endpoints: &Endpoints,
    email: &str,
    px: u32,
) -> Result<Option<Fetched>> {
    let url = format!(
        "{}{}?d=404&s={}",
        endpoints.gravatar,
        gravatar_hash(email),
        px.clamp(16, 512)
    );
    Ok(from_fetch(
        Source::Gravatar,
        client.get(&url, MAX_PICTURE_BYTES, None)?,
    ))
}

/// A BIMI logo URL (from DNS or a `BIMI-Location` hint): an SVG ≤ 32 KiB.
pub fn bimi_logo(client: &Client, url: &str, source: Source) -> Result<Option<Fetched>> {
    let fetched = from_fetch(
        source,
        client.get(url, crate::headers::BIMI_MAX_BYTES, None)?,
    );
    Ok(fetched.filter(|f| decode::looks_like_svg(&f.bytes)))
}

/// BIMI over DNS for `domain`, falling back to its organisational domain.
pub fn bimi_dns(client: &Client, endpoints: &Endpoints, domain: &str) -> Result<Option<Fetched>> {
    for candidate in bimi_candidates(domain) {
        if let Some(url) = bimi_record(endpoints, &candidate)? {
            return bimi_logo(client, &url, Source::BimiDns);
        }
    }
    Ok(None)
}

/// Names whose BIMI record is consulted for `domain`: the domain itself,
/// then its organisational domain (RFC-draft BIMI fallback). Empty for
/// consumer mail domains.
pub fn bimi_candidates(domain: &str) -> Vec<String> {
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    if domain.is_empty() || is_consumer_domain(&domain) {
        return Vec::new();
    }
    let org = org_domain(&domain);
    let mut candidates = vec![domain];
    if org != candidates[0] {
        candidates.push(org);
    }
    candidates
}

/// The logo URL of `default._bimi.<name>`, if it publishes one.
pub fn bimi_record(endpoints: &Endpoints, name: &str) -> Result<Option<String>> {
    let records = crate::dns::txt_lookup(
        &format!("default._bimi.{name}"),
        endpoints.dns_override.as_deref(),
    )?;
    Ok(records
        .iter()
        .find_map(|r| crate::headers::bimi_logo_url(r, endpoints.allow_loopback_http)))
}

/// The organisational domain's icon.
pub fn domain_icon(
    client: &Client,
    endpoints: &Endpoints,
    domain: &str,
) -> Result<Option<Fetched>> {
    if is_consumer_domain(domain) || domain.is_empty() {
        return Ok(None);
    }
    let org = org_domain(domain);
    if !org
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return Err(Error::invalid("domain is not a host name"));
    }
    let urls: Vec<String> = match &endpoints.icon_template {
        Some(template) => vec![template.replace("{domain}", &org)],
        None => vec![
            format!("https://{org}/apple-touch-icon.png"),
            format!("https://{org}/favicon.ico"),
        ],
    };
    for url in urls {
        if let Some(fetched) = from_fetch(
            Source::DomainIcon,
            client.get(&url, MAX_PICTURE_BYTES, None)?,
        ) {
            // Some sites answer 200 with an HTML page; keep real images only.
            if !fetched.content_type.starts_with("text/") {
                return Ok(Some(fetched));
            }
        }
    }
    Ok(None)
}

/// The user's own Google profile photo.
pub fn google_profile(
    client: &Client,
    photos: Option<&dyn ProfilePhotoSource>,
    email: &str,
    px: u32,
) -> Result<Option<Fetched>> {
    let Some(photos) = photos else {
        return Ok(None);
    };
    let Some(url) = photos.photo_url(email)? else {
        return Ok(None);
    };
    // Google photo URLs take a size suffix (`=s96-c`); ask for the slot size.
    let url = match url.rsplit_once('=') {
        Some((base, suffix))
            if suffix.starts_with('s') && url.contains("googleusercontent.com") =>
        {
            format!("{base}=s{}-c", px.clamp(32, 512))
        }
        _ => url,
    };
    Ok(from_fetch(
        Source::GoogleProfile,
        client.get(&url, MAX_PICTURE_BYTES, None)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_and_remote_flags() {
        assert!(!Source::UserChosen.is_remote());
        assert!(!Source::Contacts.is_remote());
        assert!(Source::Gravatar.is_remote());
        assert!(Source::UserChosen.rank() < Source::Face.rank());
        for s in Source::ORDER {
            assert_eq!(Source::parse(s.as_str()), Some(s));
        }
        assert_eq!(Source::BimiDns.shape(), crate::AvatarShape::RoundedSquare);
        assert_eq!(Source::Gravatar.shape(), crate::AvatarShape::Circle);
    }

    #[test]
    fn organisational_senders_and_domains() {
        assert!(is_organisational("noreply@github.com"));
        assert!(is_organisational("notifications+abc@github.com"));
        assert!(is_organisational("news@brand.example"));
        assert!(is_organisational("ci-noreply@build.example"));
        assert!(!is_organisational("ada@brand.example"));
        assert!(
            !is_organisational("noreply@gmail.com"),
            "consumer domains never"
        );
        assert_eq!(org_domain("mail.github.com"), "github.com");
        assert_eq!(org_domain("github.com"), "github.com");
        assert_eq!(org_domain("email.shop.co.uk"), "shop.co.uk");
        assert_eq!(org_domain("a.b.c.example.org"), "example.org");
    }

    #[test]
    fn plans() {
        let person = AvatarKey::for_email("ada@brand.example");
        assert_eq!(
            plan(&person, false),
            vec![RemoteStep::Gravatar, RemoteStep::BimiDns]
        );
        let consumer = AvatarKey::for_email("ada@gmail.com");
        assert_eq!(plan(&consumer, false), vec![RemoteStep::Gravatar]);
        let org = AvatarKey::for_email("no-reply@brand.example");
        assert_eq!(
            plan(&org, false),
            vec![
                RemoteStep::BimiDns,
                RemoteStep::Gravatar,
                RemoteStep::DomainIcon
            ]
        );
        let own = AvatarKey::for_email("me@gmail.com");
        assert_eq!(plan(&own, true), vec![RemoteStep::GoogleProfile]);
        let mut hinted = AvatarKey::for_email("news@brand.example");
        hinted.bimi_hint = Some("https://brand.example/l.svg".into());
        assert_eq!(plan(&hinted, false)[0], RemoteStep::BimiHint);
    }

    #[test]
    fn gravatar_gets_only_a_hash() {
        // Gravatar's documented SHA-256 example normalisation.
        assert_eq!(
            gravatar_hash(" Ada@Example.com "),
            gravatar_hash("ada@example.com")
        );
        let h = gravatar_hash("ada@example.com");
        assert_eq!(h.len(), 64);
        assert!(!h.contains("ada"));
    }
}

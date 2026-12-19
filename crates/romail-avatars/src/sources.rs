//! Where pictures come from. Each source is a blocking function run on the
//! resolver's fetch thread; remote endpoints are overridable for loopback
//! mock servers in tests (`Endpoints`).
//!
//! STUB (avatars): the source functions return `Ok(None)` (no picture).

use crate::AvatarKey;
use romail_core::Result;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A picture the user chose for one of their own accounts (Settings >
    /// Accounts; app-password accounts have no profile photo).
    UserChosen,
    /// BIMI logo named by the message (`BIMI-Location`, after the receiving
    /// server's `BIMI-Indicator`/authentication results say it passed).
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

    /// Lookup order.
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
}

/// Remote endpoints (tests point them at `tiny_http` on 127.0.0.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoints {
    pub gravatar: String,
    /// `None` = system resolver (libresolv `res_query`).
    pub dns_override: Option<String>,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            gravatar: "https://gravatar.com/avatar/".into(),
            dns_override: None,
        }
    }
}

/// Raw image bytes from a source (decoded by `decode::decode_bounded`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fetched {
    pub source: Source,
    pub bytes: Vec<u8>,
    /// `image/svg+xml`, `image/png`, …
    pub content_type: String,
    /// Cache lifetime the server allowed (clamped to 1 day ..= 30 days).
    pub max_age_secs: u64,
}

/// Fetch from one source. STUB (avatars).
pub fn fetch(
    source: Source,
    key: &AvatarKey,
    px: u32,
    endpoints: &Endpoints,
) -> Result<Option<Fetched>> {
    let _ = (source, key, px, endpoints);
    Ok(None)
}

/// Domains of consumer mail providers: never looked up for icons or BIMI as
/// a person's picture.
pub const CONSUMER_DOMAINS: &[&str] = &[
    "gmail.com",
    "googlemail.com",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "icloud.com",
    "me.com",
    "mac.com",
    "yahoo.com",
    "proton.me",
    "protonmail.com",
    "fastmail.com",
    "aol.com",
    "gmx.com",
];

//! Which service sent a one-time code ("GitHub"), from the sender and the
//! subject. Everything here is untrusted display text: the result is short,
//! single-line and free of control characters.

use rumomail_core::otp::OtpInput;

/// Senders whose domain says nothing about the service.
const MAIL_PROVIDERS: [&str; 22] = [
    "gmail",
    "googlemail",
    "outlook",
    "hotmail",
    "live",
    "msn",
    "yahoo",
    "ymail",
    "icloud",
    "me",
    "mac",
    "proton",
    "protonmail",
    "pm",
    "aol",
    "gmx",
    "web",
    "fastmail",
    "yandex",
    "mail",
    "zoho",
    "hey",
];

/// Canonical spellings for well-known senders, by registrable domain label.
const KNOWN: [(&str, &str); 60] = [
    ("github", "GitHub"),
    ("gitlab", "GitLab"),
    ("google", "Google"),
    ("youtube", "YouTube"),
    ("microsoft", "Microsoft"),
    ("microsoftonline", "Microsoft"),
    ("accountprotection", "Microsoft"),
    ("apple", "Apple"),
    ("amazon", "Amazon"),
    ("aws", "AWS"),
    ("paypal", "PayPal"),
    ("linkedin", "LinkedIn"),
    ("facebook", "Facebook"),
    ("facebookmail", "Facebook"),
    ("instagram", "Instagram"),
    ("whatsapp", "WhatsApp"),
    ("twitter", "Twitter"),
    ("x", "X"),
    ("tiktok", "TikTok"),
    ("snapchat", "Snapchat"),
    ("discord", "Discord"),
    ("slack", "Slack"),
    ("stripe", "Stripe"),
    ("openai", "OpenAI"),
    ("anthropic", "Anthropic"),
    ("dropbox", "Dropbox"),
    ("notion", "Notion"),
    ("figma", "Figma"),
    ("atlassian", "Atlassian"),
    ("bitbucket", "Bitbucket"),
    ("steampowered", "Steam"),
    ("epicgames", "Epic Games"),
    ("netflix", "Netflix"),
    ("spotify", "Spotify"),
    ("uber", "Uber"),
    ("lyft", "Lyft"),
    ("airbnb", "Airbnb"),
    ("booking", "Booking.com"),
    ("coinbase", "Coinbase"),
    ("binance", "Binance"),
    ("kraken", "Kraken"),
    ("revolut", "Revolut"),
    ("wise", "Wise"),
    ("cloudflare", "Cloudflare"),
    ("digitalocean", "DigitalOcean"),
    ("vercel", "Vercel"),
    ("heroku", "Heroku"),
    ("twilio", "Twilio"),
    ("shopify", "Shopify"),
    ("ebay", "eBay"),
    ("adobe", "Adobe"),
    ("zoom", "Zoom"),
    ("okta", "Okta"),
    ("auth0", "Auth0"),
    ("docusign", "DocuSign"),
    ("telegram", "Telegram"),
    ("signal", "Signal"),
    ("twitch", "Twitch"),
    ("reddit", "Reddit"),
    ("npmjs", "npm"),
];

/// Display names that name a role, not a service.
const GENERIC_NAMES: [&str; 24] = [
    "noreply",
    "no-reply",
    "no reply",
    "donotreply",
    "do not reply",
    "do-not-reply",
    "info",
    "support",
    "security",
    "admin",
    "notifications",
    "notification",
    "accounts",
    "account",
    "verify",
    "verification",
    "team",
    "mailer",
    "hello",
    "service",
    "customer service",
    "alerts",
    "auth",
    "login",
];

const MAX_SERVICE_CHARS: usize = 40;

/// The service that sent the message: a well-known sender by domain, else
/// the cleaned-up display name, else the capitalised domain label. `None`
/// when the sender is a personal mailbox with no usable name.
pub fn service_name(input: &OtpInput<'_>) -> Option<String> {
    let label = domain_label(input.from_email);
    if let Some(label) = &label
        && let Some((_, name)) = KNOWN.iter().find(|(k, _)| k == label)
    {
        return Some((*name).to_owned());
    }
    if let Some(name) = input.from_name.and_then(clean_display_name) {
        return Some(name);
    }
    let label = label?;
    if MAIL_PROVIDERS.contains(&label.as_str()) {
        return None;
    }
    let mut chars = label.chars();
    let first = chars.next()?;
    let name: String = first.to_uppercase().chain(chars).collect();
    sanitize(&name)
}

/// The registrable label of the sender's domain: `accounts.google.com` ->
/// `google`, `mail.example.co.uk` -> `example`.
fn domain_label(email: &str) -> Option<String> {
    let domain = email.rsplit_once('@')?.1.trim().trim_end_matches('>');
    let domain = domain.to_ascii_lowercase();
    let mut labels: Vec<&str> = domain.split('.').filter(|l| !l.is_empty()).collect();
    if labels.len() < 2 {
        return None;
    }
    labels.pop(); // TLD
    // Two-level public suffixes: co.uk, com.au, co.jp, com.br, …
    if labels.len() >= 2
        && matches!(
            labels[labels.len() - 1],
            "co" | "com" | "org" | "net" | "ac" | "gov" | "edu" | "ne" | "or"
        )
    {
        labels.pop();
    }
    let label = labels.pop()?;
    label
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-')
        .then(|| label.to_owned())
}

/// "The GitHub Team" -> "GitHub", "Amazon.com" -> "Amazon", "noreply" -> None.
fn clean_display_name(name: &str) -> Option<String> {
    let mut name = sanitize(name)?;
    if name.contains('@') {
        return None;
    }
    if let Some(pos) = name.find(" via ") {
        name.truncate(pos);
    }
    if name
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case("the "))
    {
        name = name[4..].to_owned();
    }
    const SUFFIXES: [&str; 13] = [
        " team",
        " security",
        " support",
        " accounts",
        " account",
        " account team",
        " notifications",
        " verification",
        " no-reply",
        " noreply",
        " login",
        " mailer",
        " alerts",
    ];
    // Strip role suffixes repeatedly ("Microsoft account team").
    loop {
        let lower = name.to_ascii_lowercase();
        let Some(suffix) = SUFFIXES.iter().find(|s| lower.ends_with(**s)) else {
            break;
        };
        name.truncate(name.len() - suffix.len());
    }
    for tld in [".com", ".net", ".org", ".io"] {
        if name.to_ascii_lowercase().ends_with(tld) && name.len() > tld.len() {
            name.truncate(name.len() - tld.len());
        }
    }
    let name = name.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    if name.is_empty() || GENERIC_NAMES.contains(&name.to_lowercase().as_str()) {
        return None;
    }
    Some(name.to_owned())
}

/// One line, no control characters, bounded length.
fn sanitize(text: &str) -> Option<String> {
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_SERVICE_CHARS)
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    (!cleaned.is_empty()).then_some(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(name: Option<&str>, email: &str) -> Option<String> {
        service_name(&OtpInput {
            from_name: name,
            from_email: email,
            ..OtpInput::default()
        })
    }

    #[test]
    fn known_domains_win() {
        assert_eq!(
            service(None, "noreply@github.com").as_deref(),
            Some("GitHub")
        );
        assert_eq!(
            service(Some("no-reply"), "no-reply@accounts.google.com").as_deref(),
            Some("Google")
        );
        assert_eq!(
            service(Some("Whatever"), "security@mail.paypal.co.uk").as_deref(),
            Some("PayPal")
        );
        assert_eq!(
            service(Some("Steam Support"), "noreply@steampowered.com").as_deref(),
            Some("Steam")
        );
    }

    #[test]
    fn display_names_are_cleaned() {
        assert_eq!(
            service(Some("The Acme Team"), "hello@acme-mail.io").as_deref(),
            Some("Acme")
        );
        assert_eq!(
            service(Some("Fjord Bank Security"), "x@mailer.fjordbank.no").as_deref(),
            Some("Fjord Bank")
        );
        assert_eq!(
            service(Some("Northwind.com"), "id@northwind.com").as_deref(),
            Some("Northwind")
        );
        // Generic names fall back to the domain.
        assert_eq!(
            service(Some("noreply"), "noreply@contoso.com").as_deref(),
            Some("Contoso")
        );
        assert_eq!(
            service(Some("Tailspin via Mailgun"), "bounce@tailspin.dev").as_deref(),
            Some("Tailspin")
        );
    }

    #[test]
    fn personal_mailboxes_have_no_service() {
        assert_eq!(service(None, "someone@gmail.com"), None);
        assert_eq!(service(Some("noreply"), "x@outlook.com"), None);
        // A person's name is still a name.
        assert_eq!(
            service(Some("Ada Lovelace"), "ada@gmail.com").as_deref(),
            Some("Ada Lovelace")
        );
        assert_eq!(service(None, "not-an-address"), None);
    }

    #[test]
    fn output_is_bounded_and_single_line() {
        let long = "A".repeat(200);
        let s = service(Some(&long), "x@gmail.com").unwrap();
        assert_eq!(s.chars().count(), MAX_SERVICE_CHARS);
        let s = service(Some("Evil\nCorp\u{7}"), "x@gmail.com").unwrap();
        assert_eq!(s, "EvilCorp");
    }
}

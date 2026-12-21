//! Server settings from an e-mail address, beyond the providers
//! `rumomail-core` knows by name ([`ServerSettings::for_email`]).
//!
//! Everything here is a built-in table: no DNS SRV lookups and no queries
//! to third-party autoconfiguration databases, so typing an address into
//! the add-account screen tells nobody anything. Entries are the
//! providers' published IMAP/SMTP submission endpoints; all are TLS or
//! mandatory STARTTLS. None of them was verified against a live server
//! from this build.

use rumomail_core::account::{AuthMethod, MailProvider, ServerEndpoint, ServerSettings};
use rumomail_core::model::Address;

struct Known {
    domains: &'static [&'static str],
    imap: (&'static str, u16),
    /// Host, port, and whether the port is STARTTLS (else implicit TLS).
    smtp: (&'static str, u16, bool),
}

const TABLE: &[Known] = &[
    Known {
        domains: &["outlook.com", "hotmail.com", "live.com", "msn.com"],
        imap: ("outlook.office365.com", 993),
        smtp: ("smtp-mail.outlook.com", 587, true),
    },
    Known {
        domains: &["aol.com"],
        imap: ("imap.aol.com", 993),
        smtp: ("smtp.aol.com", 465, false),
    },
    Known {
        domains: &["gmx.com", "gmx.net", "gmx.de"],
        imap: ("imap.gmx.com", 993),
        smtp: ("mail.gmx.com", 587, true),
    },
    Known {
        domains: &["zoho.com", "zohomail.com"],
        imap: ("imap.zoho.com", 993),
        smtp: ("smtp.zoho.com", 465, false),
    },
    Known {
        domains: &["mailbox.org"],
        imap: ("imap.mailbox.org", 993),
        smtp: ("smtp.mailbox.org", 465, false),
    },
    Known {
        domains: &["posteo.de", "posteo.net"],
        imap: ("posteo.de", 993),
        smtp: ("posteo.de", 465, false),
    },
    Known {
        domains: &["runbox.com"],
        imap: ("mail.runbox.com", 993),
        smtp: ("mail.runbox.com", 465, false),
    },
];

/// Settings for `email`: a provider known to `rumomail-core` (Gmail, iCloud,
/// Fastmail, Yahoo), one from the table above, or, for any other domain,
/// Gmail's (a Google Workspace address on a custom domain is the common
/// case, and the connection test says at once when the guess is wrong).
/// `None` if `email` is not an address.
pub fn settings_for_email(email: &str) -> Option<ServerSettings> {
    let address = Address::parse(email)?;
    let domain = address.email.rsplit('@').next()?.to_ascii_lowercase();
    if MailProvider::from_domain(&domain).is_none()
        && let Some(known) = TABLE.iter().find(|k| k.domains.contains(&domain.as_str()))
    {
        let (smtp_host, smtp_port, starttls) = known.smtp;
        return Some(ServerSettings {
            provider: MailProvider::Other,
            imap: ServerEndpoint::tls(known.imap.0, known.imap.1),
            smtp: if starttls {
                ServerEndpoint::starttls(smtp_host, smtp_port)
            } else {
                ServerEndpoint::tls(smtp_host, smtp_port)
            },
            username: address.email.trim().to_ascii_lowercase(),
            auth: AuthMethod::Password,
        });
    }
    ServerSettings::for_email(email)
}

/// Settings for a server the user names themselves: IMAP on 993 (TLS) and
/// submission on 465 (TLS) of the given hosts.
pub fn manual_settings(email: &str, imap_host: &str, smtp_host: &str) -> ServerSettings {
    ServerSettings {
        provider: MailProvider::Other,
        imap: ServerEndpoint::tls(imap_host.trim(), 993),
        smtp: ServerEndpoint::tls(smtp_host.trim(), 465),
        username: email.trim().to_ascii_lowercase(),
        auth: AuthMethod::Password,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::account::TransportSecurity;

    #[test]
    fn well_known_providers_are_filled_in() {
        let gmail = settings_for_email("Ada@Gmail.com").unwrap();
        assert_eq!(gmail.provider, MailProvider::Gmail);
        assert_eq!(
            (gmail.imap.host.as_str(), gmail.imap.port),
            ("imap.gmail.com", 993)
        );
        assert_eq!(gmail.smtp.port, 465);

        let icloud = settings_for_email("a@me.com").unwrap();
        assert_eq!(icloud.provider, MailProvider::ICloud);
        assert_eq!(icloud.imap.host, "imap.mail.me.com");
        assert_eq!(icloud.smtp.security, TransportSecurity::StartTls);

        let fastmail = settings_for_email("a@fastmail.com").unwrap();
        assert_eq!(fastmail.provider, MailProvider::Fastmail);
        assert_eq!(fastmail.smtp.host, "smtp.fastmail.com");

        let outlook = settings_for_email("A@Outlook.com").unwrap();
        assert_eq!(outlook.provider, MailProvider::Other);
        assert_eq!(outlook.imap.host, "outlook.office365.com");
        assert_eq!(outlook.smtp.security, TransportSecurity::StartTls);
        assert_eq!(outlook.username, "a@outlook.com");

        // Custom domains are assumed to be Google Workspace.
        let custom = settings_for_email("ada@lovelace.example").unwrap();
        assert_eq!(custom.provider, MailProvider::Gmail);
        assert!(settings_for_email("not an address").is_none());

        // Every entry is encrypted and valid.
        for known in TABLE {
            for domain in known.domains {
                let s = settings_for_email(&format!("x@{domain}")).unwrap();
                assert!(s.validate().is_ok(), "{domain}");
            }
        }
        let manual = manual_settings(" A@Example.org ", " imap.example.org ", "smtp.example.org");
        assert_eq!(manual.username, "a@example.org");
        assert!(manual.validate().is_ok());
    }
}

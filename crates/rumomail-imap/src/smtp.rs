//! SMTP submission (RFC 6409 / 5321): `EHLO`, mandatory TLS (implicit or
//! `STARTTLS`), `AUTH PLAIN` / `LOGIN` / `XOAUTH2`, `MAIL FROM`, `RCPT TO`,
//! `DATA` with dot-stuffing, and the mapping of reply codes to the error
//! contract (4xx -> retryable, 5xx -> permanent, 53x -> sign in again).

use crate::conn::{Secret, StageFail, clean, plain_payload, xoauth2_payload};
use crate::net::{Fail, IoOptions, LineIo, connect_tcp, tls_handshake, wire_into_tcp};
use base64::Engine;
use rumomail_core::account::{
    ConnectionErrorKind, ConnectionStage, MailProvider, ServerEndpoint, TransportSecurity,
    classify_login_failure,
};
use rumomail_core::{AccountId, Error};
use rustls::ClientConfig;
use std::sync::Arc;

/// A failed SMTP exchange.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SmtpError {
    Fail(Fail),
    /// The server answered with an error reply.
    Reply {
        code: u16,
        text: String,
    },
    /// The whole message was transmitted, then the connection failed before
    /// the server's final reply: it may have been accepted. Never retried
    /// automatically (a retry could send it twice).
    LostReply(Fail),
}

/// What the user reads for [`SmtpError::LostReply`].
pub const MAYBE_SENT_TEXT: &str = "The connection dropped after the message was handed to the \
     server and before it confirmed. It may have been sent: check Sent before sending it again.";

impl From<Fail> for SmtpError {
    fn from(f: Fail) -> Self {
        SmtpError::Fail(f)
    }
}

impl SmtpError {
    pub fn into_error(self, provider: MailProvider, account_id: AccountId) -> Error {
        match self {
            SmtpError::Fail(fail) => fail.into_error(provider, account_id),
            SmtpError::LostReply(fail) => {
                tracing::debug!(detail = %fail.detail, "SMTP final reply lost");
                Error::MaybeSent(MAYBE_SENT_TEXT.to_owned())
            }
            SmtpError::Reply { code, text } => match code {
                530 | 534 | 535 | 538 => Error::AuthRequired {
                    account_id: Some(account_id),
                    message: clean(&text),
                },
                400..=499 => Error::Http {
                    status: 503,
                    message: clean(&format!("{code} {text}")),
                },
                _ => Error::Http {
                    status: 400,
                    message: clean(&format!("{code} {text}")),
                },
            },
        }
    }
}

struct Reply {
    code: u16,
    text: String,
}

pub struct Smtp {
    io: LineIo,
    /// EHLO keywords, upper-cased (`AUTH PLAIN LOGIN`, `STARTTLS`, …).
    extensions: Vec<String>,
}

/// What we call ourselves in `EHLO`. Deliberately not the machine's name.
const EHLO_NAME: &str = "localhost";

impl Smtp {
    /// Connect and sign in. `on_stage` is told when `SmtpConnect` and
    /// `SmtpLogin` have passed. Nothing is sent as mail.
    pub fn open(
        endpoint: &ServerEndpoint,
        user: &str,
        secret: &Secret,
        tls: &Arc<ClientConfig>,
        options: &IoOptions,
        on_stage: &mut dyn FnMut(ConnectionStage),
    ) -> Result<Smtp, StageFail> {
        use ConnectionErrorKind as K;
        let connect = |fail: Fail| StageFail {
            stage: ConnectionStage::SmtpConnect,
            fail,
        };
        let as_connect_fail = |e: SmtpError| match e {
            SmtpError::Fail(fail) | SmtpError::LostReply(fail) => fail,
            SmtpError::Reply { code, text } => {
                let kind = if (400..500).contains(&code) {
                    K::ServerBusy
                } else {
                    K::Protocol
                };
                Fail::new(kind, clean(&format!("{code} {text}")))
            }
        };
        let tcp = connect_tcp(&endpoint.host, endpoint.port, options).map_err(connect)?;
        let mut smtp = match endpoint.security {
            TransportSecurity::Tls => {
                let wire = tls_handshake(tcp, &endpoint.host, tls, options).map_err(connect)?;
                let mut smtp = Smtp {
                    io: LineIo::new(wire, options),
                    extensions: Vec::new(),
                };
                smtp.greeting().map_err(|e| connect(as_connect_fail(e)))?;
                smtp
            }
            TransportSecurity::StartTls => {
                let mut plain = Smtp {
                    io: LineIo::new(Box::new(tcp), options),
                    extensions: Vec::new(),
                };
                plain.greeting().map_err(|e| connect(as_connect_fail(e)))?;
                plain.ehlo().map_err(|e| connect(as_connect_fail(e)))?;
                if !plain.extensions.iter().any(|e| e == "STARTTLS") {
                    return Err(connect(Fail::new(
                        K::TlsUnavailable,
                        "the server does not offer STARTTLS",
                    )));
                }
                plain
                    .command("STARTTLS", false)
                    .map_err(|e| connect(as_connect_fail(e)))?;
                let tcp = wire_into_tcp(plain.io.into_wire())
                    .ok_or_else(|| connect(Fail::new(K::Other, "STARTTLS on a non-TCP stream")))?;
                let wire = tls_handshake(tcp, &endpoint.host, tls, options).map_err(connect)?;
                Smtp {
                    io: LineIo::new(wire, options),
                    extensions: Vec::new(),
                }
            }
        };
        smtp.ehlo().map_err(|e| connect(as_connect_fail(e)))?;
        on_stage(ConnectionStage::SmtpConnect);

        smtp.sign_in(user, secret).map_err(|e| StageFail {
            stage: ConnectionStage::SmtpLogin,
            fail: match e {
                SmtpError::Fail(fail) | SmtpError::LostReply(fail) => fail,
                SmtpError::Reply { code, text } => {
                    let text = format!("{code} {text}");
                    let kind = match classify_login_failure(&text) {
                        k @ (K::AppPasswordRequired | K::WebLoginRequired | K::ServerBusy) => k,
                        _ if (400..500).contains(&code) => K::ServerBusy,
                        _ if matches!(secret, Secret::Bearer(_)) => K::OAuthRejected,
                        _ => K::SmtpRejected,
                    };
                    Fail::new(kind, clean(&text))
                }
            },
        })?;
        on_stage(ConnectionStage::SmtpLogin);
        Ok(smtp)
    }

    fn read_reply(&mut self) -> Result<Reply, Fail> {
        let mut text = String::new();
        loop {
            let line = self.io.read_line()?;
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.len() < 3 || !line.as_bytes()[..3].iter().all(u8::is_ascii_digit) {
                return Err(Fail::protocol("the server did not answer with SMTP"));
            }
            let code: u16 = line[..3].parse().unwrap_or(0);
            let rest = line.get(4..).unwrap_or("");
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(rest);
            if line.as_bytes().get(3) != Some(&b'-') {
                return Ok(Reply { code, text });
            }
        }
    }

    fn expect(&mut self, ok: std::ops::Range<u16>) -> Result<Reply, SmtpError> {
        let reply = self.read_reply()?;
        if ok.contains(&reply.code) {
            Ok(reply)
        } else {
            Err(SmtpError::Reply {
                code: reply.code,
                text: reply.text.replace('\n', " "),
            })
        }
    }

    fn greeting(&mut self) -> Result<(), SmtpError> {
        self.expect(200..300).map(|_| ())
    }

    fn command(&mut self, line: &str, secret: bool) -> Result<Reply, SmtpError> {
        // Only the verb is traced: arguments are addresses or credentials,
        // and a secret line that is not a command (the answers of
        // `AUTH LOGIN`) is not traced at all.
        let verb = line.split([' ', ':']).next().unwrap_or("");
        let is_command = !verb.is_empty()
            && verb.len() <= 8
            && verb.bytes().all(|b| b.is_ascii_uppercase())
            && line.len() > verb.len();
        if secret {
            if is_command {
                tracing::trace!(target: "rumomail_imap::wire", "SMTP C: {verb} <redacted>");
            } else {
                tracing::trace!(target: "rumomail_imap::wire", "SMTP C: <redacted>");
            }
        } else if is_command || matches!(line, "DATA" | "QUIT" | "STARTTLS" | "RSET" | "NOOP") {
            tracing::trace!(target: "rumomail_imap::wire", "SMTP C: {verb}");
        } else {
            tracing::trace!(target: "rumomail_imap::wire", "SMTP C: <{} bytes>", line.len());
        }
        self.io.write_all(format!("{line}\r\n").as_bytes())?;
        self.expect(200..400)
    }

    fn ehlo(&mut self) -> Result<(), SmtpError> {
        let reply = self.command(&format!("EHLO {EHLO_NAME}"), false)?;
        self.extensions = reply
            .text
            .lines()
            .skip(1)
            .map(|l| l.trim().to_ascii_uppercase())
            .collect();
        Ok(())
    }

    fn auth_mechanisms(&self) -> Vec<String> {
        self.extensions
            .iter()
            .filter_map(|e| e.strip_prefix("AUTH"))
            .flat_map(|rest| rest.split([' ', '=']))
            .filter(|m| !m.is_empty())
            .map(str::to_owned)
            .collect()
    }

    fn sign_in(&mut self, user: &str, secret: &Secret) -> Result<(), SmtpError> {
        let mechanisms = self.auth_mechanisms();
        let offers = |m: &str| mechanisms.iter().any(|x| x == m);
        let finish = |reply: Reply| {
            if reply.code == 235 {
                Ok(())
            } else {
                Err(SmtpError::Reply {
                    code: reply.code,
                    text: reply.text,
                })
            }
        };
        match secret {
            Secret::Bearer(token) => {
                if !offers("XOAUTH2") {
                    return Err(SmtpError::Fail(Fail::new(
                        ConnectionErrorKind::OAuthRejected,
                        "the outgoing server does not offer XOAUTH2 sign-in",
                    )));
                }
                let reply = self.command(
                    &format!("AUTH XOAUTH2 {}", xoauth2_payload(user, token)),
                    true,
                )?;
                if reply.code == 334 {
                    // The error document; an empty answer yields the 5xx.
                    return finish(self.command("", true)?);
                }
                finish(reply)
            }
            Secret::Password(password) => {
                if offers("PLAIN") || mechanisms.is_empty() {
                    let reply = self.command(
                        &format!("AUTH PLAIN {}", plain_payload(user, password.expose())),
                        true,
                    )?;
                    finish(reply)
                } else if offers("LOGIN") {
                    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
                    self.command("AUTH LOGIN", false)?;
                    self.command(&b64(user), true)?;
                    finish(self.command(&b64(password.expose()), true)?)
                } else {
                    Err(SmtpError::Fail(Fail::new(
                        ConnectionErrorKind::MissingServerFeature,
                        "the outgoing server offers no password sign-in",
                    )))
                }
            }
        }
    }

    /// Submit one message. `data` is the RFC 5322 message as it should be
    /// transmitted (no `Bcc` header).
    pub fn send(
        &mut self,
        from: &str,
        recipients: &[String],
        data: &[u8],
    ) -> Result<(), SmtpError> {
        let valid = |a: &str| !a.is_empty() && !a.contains(['\r', '\n', '<', '>', ' ']);
        if !valid(from) || recipients.is_empty() || !recipients.iter().all(|r| valid(r)) {
            return Err(SmtpError::Reply {
                code: 553,
                text: "invalid sender or recipient address".into(),
            });
        }
        let deny = |e: SmtpError| e;
        self.command(&format!("MAIL FROM:<{from}>"), false)
            .and_then(require_2xx)
            .map_err(deny)?;
        for rcpt in recipients {
            self.command(&format!("RCPT TO:<{rcpt}>"), false)
                .and_then(require_2xx)?;
        }
        let reply = self.command("DATA", false)?;
        if reply.code != 354 {
            return Err(SmtpError::Reply {
                code: reply.code,
                text: reply.text,
            });
        }
        // A failed write never transmitted the final `.`: not sent.
        self.io.write_all(&dot_stuff(data))?;
        // From here the server may have the message: a transport failure
        // is "may have been sent", a reply is the server's verdict.
        let reply = self.read_reply().map_err(SmtpError::LostReply)?;
        require_2xx(reply)?;
        Ok(())
    }

    pub fn quit(mut self) {
        let _ = self.io.write_all(b"QUIT\r\n");
        let _ = self.read_reply();
        self.io.shutdown();
    }
}

fn require_2xx(reply: Reply) -> Result<Reply, SmtpError> {
    if (200..300).contains(&reply.code) {
        Ok(reply)
    } else {
        Err(SmtpError::Reply {
            code: reply.code,
            text: reply.text,
        })
    }
}

/// CRLF line endings, a doubled leading dot, and the terminating
/// `CRLF.CRLF` (RFC 5321 section 4.5.2).
pub fn dot_stuff(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 40 + 8);
    let mut at_line_start = true;
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        if at_line_start && b == b'.' {
            out.push(b'.');
        }
        match b {
            b'\r' if data.get(i + 1) == Some(&b'\n') => {
                out.extend_from_slice(b"\r\n");
                i += 1;
                at_line_start = true;
            }
            b'\n' | b'\r' => {
                out.extend_from_slice(b"\r\n");
                at_line_start = true;
            }
            _ => {
                out.push(b);
                at_line_start = false;
            }
        }
        i += 1;
    }
    if !at_line_start {
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b".\r\n");
    out
}

/// Undo [`dot_stuff`] on what a server read up to (not including) the
/// terminating line. Used by the mock server.
pub fn dot_unstuff(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for line in data.split_inclusive(|b| *b == b'\n') {
        if line.starts_with(b"..") {
            out.extend_from_slice(&line[1..]);
        } else {
            out.extend_from_slice(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_stuffing_round_trips_and_normalises_line_endings() {
        let message = b"Subject: x\n\n.hidden\r\nline\n..two\rlast";
        let wire = dot_stuff(message);
        assert_eq!(
            wire,
            b"Subject: x\r\n\r\n..hidden\r\nline\r\n...two\r\nlast\r\n.\r\n"
        );
        let body = &wire[..wire.len() - 3];
        assert_eq!(
            dot_unstuff(body),
            b"Subject: x\r\n\r\n.hidden\r\nline\r\n..two\r\nlast\r\n"
        );
        assert_eq!(dot_stuff(b""), b".\r\n");
    }

    #[test]
    fn reply_codes_map_to_the_contract() {
        let id = AccountId(1);
        let gmail = MailProvider::Gmail;
        let reply = |code| SmtpError::Reply {
            code,
            text: "x".into(),
        };
        assert!(matches!(
            reply(535).into_error(gmail, id),
            Error::AuthRequired { .. }
        ));
        let temporary = reply(451).into_error(gmail, id);
        assert!(temporary.is_transient(), "{temporary}");
        let permanent = reply(550).into_error(gmail, id);
        assert!(!permanent.is_transient(), "{permanent}");
        assert!(matches!(permanent, Error::Http { status: 400, .. }));
    }
}

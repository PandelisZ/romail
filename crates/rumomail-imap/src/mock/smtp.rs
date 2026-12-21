//! One SMTP submission session of the mock server.

use super::{MockAction, SentMail, Shared};
use crate::net::{Fail, LineIo};
use base64::Engine;
use std::sync::Arc;
use std::time::Duration;

enum Next {
    Go,
    Close,
    /// The client asked for TLS on a STARTTLS port.
    Upgrade,
}

pub(crate) struct Session {
    shared: Arc<Shared>,
    pub(crate) io: LineIo,
    tls: bool,
    authed: bool,
    from: Option<String>,
    recipients: Vec<String>,
}

fn address(argument: &str) -> String {
    let after = argument.split_once(':').map_or(argument, |(_, a)| a).trim();
    let inner = match (after.find('<'), after.find('>')) {
        (Some(open), Some(close)) if open < close => &after[open + 1..close],
        _ => after.split(' ').next().unwrap_or(""),
    };
    inner.trim().to_owned()
}

impl Session {
    pub(crate) fn new(shared: Arc<Shared>, io: LineIo, tls: bool) -> Self {
        Session {
            shared,
            io,
            tls,
            authed: false,
            from: None,
            recipients: Vec::new(),
        }
    }

    fn say(&mut self, text: &str) -> Result<(), Fail> {
        self.io.write_all(format!("{text}\r\n").as_bytes())
    }

    /// A fault for `verb`: `Some(next)` when it was acted on.
    fn fault(&mut self, verb: &str) -> Result<Option<Next>, Fail> {
        let action = self.shared.state.lock().take_smtp_fault(verb);
        Ok(match action {
            None | Some(MockAction::DropMidResponse) => None,
            Some(MockAction::Reply(text)) => {
                self.say(&text)?;
                Some(Next::Go)
            }
            Some(MockAction::Drop) => Some(Next::Close),
            Some(MockAction::Stall) => {
                while !self.shared.stop.is_cancelled() {
                    if self.io.poll_line(Duration::from_millis(50)).is_err() {
                        break;
                    }
                }
                Some(Next::Close)
            }
        })
    }

    /// Serve until the client leaves. `true` when it asked for STARTTLS:
    /// the caller upgrades the stream and runs a new session.
    pub(crate) fn run(&mut self, greet: bool) -> Result<bool, Fail> {
        if greet {
            let greeting = self.shared.state.lock().smtp_greeting.clone();
            match greeting {
                Some(text) => {
                    self.say(&text)?;
                    if !text.starts_with("220") {
                        return Ok(false);
                    }
                }
                None => self.say("220 mock.example ESMTP ready")?,
            }
        }
        loop {
            let raw = self.io.read_line()?;
            let text = String::from_utf8_lossy(&raw).trim_end().to_owned();
            let (verb, argument) = match text.split_once(' ') {
                Some((verb, argument)) => (verb.to_ascii_uppercase(), argument.to_owned()),
                None => (text.to_ascii_uppercase(), String::new()),
            };
            self.shared.state.lock().smtp_log.push(if verb == "AUTH" {
                // Never the credentials.
                format!("AUTH {}", argument.split(' ').next().unwrap_or(""))
            } else {
                text.chars().take(200).collect()
            });
            match self.fault(&verb)? {
                Some(Next::Go) => continue,
                Some(_) => return Ok(false),
                None => {}
            }
            match self.command(&verb, &argument)? {
                Next::Go => {}
                Next::Close => return Ok(false),
                Next::Upgrade => return Ok(true),
            }
        }
    }

    fn command(&mut self, verb: &str, argument: &str) -> Result<Next, Fail> {
        let config = self.shared.config.clone();
        match verb {
            "EHLO" | "HELO" => {
                let mut lines = vec!["mock.example at your service".to_owned()];
                lines.push("SIZE 35882577".into());
                lines.push("8BITMIME".into());
                if self.tls {
                    let mut mechanisms = vec!["LOGIN"];
                    if config.auth_plain {
                        mechanisms.push("PLAIN");
                    }
                    if config.oauth_token.is_some() {
                        mechanisms.push("XOAUTH2");
                    }
                    lines.push(format!("AUTH {}", mechanisms.join(" ")));
                } else if config.starttls {
                    lines.push("STARTTLS".into());
                }
                lines.push("ENHANCEDSTATUSCODES".into());
                let last = lines.len() - 1;
                let mut out = String::new();
                for (i, line) in lines.iter().enumerate() {
                    out.push_str(&format!(
                        "250{}{line}\r\n",
                        if i == last { ' ' } else { '-' }
                    ));
                }
                self.io.write_all(out.as_bytes())?;
            }
            "STARTTLS" => {
                if self.tls || !config.starttls {
                    self.say("503 5.5.1 STARTTLS is not available")?;
                } else {
                    self.say("220 2.0.0 Ready to start TLS")?;
                    return Ok(Next::Upgrade);
                }
            }
            "AUTH" => {
                if !self.tls {
                    self.shared.state.lock().plaintext_auth_attempts += 1;
                    self.say("530 5.7.0 Must issue a STARTTLS command first")?;
                    return Ok(Next::Go);
                }
                self.auth(argument)?;
            }
            "MAIL" => {
                if !self.authed {
                    self.say("530 5.7.0 Authentication Required")?;
                } else {
                    self.from = Some(address(argument));
                    self.recipients.clear();
                    self.say("250 2.1.0 OK")?;
                }
            }
            "RCPT" => {
                if self.from.is_none() {
                    self.say("503 5.5.1 MAIL first")?;
                } else {
                    self.recipients.push(address(argument));
                    self.say("250 2.1.5 OK")?;
                }
            }
            "DATA" => {
                if self.from.is_none() || self.recipients.is_empty() {
                    self.say("503 5.5.1 RCPT first")?;
                    return Ok(Next::Go);
                }
                self.say("354 Go ahead")?;
                let mut data = Vec::new();
                loop {
                    let line = self.io.read_line()?;
                    if line == b".\r\n" || line == b".\n" {
                        break;
                    }
                    data.extend_from_slice(&line);
                }
                let data = crate::smtp::dot_unstuff(&data);
                // A fault after the message was transmitted. `DropMidResponse`
                // here: the server accepts (delivers) the message and the
                // connection dies before its final reply is read.
                let lose_reply = {
                    let mut st = self.shared.state.lock();
                    let lose = st.peek_smtp_fault("BODY") == Some(MockAction::DropMidResponse);
                    if lose {
                        st.take_smtp_fault("BODY");
                    }
                    lose
                };
                if !lose_reply {
                    match self.fault("BODY")? {
                        Some(Next::Go) => {
                            self.from = None;
                            return Ok(Next::Go);
                        }
                        Some(next) => return Ok(next),
                        None => {}
                    }
                }
                let from = self.from.take().unwrap_or_default();
                let recipients = std::mem::take(&mut self.recipients);
                let to_self = recipients
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(&config.email));
                {
                    let mut st = self.shared.state.lock();
                    super::imap::file_sent_copy(&mut st.store, data.clone(), to_self);
                    st.sent.push(SentMail {
                        from,
                        recipients,
                        data,
                    });
                }
                if lose_reply {
                    return Ok(Next::Close);
                }
                self.say("250 2.0.0 OK queued")?;
            }
            "RSET" => {
                self.from = None;
                self.recipients.clear();
                self.say("250 2.0.0 OK")?;
            }
            "NOOP" => self.say("250 2.0.0 OK")?,
            "QUIT" => {
                self.say("221 2.0.0 closing connection")?;
                return Ok(Next::Close);
            }
            _ => self.say("502 5.5.1 Unrecognized command")?,
        }
        Ok(Next::Go)
    }

    fn auth(&mut self, argument: &str) -> Result<(), Fail> {
        let config = self.shared.config.clone();
        let b64 = base64::engine::general_purpose::STANDARD;
        let decode = |text: &str| {
            String::from_utf8_lossy(&b64.decode(text.trim()).unwrap_or_default()).into_owned()
        };
        let mut words = argument.split(' ');
        let mechanism = words.next().unwrap_or("").to_ascii_uppercase();
        let initial = words.next().map(str::to_owned);
        let mut oauth = false;
        // (user, secret)
        let offered: Option<(String, String)> = match mechanism.as_str() {
            "PLAIN" if config.auth_plain => {
                let payload = match initial {
                    Some(p) => p,
                    None => {
                        self.say("334 ")?;
                        String::from_utf8_lossy(&self.io.read_line()?).into_owned()
                    }
                };
                let text = decode(&payload);
                let mut parts = text.split('\0');
                let _authzid = parts.next();
                match (parts.next(), parts.next()) {
                    (Some(user), Some(password)) => Some((user.to_owned(), password.to_owned())),
                    _ => None,
                }
            }
            "LOGIN" => {
                self.say("334 VXNlcm5hbWU6")?;
                let user = decode(&String::from_utf8_lossy(&self.io.read_line()?));
                self.say("334 UGFzc3dvcmQ6")?;
                let password = decode(&String::from_utf8_lossy(&self.io.read_line()?));
                Some((user, password))
            }
            "XOAUTH2" if config.oauth_token.is_some() => {
                oauth = true;
                let text = decode(&initial.unwrap_or_default());
                let mut user = None;
                let mut token = None;
                for field in text.split('\u{1}') {
                    if let Some(u) = field.strip_prefix("user=") {
                        user = Some(u.to_owned());
                    } else if let Some(t) = field.strip_prefix("auth=Bearer ") {
                        token = Some(t.to_owned());
                    }
                }
                user.zip(token)
            }
            _ => {
                return self.say("504 5.7.4 Unrecognized authentication type");
            }
        };
        let refusal = self.shared.state.lock().smtp_login_failure.clone();
        if let Some(text) = refusal {
            return self.say(&text);
        }
        let accepted = offered.is_some_and(|(user, secret)| {
            user.eq_ignore_ascii_case(&config.email)
                && if oauth {
                    Some(&secret) == config.oauth_token.as_ref()
                } else {
                    secret == config.password
                }
        });
        if accepted {
            self.authed = true;
            return self.say("235 2.7.0 Accepted");
        }
        if oauth {
            let document = b64.encode(r#"{"status":"400","schemes":"Bearer"}"#);
            self.say(&format!("334 {document}"))?;
            self.io.read_line()?;
        }
        self.io.write_all(
            b"535-5.7.8 Username and Password not accepted. For more information, go to\r\n\
              535 5.7.8  https://support.google.com/mail/?p=BadCredentials mock\r\n",
        )
    }
}

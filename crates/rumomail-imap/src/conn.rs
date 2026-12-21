//! One IMAP connection: connect (implicit TLS or mandatory STARTTLS),
//! greeting, `CAPABILITY`, sign-in (`AUTHENTICATE PLAIN` / `LOGIN` /
//! `AUTHENTICATE XOAUTH2`), `ENABLE QRESYNC`, `SELECT`, and running
//! commands with literals.
//!
//! Credentials are written to the TLS stream only. The tracer prints the
//! command name and `<redacted>` for sign-in commands and never prints
//! literal data or message content.

use crate::net::{Fail, IoOptions, LineIo, connect_tcp, tls_handshake};
use crate::proto::{
    Cmd, CmdPart, ServerLine, Status, StatusLine, Untagged, parse_server_line, quote,
};
use base64::Engine;
use rumomail_core::account::{
    AppPassword, ConnectionErrorKind, ConnectionStage, MailProvider, ServerEndpoint,
    TransportSecurity, classify_login_failure,
};
use rumomail_core::{AccountId, CancelToken, Error};
use rustls::ClientConfig;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

/// What signs the session in. No `Debug`: neither variant may be printed.
pub enum Secret {
    Password(AppPassword),
    /// An OAuth access token for XOAUTH2.
    Bearer(String),
}

/// A command the server refused, or a transport failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImapError {
    Fail(Fail),
    No(StatusLine),
    Bad(StatusLine),
}

impl From<Fail> for ImapError {
    fn from(f: Fail) -> Self {
        ImapError::Fail(f)
    }
}

impl ImapError {
    /// Whether the connection can no longer be used.
    pub fn is_fatal(&self) -> bool {
        matches!(self, ImapError::Fail(_))
    }

    /// The contract error (see `MailBackend`'s error contract).
    pub fn into_error(self, provider: MailProvider, account_id: AccountId) -> Error {
        let line = match self {
            ImapError::Fail(fail) => return fail.into_error(provider, account_id),
            ImapError::No(line) | ImapError::Bad(line) => line,
        };
        let text = line.full_text();
        let lower = text.to_ascii_lowercase();
        let has = |needle: &str| lower.contains(needle);
        if has("[unavailable]")
            || has("[limit]")
            || has("[inuse]")
            || has("[throttled]")
            || has("too many simultaneous connections")
            || has("temporary system error")
        {
            Error::RateLimited { retry_after: None }
        } else if has("[nonexistent]") || has("[trycreate]") {
            Error::NotFound(clean(&text))
        } else if has("[authenticationfailed]") || has("[authorizationfailed]") {
            Error::AuthRequired {
                account_id: Some(account_id),
                message: clean(&text),
            }
        } else {
            Error::Http {
                status: 400,
                message: clean(&text),
            }
        }
    }
}

/// Server text made safe for an error message.
pub fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// The selected mailbox as the server described it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selected {
    pub name: String,
    pub uid_validity: u32,
    pub uid_next: u32,
    /// 0 when the mailbox has no mod-sequences.
    pub highest_modseq: u64,
    pub exists: u32,
}

/// A completed command.
#[derive(Clone, Debug)]
pub struct Response {
    pub untagged: Vec<Untagged>,
    pub status: StatusLine,
}

impl Response {
    pub fn fetches(&self) -> impl Iterator<Item = &crate::proto::FetchItems> {
        self.untagged.iter().filter_map(|u| match u {
            Untagged::Fetch { items, .. } => Some(items.as_ref()),
            _ => None,
        })
    }

    /// UIDs of a `SEARCH` / `ESEARCH` answer.
    pub fn search_uids(&self) -> Vec<u32> {
        let mut out = Vec::new();
        for u in &self.untagged {
            match u {
                Untagged::Search(uids) => out.extend_from_slice(uids),
                Untagged::Esearch {
                    all: Some(ranges), ..
                } => out.extend(crate::proto::expand_ranges(ranges)),
                _ => {}
            }
        }
        out
    }
}

pub struct Conn {
    io: LineIo,
    tag: u32,
    pub caps: HashSet<String>,
    pub selected: Option<Selected>,
    /// `ENABLE QRESYNC` succeeded.
    pub qresync: bool,
    pub last_used: Instant,
    /// Commands run on this connection (the pool's staleness probe uses it).
    pub commands: u64,
}

/// A failure during [`Conn::open`], with the stage it happened in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageFail {
    pub stage: ConnectionStage,
    pub fail: Fail,
}

fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// The SASL XOAUTH2 initial response.
pub fn xoauth2_payload(user: &str, token: &str) -> String {
    b64(format!("user={user}\x01auth=Bearer {token}\x01\x01").as_bytes())
}

/// The SASL PLAIN initial response.
pub fn plain_payload(user: &str, password: &str) -> String {
    b64(format!("\0{user}\0{password}").as_bytes())
}

impl Conn {
    /// Connect and sign in. `on_stage` is told when `ImapConnect` and
    /// `ImapLogin` have passed.
    pub fn open(
        endpoint: &ServerEndpoint,
        user: &str,
        secret: &Secret,
        tls: &Arc<ClientConfig>,
        options: &IoOptions,
        on_stage: &mut dyn FnMut(ConnectionStage),
    ) -> Result<Conn, StageFail> {
        use ConnectionErrorKind as K;
        let at = |stage: ConnectionStage| move |fail: Fail| StageFail { stage, fail };
        let connect = at(ConnectionStage::ImapConnect);
        let tcp = connect_tcp(&endpoint.host, endpoint.port, options).map_err(connect)?;
        let mut conn = match endpoint.security {
            TransportSecurity::Tls => {
                let wire = tls_handshake(tcp, &endpoint.host, tls, options).map_err(connect)?;
                let mut conn = Conn::over(LineIo::new(wire, options));
                conn.greeting().map_err(connect)?;
                conn
            }
            TransportSecurity::StartTls => {
                // Plain until STARTTLS; nothing but CAPABILITY is sent.
                let mut plain = Conn::over(LineIo::new(Box::new(tcp), options));
                plain.greeting().map_err(connect)?;
                if plain.caps.is_empty() {
                    plain.capability().map_err(|e| connect(as_fail(e)))?;
                }
                if !plain.has("STARTTLS") {
                    return Err(connect(Fail::new(
                        K::TlsUnavailable,
                        "the server does not offer STARTTLS",
                    )));
                }
                plain
                    .run(Cmd::new("STARTTLS"))
                    .map_err(|e| connect(as_fail(e)))?;
                let tcp = plain.io.into_wire();
                let tcp = into_tcp(tcp).map_err(connect)?;
                let wire = tls_handshake(tcp, &endpoint.host, tls, options).map_err(connect)?;
                // Capabilities from before the handshake are discarded.
                Conn::over(LineIo::new(wire, options))
            }
        };
        on_stage(ConnectionStage::ImapConnect);

        let login = at(ConnectionStage::ImapLogin);
        if conn.caps.is_empty() {
            conn.capability().map_err(|e| login(as_fail(e)))?;
        }
        conn.sign_in(user, secret).map_err(login)?;
        if conn.has("ENABLE") && conn.has("QRESYNC") {
            match conn.run(Cmd::new("ENABLE QRESYNC")) {
                Ok(_) => conn.qresync = true,
                Err(e) if e.is_fatal() => return Err(login(as_fail(e))),
                Err(_) => {}
            }
        }
        on_stage(ConnectionStage::ImapLogin);
        Ok(conn)
    }

    fn over(io: LineIo) -> Conn {
        Conn {
            io,
            tag: 0,
            caps: HashSet::new(),
            selected: None,
            qresync: false,
            last_used: Instant::now(),
            commands: 0,
        }
    }

    pub fn has(&self, capability: &str) -> bool {
        self.caps.contains(capability)
    }

    /// Ends a wait for the server early (see [`crate::net::Waker`]).
    pub fn waker(&mut self) -> crate::net::Waker {
        self.io.waker()
    }

    /// Waits on this connection that ended without data from the server.
    pub fn idle_wakeups(&self) -> u64 {
        self.io.idle_wakeups()
    }

    pub fn set_cancel(&mut self, cancel: Option<CancelToken>) {
        self.io.set_cancel(cancel);
    }

    pub fn shutdown(&mut self) {
        self.io.shutdown();
    }

    fn greeting(&mut self) -> Result<(), Fail> {
        use ConnectionErrorKind as K;
        let unit = self.io.read_unit(false)?;
        let line = parse_server_line(&unit)
            .map_err(|_| Fail::protocol("the server did not send an IMAP greeting"))?;
        match line {
            ServerLine::Untagged(Untagged::Status(status)) => match status.status {
                Status::Ok | Status::Preauth => {
                    self.take_capability_code(&status);
                    Ok(())
                }
                _ => {
                    let text = status.full_text();
                    let kind = match classify_login_failure(&text) {
                        K::ServerBusy => K::ServerBusy,
                        _ => K::Other,
                    };
                    Err(Fail::new(kind, clean(&text)))
                }
            },
            _ => Err(Fail::protocol("the server did not send an IMAP greeting")),
        }
    }

    fn take_capability_code(&mut self, status: &StatusLine) {
        if status.code_name().as_deref() == Some("CAPABILITY") {
            self.caps = status
                .code_args()
                .unwrap_or("")
                .split(' ')
                .filter(|c| !c.is_empty())
                .map(|c| c.to_ascii_uppercase())
                .collect();
        }
    }

    pub fn capability(&mut self) -> Result<(), ImapError> {
        let response = self.run(Cmd::new("CAPABILITY"))?;
        for u in response.untagged {
            if let Untagged::Capability(caps) = u {
                self.caps = caps.into_iter().collect();
            }
        }
        Ok(())
    }

    fn sign_in(&mut self, user: &str, secret: &Secret) -> Result<(), Fail> {
        use ConnectionErrorKind as K;
        let sasl_ir = self.has("SASL-IR");
        let (result, oauth) = match secret {
            Secret::Bearer(token) => {
                if !self.has("AUTH=XOAUTH2") {
                    return Err(Fail::new(
                        K::OAuthRejected,
                        "the server does not offer XOAUTH2 sign-in",
                    ));
                }
                let payload = xoauth2_payload(user, token);
                (self.authenticate("XOAUTH2", payload, sasl_ir), true)
            }
            Secret::Password(password) => {
                let result = if self.has("AUTH=PLAIN") {
                    let payload = plain_payload(user, password.expose());
                    self.authenticate("PLAIN", payload, sasl_ir)
                } else if !self.has("LOGINDISABLED") {
                    self.run(
                        Cmd::new("LOGIN")
                            .string(user)
                            .string(password.expose())
                            .secret(),
                    )
                } else {
                    return Err(Fail::new(
                        K::MissingServerFeature,
                        "the server offers no password sign-in",
                    ));
                };
                (result, false)
            }
        };
        match result {
            Ok(response) => {
                self.caps.clear();
                self.take_capability_code(&response.status);
                for u in &response.untagged {
                    if let Untagged::Capability(caps) = u {
                        self.caps = caps.iter().cloned().collect();
                    }
                }
                if self.caps.is_empty() {
                    self.capability().map_err(as_fail)?;
                }
                Ok(())
            }
            Err(ImapError::Fail(fail)) => Err(fail),
            Err(ImapError::No(line)) | Err(ImapError::Bad(line)) => {
                let text = line.full_text();
                let mut kind = classify_login_failure(&text);
                if oauth && matches!(kind, K::WrongPassword | K::Other) {
                    kind = K::OAuthRejected;
                }
                Err(Fail::new(kind, clean(&text)))
            }
        }
    }

    /// `AUTHENTICATE <mechanism>` with one client response. A server
    /// challenge after that response (XOAUTH2's error document) is answered
    /// with an empty line, as the mechanism requires.
    fn authenticate(
        &mut self,
        mechanism: &str,
        payload: String,
        sasl_ir: bool,
    ) -> Result<Response, ImapError> {
        let mut pending = (!sasl_ir).then(|| payload.clone());
        let cmd = if sasl_ir {
            Cmd::new("AUTHENTICATE").raw(mechanism).raw(&payload)
        } else {
            Cmd::new("AUTHENTICATE").raw(mechanism)
        };
        self.run_with(cmd.secret(), &mut |_challenge| {
            pending.take().unwrap_or_default().into_bytes()
        })
    }

    /// Run a command to its tagged completion.
    pub fn run(&mut self, cmd: Cmd) -> Result<Response, ImapError> {
        self.run_with(cmd, &mut |_| Vec::new())
    }

    fn next_tag(&mut self) -> String {
        self.tag += 1;
        format!("R{}", self.tag)
    }

    fn trace_command(tag: &str, cmd: &Cmd) {
        if !tracing::enabled!(target: "rumomail_imap::wire", tracing::Level::TRACE) {
            return;
        }
        if cmd.secret {
            tracing::trace!(target: "rumomail_imap::wire", "C: {tag} {} <redacted>", cmd.name());
            return;
        }
        // Arguments are user data (search text, mailbox names, message
        // content): the trace has the verb and the size, nothing else.
        let size: usize = cmd
            .parts
            .iter()
            .map(|part| match part {
                CmdPart::Text(t) => t.len(),
                CmdPart::Literal(data) => data.len(),
            })
            .sum();
        tracing::trace!(target: "rumomail_imap::wire", "C: {tag} {} ({size} bytes)", cmd.name());
    }

    /// Run a command; `on_continuation` supplies the line to send for each
    /// continuation request that is not for one of the command's literals.
    pub fn run_with(
        &mut self,
        cmd: Cmd,
        on_continuation: &mut dyn FnMut(&str) -> Vec<u8>,
    ) -> Result<Response, ImapError> {
        let tag = self.next_tag();
        Self::trace_command(&tag, &cmd);
        self.commands += 1;
        let mut untagged = Vec::new();
        let non_sync = self.has("LITERAL+");
        let small_non_sync = self.has("LITERAL-");
        let mut out = format!("{tag} ").into_bytes();
        for part in &cmd.parts {
            match part {
                CmdPart::Text(text) => out.extend_from_slice(text.as_bytes()),
                CmdPart::Literal(data) => {
                    if non_sync || (small_non_sync && data.len() <= 4096) {
                        out.extend_from_slice(format!("{{{}+}}\r\n", data.len()).as_bytes());
                    } else {
                        out.extend_from_slice(format!("{{{}}}\r\n", data.len()).as_bytes());
                        self.io.write_all(&out)?;
                        out.clear();
                        // Wait for the go-ahead; a tagged answer here means
                        // the server refused the command.
                        loop {
                            match self.read_line()? {
                                ServerLine::Continuation(_) => break,
                                ServerLine::Untagged(u) => self.note(u, &mut untagged),
                                ServerLine::Tagged { status, .. } => {
                                    return Err(refusal(status));
                                }
                            }
                        }
                    }
                    out.extend_from_slice(data);
                }
            }
        }
        out.extend_from_slice(b"\r\n");
        self.io.write_all(&out)?;
        loop {
            match self.read_line()? {
                ServerLine::Continuation(text) => {
                    let mut answer = on_continuation(&text);
                    answer.extend_from_slice(b"\r\n");
                    self.io.write_all(&answer)?;
                }
                ServerLine::Untagged(u) => self.note(u, &mut untagged),
                ServerLine::Tagged { tag: got, status } => {
                    if got != tag {
                        continue;
                    }
                    self.last_used = Instant::now();
                    tracing::trace!(
                        target: "rumomail_imap::wire",
                        "S: {tag} {:?} {}",
                        status.status,
                        status.code_name().unwrap_or_default()
                    );
                    return match status.status {
                        Status::Ok => Ok(Response { untagged, status }),
                        _ => Err(refusal(status)),
                    };
                }
            }
        }
    }

    fn read_line(&mut self) -> Result<ServerLine, Fail> {
        let unit = self.io.read_unit(false)?;
        parse_server_line(&unit).map_err(|e| Fail::protocol(e.to_string()))
    }

    /// Bookkeeping for an untagged response, then keep it for the caller.
    fn note(&mut self, u: Untagged, sink: &mut Vec<Untagged>) {
        match &u {
            Untagged::Exists(n) => {
                if let Some(selected) = &mut self.selected {
                    selected.exists = *n;
                }
            }
            Untagged::Expunge(_) => {
                if let Some(selected) = &mut self.selected {
                    selected.exists = selected.exists.saturating_sub(1);
                }
            }
            _ => {}
        }
        sink.push(u);
    }

    /// `SELECT`, with `(QRESYNC (uidvalidity modseq))` when enabled and a
    /// known position is given, else `(CONDSTORE)` when available. The
    /// response's untagged data (`VANISHED (EARLIER)`, changed `FETCH`es)
    /// is returned with the mailbox description.
    pub fn select(
        &mut self,
        mailbox: &str,
        known: Option<(u32, u64)>,
    ) -> Result<(Selected, Vec<Untagged>), ImapError> {
        let mut cmd = Cmd::new("SELECT").mailbox(mailbox);
        match known {
            Some((uid_validity, modseq)) if self.qresync && modseq > 0 => {
                cmd = cmd.raw(&format!("(QRESYNC ({uid_validity} {modseq}))"));
            }
            _ if self.has("CONDSTORE") || self.qresync => cmd = cmd.raw("(CONDSTORE)"),
            _ => {}
        }
        self.selected = None;
        let response = self.run(cmd)?;
        let mut selected = Selected {
            name: mailbox.to_owned(),
            uid_validity: 0,
            uid_next: 0,
            highest_modseq: 0,
            exists: 0,
        };
        for u in &response.untagged {
            match u {
                Untagged::Exists(n) => selected.exists = *n,
                Untagged::Status(status) => {
                    if let Some(n) = status.code_number("UIDVALIDITY") {
                        selected.uid_validity = n as u32;
                    } else if let Some(n) = status.code_number("UIDNEXT") {
                        selected.uid_next = n as u32;
                    } else if let Some(n) = status.code_number("HIGHESTMODSEQ") {
                        selected.highest_modseq = n;
                    }
                }
                _ => {}
            }
        }
        self.selected = Some(selected.clone());
        if selected.uid_next == 0 {
            // UIDNEXT is optional in the SELECT answer (RFC 3501 6.3.1).
            selected.uid_next = 1;
            if selected.exists > 0 {
                let response = self.run(Cmd::new("UID FETCH").raw("*").raw("(UID)"))?;
                let max = response.fetches().filter_map(|f| f.uid).max().unwrap_or(0);
                selected.uid_next = max + 1;
            }
            self.selected = Some(selected.clone());
        }
        Ok((selected, response.untagged))
    }

    /// Make `mailbox` the selected one unless it already is.
    pub fn ensure_selected(&mut self, mailbox: &str) -> Result<Selected, ImapError> {
        match &self.selected {
            Some(selected) if selected.name == mailbox => Ok(selected.clone()),
            _ => Ok(self.select(mailbox, None)?.0),
        }
    }

    /// `STATUS mailbox (MESSAGES UIDNEXT UIDVALIDITY [HIGHESTMODSEQ])`.
    pub fn status(&mut self, mailbox: &str) -> Result<Selected, ImapError> {
        let items = if self.has("CONDSTORE") || self.qresync {
            "(MESSAGES UIDNEXT UIDVALIDITY HIGHESTMODSEQ)"
        } else {
            "(MESSAGES UIDNEXT UIDVALIDITY)"
        };
        let response = self.run(Cmd::new("STATUS").mailbox(mailbox).raw(items))?;
        let mut out = Selected {
            name: mailbox.to_owned(),
            uid_validity: 0,
            uid_next: 1,
            highest_modseq: 0,
            exists: 0,
        };
        for u in &response.untagged {
            if let Untagged::MailboxStatus { items, .. } = u {
                for (key, value) in items {
                    match key.as_str() {
                        "MESSAGES" => out.exists = *value as u32,
                        "UIDNEXT" => out.uid_next = *value as u32,
                        "UIDVALIDITY" => out.uid_validity = *value as u32,
                        "HIGHESTMODSEQ" => out.highest_modseq = *value,
                        _ => {}
                    }
                }
            }
        }
        Ok(out)
    }

    // ----- IDLE (RFC 2177) ---------------------------------------------------

    /// Send `IDLE` and wait for the continuation. Untagged data that
    /// arrives first is returned.
    pub fn idle_start(&mut self) -> Result<(String, Vec<Untagged>), ImapError> {
        let tag = self.next_tag();
        tracing::trace!(target: "rumomail_imap::wire", "C: {tag} IDLE");
        self.commands += 1;
        self.io.write_all(format!("{tag} IDLE\r\n").as_bytes())?;
        let mut untagged = Vec::new();
        loop {
            match self.read_line()? {
                ServerLine::Continuation(_) => return Ok((tag, untagged)),
                ServerLine::Untagged(u) => self.note(u, &mut untagged),
                ServerLine::Tagged { status, .. } => return Err(refusal(status)),
            }
        }
    }

    /// While idling: the next untagged response, or `None` after `wait`.
    pub fn idle_poll(&mut self, wait: std::time::Duration) -> Result<Option<Untagged>, Fail> {
        let Some(first) = self.io.poll_line(wait)? else {
            return Ok(None);
        };
        let unit = self.io.finish_unit(first, false)?;
        match parse_server_line(&unit).map_err(|e| Fail::protocol(e.to_string()))? {
            ServerLine::Untagged(Untagged::Status(status)) if status.status == Status::Bye => {
                Err(Fail::new(
                    ConnectionErrorKind::Unreachable,
                    "connection closed by the server",
                ))
            }
            ServerLine::Untagged(u) => {
                let mut sink = Vec::new();
                self.note(u, &mut sink);
                Ok(sink.pop())
            }
            _ => Ok(None),
        }
    }

    /// Send `DONE` and read up to the tagged completion of `tag`.
    pub fn idle_done(&mut self, tag: &str) -> Result<Vec<Untagged>, Fail> {
        self.io.write_all(b"DONE\r\n")?;
        let mut untagged = Vec::new();
        loop {
            match self.read_line()? {
                ServerLine::Untagged(u) => self.note(u, &mut untagged),
                ServerLine::Tagged { tag: got, .. } if got == tag => {
                    self.last_used = Instant::now();
                    return Ok(untagged);
                }
                _ => {}
            }
        }
    }
}

fn refusal(status: StatusLine) -> ImapError {
    match status.status {
        Status::Bad => ImapError::Bad(status),
        _ => ImapError::No(status),
    }
}

/// A refusal where only a transport failure was expected.
pub fn as_fail(e: ImapError) -> Fail {
    match e {
        ImapError::Fail(fail) => fail,
        ImapError::No(line) | ImapError::Bad(line) => {
            let text = line.full_text();
            let kind = match classify_login_failure(&text) {
                ConnectionErrorKind::ServerBusy => ConnectionErrorKind::ServerBusy,
                _ => ConnectionErrorKind::Other,
            };
            Fail::new(kind, clean(&text))
        }
    }
}

/// Recover the `TcpStream` under a plain [`crate::net::Wire`] for the
/// STARTTLS upgrade.
fn into_tcp(wire: Box<dyn crate::net::Wire>) -> Result<std::net::TcpStream, Fail> {
    crate::net::wire_into_tcp(wire)
        .ok_or_else(|| Fail::new(ConnectionErrorKind::Other, "STARTTLS on a non-TCP stream"))
}

/// A quoted string for places where the encoder's `string` is not used.
pub fn q(text: &str) -> String {
    quote(text)
}

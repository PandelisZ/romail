//! One IMAP session of the mock server.

use super::mail::{body_structure, section};
use super::search::{self, Candidate};
use super::store::{Mbox, Place, Slot, Store};
use super::{MockAction, Shared, State};
use crate::net::{Fail, LineIo};
use crate::proto::{
    Parser, Value, format_internal_date, parse_internal_date, parse_seqset, quote, ranges_contain,
    seqsets, utf7_decode, utf7_encode,
};
use base64::Engine;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// The selected mailbox as this session has been told about it.
struct View {
    name: String,
    uid_validity: u32,
    /// UIDs in sequence-number order.
    known: Vec<u32>,
    seen_modseq: u64,
}

pub(crate) struct Session {
    shared: Arc<Shared>,
    io: LineIo,
    authed: bool,
    qresync: bool,
    view: Option<View>,
}

enum Flow {
    Continue,
    Close,
}

/// A refusal: the text after the tag (`NO …` / `BAD …`).
type Refused = String;

fn no(text: &str) -> Refused {
    format!("NO {text}")
}

fn bad(text: &str) -> Refused {
    format!("BAD {text}")
}

fn line(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(text.as_bytes());
    out.extend_from_slice(b"\r\n");
}

fn mailbox_arg(v: Option<&Value>) -> Result<String, Refused> {
    let name = v
        .and_then(Value::text)
        .ok_or_else(|| bad("missing mailbox name"))?;
    let name = utf7_decode(&name);
    Ok(if name.eq_ignore_ascii_case("INBOX") {
        "INBOX".to_owned()
    } else {
        name
    })
}

fn flags_of(store: &Store, slot: &Slot) -> String {
    let mut flags: Vec<String> = store
        .msgs
        .get(&slot.id)
        .map(|m| m.flags.iter().cloned().collect())
        .unwrap_or_default();
    if slot.deleted {
        flags.push("\\Deleted".into());
    }
    flags.join(" ")
}

/// `n:*` against the highest number in the mailbox.
fn in_set(ranges: &[(u32, u32)], n: u32, max: u32) -> bool {
    ranges.iter().any(|(a, b)| {
        if *b == u32::MAX {
            let low = (*a).min(max);
            let high = if *a == u32::MAX { max } else { (*a).max(max) };
            low <= n && n <= high
        } else {
            ranges_contain(&[(*a, *b)], n)
        }
    })
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Session {
    pub(crate) fn new(shared: Arc<Shared>, io: LineIo) -> Self {
        Session {
            shared,
            io,
            authed: false,
            qresync: false,
            view: None,
        }
    }

    pub(crate) fn shutdown(&mut self) {
        self.io.shutdown();
    }

    fn capabilities(&self) -> String {
        let c = &self.shared.config;
        let mut caps = vec!["IMAP4rev1"];
        if self.authed {
            caps.extend(["UNSELECT", "NAMESPACE", "ID", "CHILDREN"]);
            for (on, name) in [
                (c.idle, "IDLE"),
                (c.uidplus, "UIDPLUS"),
                (c.move_ext, "MOVE"),
                (c.condstore, "CONDSTORE"),
                (c.qresync, "ENABLE"),
                (c.qresync, "QRESYNC"),
                (c.esearch, "ESEARCH"),
                (c.literal_plus, "LITERAL+"),
                (c.special_use, "SPECIAL-USE"),
                (c.gmail, "X-GM-EXT-1"),
            ] {
                if on {
                    caps.push(name);
                }
            }
        } else {
            for (on, name) in [
                (c.sasl_ir, "SASL-IR"),
                (c.auth_plain, "AUTH=PLAIN"),
                (c.oauth_token.is_some(), "AUTH=XOAUTH2"),
                (c.literal_plus, "LITERAL+"),
            ] {
                if on {
                    caps.push(name);
                }
            }
        }
        caps.join(" ")
    }

    /// Tell the session what happened in its mailbox. `false` when the
    /// mailbox is gone or was renumbered.
    fn sync(&mut self, st: &State, out: &mut Vec<u8>) -> bool {
        let condstore = self.shared.config.condstore;
        let Some(view) = &mut self.view else {
            return true;
        };
        let Some(mbox) = st.store.boxes.get(&view.name) else {
            return false;
        };
        if mbox.uid_validity != view.uid_validity {
            return false;
        }
        let mut vanished = Vec::new();
        let mut i = view.known.len();
        while i > 0 {
            i -= 1;
            if !mbox.entries.contains_key(&view.known[i]) {
                if self.qresync {
                    vanished.push(view.known[i]);
                } else {
                    line(out, &format!("* {} EXPUNGE", i + 1));
                }
                view.known.remove(i);
            }
        }
        if !vanished.is_empty() {
            for set in seqsets(&vanished, 200) {
                line(out, &format!("* VANISHED {set}"));
            }
        }
        for (i, uid) in view.known.iter().enumerate() {
            let slot = &mbox.entries[uid];
            if slot.modseq > view.seen_modseq {
                let modseq = if condstore {
                    format!(" MODSEQ ({})", slot.modseq)
                } else {
                    String::new()
                };
                line(
                    out,
                    &format!(
                        "* {} FETCH (UID {uid} FLAGS ({}){modseq})",
                        i + 1,
                        flags_of(&st.store, slot)
                    ),
                );
            }
        }
        let last = view.known.last().copied().unwrap_or(0);
        let fresh: Vec<u32> = mbox
            .entries
            .range(last + 1..)
            .map(|(uid, _)| *uid)
            .collect();
        if !fresh.is_empty() {
            view.known.extend(fresh);
            line(out, &format!("* {} EXISTS", view.known.len()));
        }
        view.seen_modseq = mbox.highest_modseq;
        true
    }

    /// Mark the session's own changes as seen (no echo for `.SILENT`).
    fn settle(&mut self, st: &State) {
        if let Some(view) = &mut self.view
            && let Some(mbox) = st.store.boxes.get(&view.name)
        {
            view.seen_modseq = mbox.highest_modseq;
        }
    }

    pub(crate) fn run(&mut self) -> Result<(), Fail> {
        let greeting = self.shared.state.lock().greeting.clone();
        match greeting {
            Some(bytes) => {
                self.io.write_all(&bytes)?;
                if !bytes.starts_with(b"* OK") {
                    return Ok(());
                }
            }
            None => {
                let text = format!(
                    "* OK [CAPABILITY {}] Mock IMAP ready\r\n",
                    self.capabilities()
                );
                self.io.write_all(text.as_bytes())?;
            }
        }
        loop {
            let unit = self.io.read_unit(true)?;
            let split = unit.iter().position(|b| *b == b' ');
            let Some(split) = split else {
                self.io.write_all(b"* BAD missing command\r\n")?;
                continue;
            };
            let tag = String::from_utf8_lossy(&unit[..split]).into_owned();
            let mut parser = Parser::new(&unit[split + 1..]);
            let mut verb = match parser.next() {
                Ok(Some(Value::Atom(a))) => a.to_ascii_uppercase(),
                _ => {
                    self.io
                        .write_all(format!("{tag} BAD missing command\r\n").as_bytes())?;
                    continue;
                }
            };
            if verb == "UID" {
                match parser.next() {
                    Ok(Some(Value::Atom(a))) => verb = format!("UID {}", a.to_ascii_uppercase()),
                    _ => {
                        self.io
                            .write_all(format!("{tag} BAD missing command\r\n").as_bytes())?;
                        continue;
                    }
                }
            }
            let secret = matches!(verb.as_str(), "LOGIN" | "AUTHENTICATE");
            let args = match parser.all() {
                Ok(args) => args,
                Err(_) => {
                    self.io
                        .write_all(format!("{tag} BAD could not parse command\r\n").as_bytes())?;
                    continue;
                }
            };
            let action = {
                let mut st = self.shared.state.lock();
                let shown = if secret {
                    verb.clone()
                } else {
                    // Arguments without message data.
                    let first_line = unit[split + 1..]
                        .split(|b| *b == b'\r')
                        .next()
                        .unwrap_or_default();
                    String::from_utf8_lossy(first_line)
                        .chars()
                        .take(240)
                        .collect()
                };
                st.log.push(shown);
                st.take_fault(&verb)
            };
            match action {
                Some(MockAction::Reply(text)) => {
                    self.io.write_all(format!("{tag} {text}\r\n").as_bytes())?;
                    continue;
                }
                Some(MockAction::Drop) => return Ok(()),
                Some(MockAction::Stall) => {
                    while !self.shared.stop.is_cancelled() {
                        // Ends when the client gives up and closes.
                        match self.io.poll_line(Duration::from_millis(50)) {
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }
                    return Ok(());
                }
                Some(MockAction::DropMidResponse) | None => {}
            }
            let mut out = Vec::new();
            let flow = self.command(&tag, &verb, &args, &mut out)?;
            if matches!(action, Some(MockAction::DropMidResponse)) {
                // Half an answer, cut inside a line, then nothing.
                let cut = (out.len() / 2).max(1).min(out.len());
                self.io.write_all(&out[..cut])?;
                return Ok(());
            }
            self.io.write_all(&out)?;
            if matches!(flow, Flow::Close) {
                return Ok(());
            }
        }
    }

    fn command(
        &mut self,
        tag: &str,
        verb: &str,
        args: &[Value],
        out: &mut Vec<u8>,
    ) -> Result<Flow, Fail> {
        // Commands that talk to the client themselves.
        match verb {
            "AUTHENTICATE" | "LOGIN" => {
                let result = self.login(verb, args)?;
                match result {
                    Ok(()) => line(
                        out,
                        &format!(
                            "{tag} OK [CAPABILITY {}] {} authenticated (Success)",
                            self.capabilities(),
                            self.shared.config.email
                        ),
                    ),
                    Err(refused) => line(out, &format!("{tag} {refused}")),
                }
                return Ok(Flow::Continue);
            }
            "IDLE" => {
                if !self.authed || !self.shared.config.idle {
                    line(out, &format!("{tag} BAD Unknown command"));
                    return Ok(Flow::Continue);
                }
                return self.idle(tag, out);
            }
            "LOGOUT" => {
                line(out, "* BYE Logging out");
                line(out, &format!("{tag} OK 73 good day (Success)"));
                return Ok(Flow::Close);
            }
            _ => {}
        }
        let shared = self.shared.clone();
        let mut st = shared.state.lock();
        // UID commands may be told about expunges at any time.
        let mut alive = self.sync(&st, out);
        let result = if alive {
            self.dispatch(&mut st, tag, verb, args, out)
        } else {
            Ok(String::new())
        };
        alive = alive && self.sync(&st, out);
        if !alive {
            out.clear();
            line(out, "* BYE [UNAVAILABLE] Mailbox changed, reconnect");
            return Ok(Flow::Close);
        }
        match result {
            Ok(text) => line(out, &format!("{tag} OK {text}")),
            Err(refused) => line(out, &format!("{tag} {refused}")),
        }
        Ok(Flow::Continue)
    }

    // ----- authentication ------------------------------------------------------

    fn login(&mut self, verb: &str, args: &[Value]) -> Result<Result<(), Refused>, Fail> {
        let config = self.shared.config.clone();
        let decode = |text: &str| {
            base64::engine::general_purpose::STANDARD
                .decode(text.trim())
                .ok()
        };
        // (user, password or token, is a token)
        let mut offered: Option<(String, String, bool)> = None;
        let mut oauth = false;
        if verb == "LOGIN" {
            if let (Some(user), Some(password)) = (
                args.first().and_then(Value::text),
                args.get(1).and_then(Value::text),
            ) {
                offered = Some((user, password, false));
            }
        } else {
            let mechanism = args
                .first()
                .and_then(Value::text)
                .unwrap_or_default()
                .to_ascii_uppercase();
            let payload = match args.get(1).and_then(Value::text) {
                Some(initial) => initial,
                None => {
                    self.io.write_all(b"+ \r\n")?;
                    String::from_utf8_lossy(&self.io.read_line()?)
                        .trim()
                        .to_owned()
                }
            };
            let bytes = decode(&payload).unwrap_or_default();
            match mechanism.as_str() {
                "PLAIN" if config.auth_plain => {
                    let mut parts = bytes.split(|b| *b == 0);
                    let _authzid = parts.next();
                    if let (Some(user), Some(password)) = (parts.next(), parts.next()) {
                        offered = Some((
                            String::from_utf8_lossy(user).into_owned(),
                            String::from_utf8_lossy(password).into_owned(),
                            false,
                        ));
                    }
                }
                "XOAUTH2" if config.oauth_token.is_some() => {
                    oauth = true;
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    let mut user = None;
                    let mut token = None;
                    for field in text.split('\u{1}') {
                        if let Some(u) = field.strip_prefix("user=") {
                            user = Some(u.to_owned());
                        } else if let Some(t) = field.strip_prefix("auth=Bearer ") {
                            token = Some(t.to_owned());
                        }
                    }
                    if let (Some(user), Some(token)) = (user, token) {
                        offered = Some((user, token, true));
                    }
                }
                _ => return Ok(Err(no("Unsupported authentication mechanism"))),
            }
        }
        let refusal = self.shared.state.lock().login_failure.clone();
        let accepted = match &offered {
            Some((user, secret, true)) => {
                user.eq_ignore_ascii_case(&config.email)
                    && Some(secret) == config.oauth_token.as_ref()
            }
            Some((user, secret, false)) => {
                user.eq_ignore_ascii_case(&config.email) && *secret == config.password
            }
            None => false,
        };
        if let Some(text) = refusal {
            return Ok(Err(no(&text)));
        }
        if !accepted {
            if oauth {
                // The error document, answered by the client with an empty
                // line, then the refusal.
                let document = base64::engine::general_purpose::STANDARD.encode(
                    r#"{"status":"400","schemes":"Bearer","scope":"https://mail.google.com/"}"#,
                );
                self.io.write_all(format!("+ {document}\r\n").as_bytes())?;
                self.io.read_line()?;
            }
            return Ok(Err(no(
                "[AUTHENTICATIONFAILED] Invalid credentials (Failure)",
            )));
        }
        self.authed = true;
        Ok(Ok(()))
    }

    // ----- IDLE ----------------------------------------------------------------

    fn idle(&mut self, tag: &str, out: &mut Vec<u8>) -> Result<Flow, Fail> {
        self.io.write_all(b"+ idling\r\n")?;
        let epoch = self.shared.idle_epoch.load(Ordering::SeqCst);
        self.shared.idling.fetch_add(1, Ordering::SeqCst);
        let result = (|| -> Result<Flow, Fail> {
            loop {
                if let Some(line) = self.io.poll_line(Duration::from_millis(20))? {
                    if String::from_utf8_lossy(&line)
                        .trim()
                        .eq_ignore_ascii_case("DONE")
                    {
                        return Ok(Flow::Continue);
                    }
                    return Ok(Flow::Close);
                }
                if self.shared.idle_epoch.load(Ordering::SeqCst) != epoch
                    || self.shared.stop.is_cancelled()
                {
                    return Ok(Flow::Close);
                }
                let mut pending = Vec::new();
                let alive = {
                    let shared = self.shared.clone();
                    let st = shared.state.lock();
                    self.sync(&st, &mut pending)
                };
                if !alive {
                    self.io
                        .write_all(b"* BYE [UNAVAILABLE] Mailbox changed\r\n")?;
                    return Ok(Flow::Close);
                }
                if !pending.is_empty() {
                    self.io.write_all(&pending)?;
                }
            }
        })();
        self.shared.idling.fetch_sub(1, Ordering::SeqCst);
        let flow = result?;
        if matches!(flow, Flow::Continue) {
            line(out, &format!("{tag} OK IDLE terminated (Success)"));
        }
        Ok(flow)
    }

    // ----- everything else -----------------------------------------------------

    fn dispatch(
        &mut self,
        st: &mut State,
        tag: &str,
        verb: &str,
        args: &[Value],
        out: &mut Vec<u8>,
    ) -> Result<String, Refused> {
        let config = self.shared.config.clone();
        match verb {
            "CAPABILITY" => {
                line(out, &format!("* CAPABILITY {}", self.capabilities()));
                return Ok("Thats all she wrote!".into());
            }
            "NOOP" | "CHECK" => return Ok("Success".into()),
            "ID" => {
                line(out, "* ID (\"name\" \"rumomail-mock\")");
                return Ok("Success".into());
            }
            _ => {}
        }
        if !self.authed {
            return Err(bad("Not authenticated"));
        }
        match verb {
            "ENABLE" => {
                let wants = args.iter().any(|a| a.is_atom("QRESYNC"));
                if wants && config.qresync {
                    self.qresync = true;
                    line(out, "* ENABLED QRESYNC");
                } else {
                    line(out, "* ENABLED");
                }
                Ok("Success".into())
            }
            "NAMESPACE" => {
                line(
                    out,
                    &format!("* NAMESPACE ((\"\" \"{}\")) NIL NIL", st.store.delimiter),
                );
                Ok("Success".into())
            }
            "LIST" | "LSUB" => {
                let pattern = args.get(1).and_then(Value::text).unwrap_or_default();
                let delimiter = st.store.delimiter;
                if pattern.is_empty() {
                    line(out, &format!("* {verb} (\\Noselect) \"{delimiter}\" \"\""));
                    return Ok("Success".into());
                }
                let pattern = utf7_decode(&pattern);
                for (name, mbox) in &st.store.boxes {
                    if !glob(&pattern, name, delimiter) || st.hidden.contains(name) {
                        continue;
                    }
                    let has_children = st
                        .store
                        .boxes
                        .keys()
                        .any(|other| other.starts_with(&format!("{name}{delimiter}")));
                    let mut attrs: Vec<&str> = Vec::new();
                    attrs.push(if has_children {
                        "\\HasChildren"
                    } else {
                        "\\HasNoChildren"
                    });
                    for attr in &mbox.attrs {
                        let special = !matches!(*attr, "\\Noselect" | "\\HasChildren");
                        if *attr == "\\HasChildren" || (special && !config.special_use) {
                            continue;
                        }
                        attrs.push(attr);
                    }
                    line(
                        out,
                        &format!(
                            "* {verb} ({}) \"{delimiter}\" {}",
                            attrs.join(" "),
                            quote(&utf7_encode(name))
                        ),
                    );
                }
                Ok("Success".into())
            }
            "STATUS" => {
                let name = mailbox_arg(args.first())?;
                let mbox = st
                    .store
                    .boxes
                    .get(&name)
                    .filter(|m| m.selectable())
                    .ok_or_else(|| no("[NONEXISTENT] Unknown Mailbox (Failure)"))?;
                let mut items = Vec::new();
                for item in args.get(1).and_then(Value::list).unwrap_or(&[]) {
                    let item = item.text().unwrap_or_default().to_ascii_uppercase();
                    let value = match item.as_str() {
                        "MESSAGES" => mbox.entries.len() as u64,
                        "RECENT" => 0,
                        "UIDNEXT" => u64::from(mbox.uid_next),
                        "UIDVALIDITY" => u64::from(mbox.uid_validity),
                        "HIGHESTMODSEQ" if config.condstore => mbox.highest_modseq,
                        "UNSEEN" => mbox
                            .entries
                            .values()
                            .filter(|s| {
                                st.store
                                    .msgs
                                    .get(&s.id)
                                    .is_some_and(|m| !m.flags.contains("\\Seen"))
                            })
                            .count() as u64,
                        _ => return Err(bad("Unknown STATUS item")),
                    };
                    items.push(format!("{item} {value}"));
                }
                line(
                    out,
                    &format!(
                        "* STATUS {} ({})",
                        quote(&utf7_encode(&name)),
                        items.join(" ")
                    ),
                );
                Ok("Success".into())
            }
            "SELECT" | "EXAMINE" => self.select(st, verb, args, out),
            "CREATE" => {
                let name = mailbox_arg(args.first())?;
                if st.store.create(name.trim_end_matches(st.store.delimiter)) {
                    Ok("Success".into())
                } else {
                    Err(no("[ALREADYEXISTS] Duplicate folder name (Failure)"))
                }
            }
            "DELETE" => {
                let name = mailbox_arg(args.first())?;
                if self.view.as_ref().is_some_and(|v| v.name == name) {
                    self.view = None;
                }
                if st.store.delete_box(&name) {
                    Ok("Success".into())
                } else {
                    Err(no("[NONEXISTENT] Unknown or protected folder (Failure)"))
                }
            }
            "RENAME" => {
                let from = mailbox_arg(args.first())?;
                let to = mailbox_arg(args.get(1))?;
                if st.store.rename_box(&from, &to) {
                    if let Some(view) = &mut self.view
                        && view.name == from
                    {
                        view.name = to;
                    }
                    self.settle(st);
                    Ok("Success".into())
                } else {
                    Err(no("Cannot rename that folder (Failure)"))
                }
            }
            "APPEND" => {
                let name = mailbox_arg(args.first())?;
                let Some(Value::Str(raw)) = args.last() else {
                    return Err(bad("APPEND needs a message literal"));
                };
                if args.len() < 2 {
                    return Err(bad("APPEND needs a message literal"));
                }
                let mut flags: Vec<String> = Vec::new();
                let mut date = now_secs();
                for arg in &args[1..args.len() - 1] {
                    match arg {
                        Value::List(list) => {
                            flags = list.iter().filter_map(Value::text).collect();
                        }
                        other => {
                            if let Some(parsed) = other.text().and_then(|t| parse_internal_date(&t))
                            {
                                date = parsed;
                            }
                        }
                    }
                }
                if !st.store.boxes.contains_key(&name) {
                    return Err(no("[TRYCREATE] Folder doesn't exist (Failure)"));
                }
                let uid_validity = st.store.boxes[&name].uid_validity;
                let (_, uid) = st
                    .store
                    .append(&name, raw.clone(), &flags, date)
                    .ok_or_else(|| no("Cannot append to that folder (Failure)"))?;
                Ok(if config.uidplus {
                    format!("[APPENDUID {uid_validity} {uid}] (Success)")
                } else {
                    "(Success)".into()
                })
            }
            "UNSELECT" => {
                self.view = None;
                Ok("Returned to authenticated state. (Success)".into())
            }
            "CLOSE" => {
                if let Some(view) = self.view.take() {
                    let doomed = deleted_uids(st.store.boxes.get(&view.name), None, &view.known);
                    for uid in doomed {
                        st.store.expunge(&view.name, uid);
                    }
                }
                Ok("Returned to authenticated state. (Success)".into())
            }
            "EXPUNGE" | "UID EXPUNGE" => {
                let view = self
                    .view
                    .as_ref()
                    .ok_or_else(|| bad("No folder selected"))?;
                let set = if verb == "UID EXPUNGE" {
                    if !config.uidplus {
                        return Err(bad("Unknown command"));
                    }
                    Some(parse_seqset(
                        &args.first().and_then(Value::text).unwrap_or_default(),
                    ))
                } else {
                    None
                };
                let name = view.name.clone();
                let doomed = deleted_uids(st.store.boxes.get(&name), set.as_deref(), &view.known);
                for uid in doomed {
                    st.store.expunge(&name, uid);
                }
                Ok("Success".into())
            }
            "UID FETCH" => self.fetch(st, args, out),
            "UID SEARCH" => self.search(st, tag, args, out),
            "UID STORE" => self.store(st, args, out),
            "UID COPY" | "UID MOVE" => {
                let moving = verb == "UID MOVE";
                if moving && !config.move_ext {
                    return Err(bad("Unknown command"));
                }
                let view = self
                    .view
                    .as_ref()
                    .ok_or_else(|| bad("No folder selected"))?;
                let set = parse_seqset(&args.first().and_then(Value::text).unwrap_or_default());
                let target = mailbox_arg(args.get(1))?;
                let Some(target_box) = st.store.boxes.get(&target).filter(|m| m.selectable())
                else {
                    return Err(no("[TRYCREATE] No folder with that name (Failure)"));
                };
                let target_validity = target_box.uid_validity;
                let name = view.name.clone();
                let max = view.known.last().copied().unwrap_or(0);
                let uids: Vec<u32> = view
                    .known
                    .iter()
                    .copied()
                    .filter(|uid| in_set(&set, *uid, max))
                    .collect();
                let mut from = Vec::new();
                let mut to = Vec::new();
                for uid in uids {
                    let new = if moving {
                        st.store.move_to(&name, uid, &target)
                    } else {
                        st.store.copy(&name, uid, &target)
                    };
                    if let Some(new) = new {
                        from.push(uid.to_string());
                        to.push(new.to_string());
                    } else if !moving {
                        return Err(no("Cannot copy into that folder (Failure)"));
                    }
                }
                let code = if config.uidplus && !from.is_empty() {
                    format!(
                        "[COPYUID {target_validity} {} {}] ",
                        from.join(","),
                        to.join(",")
                    )
                } else {
                    String::new()
                };
                if moving {
                    if !code.is_empty() {
                        line(out, &format!("* OK {code}"));
                    }
                    Ok("Success".into())
                } else {
                    Ok(format!("{code}(Success)"))
                }
            }
            _ => Err(bad("Unknown command")),
        }
    }

    fn select(
        &mut self,
        st: &mut State,
        verb: &str,
        args: &[Value],
        out: &mut Vec<u8>,
    ) -> Result<String, Refused> {
        let config = self.shared.config.clone();
        self.view = None;
        let name = mailbox_arg(args.first())?;
        let mbox = st
            .store
            .boxes
            .get(&name)
            .filter(|m| m.selectable())
            .ok_or_else(|| no("[NONEXISTENT] Unknown Mailbox (Failure)"))?;
        // `(QRESYNC (uidvalidity modseq [known-uids]))`
        let mut resync: Option<(u32, u64)> = None;
        if let Some(params) = args.get(1).and_then(Value::list) {
            let mut i = 0;
            while i < params.len() {
                if params[i].is_atom("QRESYNC") {
                    if !self.qresync {
                        return Err(bad("QRESYNC is not enabled"));
                    }
                    let inner = params
                        .get(i + 1)
                        .and_then(Value::list)
                        .ok_or_else(|| bad("QRESYNC needs parameters"))?;
                    let validity = inner.first().and_then(Value::number).unwrap_or(0) as u32;
                    let modseq = inner.get(1).and_then(Value::number).unwrap_or(0);
                    resync = Some((validity, modseq));
                    i += 1;
                } else if params[i].is_atom("CONDSTORE") && !config.condstore {
                    return Err(bad("CONDSTORE is not supported"));
                }
                i += 1;
            }
        }
        line(
            out,
            "* FLAGS (\\Answered \\Flagged \\Draft \\Deleted \\Seen)",
        );
        line(
            out,
            "* OK [PERMANENTFLAGS (\\Answered \\Flagged \\Draft \\Deleted \\Seen \\*)] Flags permitted.",
        );
        line(
            out,
            &format!("* OK [UIDVALIDITY {}] UIDs valid.", mbox.uid_validity),
        );
        line(out, &format!("* {} EXISTS", mbox.entries.len()));
        line(out, "* 0 RECENT");
        if !config.omit_uidnext {
            line(
                out,
                &format!("* OK [UIDNEXT {}] Predicted next UID.", mbox.uid_next),
            );
        }
        if config.condstore {
            line(
                out,
                &format!("* OK [HIGHESTMODSEQ {}]", mbox.highest_modseq),
            );
        }
        let known: Vec<u32> = mbox.entries.keys().copied().collect();
        if let Some((validity, modseq)) = resync
            && validity == mbox.uid_validity
        {
            let gone: Vec<u32> = mbox
                .expunged
                .iter()
                .filter(|(at, _)| *at > modseq)
                .map(|(_, uid)| *uid)
                .collect();
            for set in seqsets(&gone, 200) {
                line(out, &format!("* VANISHED (EARLIER) {set}"));
            }
            for (i, (uid, slot)) in mbox.entries.iter().enumerate() {
                if slot.modseq > modseq {
                    line(
                        out,
                        &format!(
                            "* {} FETCH (UID {uid} FLAGS ({}) MODSEQ ({}))",
                            i + 1,
                            flags_of(&st.store, slot),
                            slot.modseq
                        ),
                    );
                }
            }
        }
        self.view = Some(View {
            name: name.clone(),
            uid_validity: mbox.uid_validity,
            known,
            seen_modseq: mbox.highest_modseq,
        });
        Ok(if verb == "EXAMINE" {
            format!("[READ-ONLY] {name} selected. (Success)")
        } else {
            format!("[READ-WRITE] {name} selected. (Success)")
        })
    }

    fn fetch(
        &mut self,
        st: &mut State,
        args: &[Value],
        out: &mut Vec<u8>,
    ) -> Result<String, Refused> {
        let config = self.shared.config.clone();
        let view = self
            .view
            .as_ref()
            .ok_or_else(|| bad("No folder selected"))?;
        let set = parse_seqset(&args.first().and_then(Value::text).unwrap_or_default());
        if set.is_empty() {
            return Err(bad("Could not parse command"));
        }
        let items: Vec<String> = match args.get(1) {
            Some(Value::List(list)) => list.iter().filter_map(Value::text).collect(),
            Some(other) => other.text().into_iter().collect(),
            None => return Err(bad("FETCH needs items")),
        };
        let mut changed_since: Option<u64> = None;
        if let Some(modifiers) = args.get(2).and_then(Value::list) {
            let mut i = 0;
            while i < modifiers.len() {
                if modifiers[i].is_atom("CHANGEDSINCE") {
                    if !config.condstore {
                        return Err(bad("CONDSTORE is not supported"));
                    }
                    changed_since = modifiers.get(i + 1).and_then(Value::number);
                    i += 1;
                }
                i += 1;
            }
        }
        let name = view.name.clone();
        let mbox = st
            .store
            .boxes
            .get(&name)
            .ok_or_else(|| no("Folder is gone"))?;
        let max = view.known.last().copied().unwrap_or(0);
        let mut seen_now: Vec<u64> = Vec::new();
        for (i, uid) in view.known.iter().enumerate() {
            if !in_set(&set, *uid, max) {
                continue;
            }
            let Some(slot) = mbox.entries.get(uid) else {
                continue;
            };
            if changed_since.is_some_and(|n| slot.modseq <= n) {
                continue;
            }
            let Some(msg) = st.store.msgs.get(&slot.id) else {
                continue;
            };
            let mut parts: Vec<Vec<u8>> = vec![format!("UID {uid}").into_bytes()];
            let mut wants_modseq = changed_since.is_some();
            for item in &items {
                let upper = item.to_ascii_uppercase();
                match upper.as_str() {
                    "UID" => {}
                    "FLAGS" => {
                        parts.push(format!("FLAGS ({})", flags_of(&st.store, slot)).into_bytes());
                    }
                    "INTERNALDATE" => parts.push(
                        format!(
                            "INTERNALDATE \"{}\"",
                            format_internal_date(msg.internal_date)
                        )
                        .into_bytes(),
                    ),
                    "RFC822.SIZE" => {
                        parts.push(format!("RFC822.SIZE {}", msg.raw.len()).into_bytes());
                    }
                    "MODSEQ" if config.condstore => wants_modseq = true,
                    "X-GM-MSGID" if config.gmail => {
                        parts.push(format!("X-GM-MSGID {}", slot.id).into_bytes());
                    }
                    "X-GM-THRID" if config.gmail => {
                        parts.push(format!("X-GM-THRID {}", msg.thrid).into_bytes());
                    }
                    "X-GM-LABELS" if config.gmail => {
                        let labels: Vec<String> = st
                            .store
                            .gm_labels(msg, &name)
                            .iter()
                            .map(|l| quote(&utf7_encode(l)))
                            .collect();
                        parts.push(format!("X-GM-LABELS ({})", labels.join(" ")).into_bytes());
                    }
                    "BODYSTRUCTURE" => {
                        let mut part = b"BODYSTRUCTURE ".to_vec();
                        part.extend_from_slice(&body_structure(&msg.raw));
                        parts.push(part);
                    }
                    "RFC822" | "RFC822.HEADER" | "RFC822.TEXT" => {
                        let spec = match upper.as_str() {
                            "RFC822" => "",
                            "RFC822.HEADER" => "HEADER",
                            _ => "TEXT",
                        };
                        let data = section(&msg.raw, spec).unwrap_or_default();
                        let mut part = format!("{upper} {{{}}}\r\n", data.len()).into_bytes();
                        part.extend_from_slice(&data);
                        parts.push(part);
                        if upper != "RFC822.HEADER" {
                            seen_now.push(slot.id);
                        }
                    }
                    _ if upper.starts_with("BODY[") || upper.starts_with("BODY.PEEK[") => {
                        let peek = upper.starts_with("BODY.PEEK[");
                        let open = item.find('[').unwrap_or(0);
                        let close = item.rfind(']').ok_or_else(|| bad("Bad section"))?;
                        let spec = &item[open + 1..close];
                        // `<offset.length>`
                        let partial = item[close + 1..]
                            .strip_prefix('<')
                            .and_then(|p| p.strip_suffix('>'))
                            .and_then(|p| {
                                let (offset, length) = p.split_once('.')?;
                                Some((offset.parse::<usize>().ok()?, length.parse::<usize>().ok()?))
                            });
                        let mut part = format!("BODY[{spec}]").into_bytes();
                        match section(&msg.raw, spec) {
                            Some(data) => {
                                let data = match partial {
                                    Some((offset, length)) => {
                                        part.extend_from_slice(format!("<{offset}>").as_bytes());
                                        let start = offset.min(data.len());
                                        let end = start.saturating_add(length).min(data.len());
                                        data[start..end].to_vec()
                                    }
                                    None => data,
                                };
                                part.extend_from_slice(
                                    format!(" {{{}}}\r\n", data.len()).as_bytes(),
                                );
                                part.extend_from_slice(&data);
                            }
                            None => part.extend_from_slice(b" NIL"),
                        }
                        parts.push(part);
                        if !peek {
                            seen_now.push(slot.id);
                        }
                    }
                    _ => return Err(bad(&format!("Unknown FETCH item {upper}"))),
                }
            }
            if wants_modseq {
                parts.push(format!("MODSEQ ({})", slot.modseq).into_bytes());
            }
            out.extend_from_slice(format!("* {} FETCH (", i + 1).as_bytes());
            out.extend_from_slice(&parts.join(&b' '));
            out.extend_from_slice(b")\r\n");
        }
        // Reading without PEEK marks as read.
        for id in seen_now {
            st.store.change_flags(id, &["\\Seen".into()], &[]);
        }
        Ok("Success".into())
    }

    fn search(
        &mut self,
        st: &mut State,
        tag: &str,
        args: &[Value],
        out: &mut Vec<u8>,
    ) -> Result<String, Refused> {
        let config = self.shared.config.clone();
        let view = self
            .view
            .as_ref()
            .ok_or_else(|| bad("No folder selected"))?;
        let spec = search::parse(args).map_err(|e| {
            if e.starts_with('[') {
                no(&e)
            } else {
                bad(&format!("Could not parse command: {e}"))
            }
        })?;
        if spec.ret.is_some() && !config.esearch {
            return Err(bad("Could not parse command"));
        }
        fn uses_gmail(key: &search::Key) -> bool {
            match key {
                search::Key::GmRaw(_)
                | search::Key::GmThrid(_)
                | search::Key::GmMsgid(_)
                | search::Key::GmLabel(_) => true,
                search::Key::Or(a, b) => uses_gmail(a) || uses_gmail(b),
                search::Key::Not(k) => uses_gmail(k),
                search::Key::And(keys) => keys.iter().any(uses_gmail),
                _ => false,
            }
        }
        if !config.gmail && spec.keys.iter().any(uses_gmail) {
            return Err(bad("Unknown search key"));
        }
        let mbox = st
            .store
            .boxes
            .get(&view.name)
            .ok_or_else(|| no("Folder is gone"))?;
        let max_uid = view.known.last().copied().unwrap_or(0);
        let mut hits = Vec::new();
        for (i, uid) in view.known.iter().enumerate() {
            let Some(slot) = mbox.entries.get(uid) else {
                continue;
            };
            let Some(msg) = st.store.msgs.get(&slot.id) else {
                continue;
            };
            let candidate = Candidate {
                store: &st.store,
                id: slot.id,
                uid: *uid,
                seq: i as u32 + 1,
                max_uid,
                max_seq: view.known.len() as u32,
                slot,
                msg,
            };
            if spec.keys.iter().all(|k| search::matches(&candidate, k)) {
                hits.push(*uid);
            }
        }
        match &spec.ret {
            None => {
                let mut text = "* SEARCH".to_owned();
                for uid in &hits {
                    text.push_str(&format!(" {uid}"));
                }
                line(out, &text);
            }
            Some(options) => {
                let mut text = format!("* ESEARCH (TAG {}) UID", quote(tag));
                for option in options {
                    match option.as_str() {
                        "COUNT" => text.push_str(&format!(" COUNT {}", hits.len())),
                        "MIN" => {
                            if let Some(min) = hits.first() {
                                text.push_str(&format!(" MIN {min}"));
                            }
                        }
                        "MAX" => {
                            if let Some(max) = hits.last() {
                                text.push_str(&format!(" MAX {max}"));
                            }
                        }
                        "ALL" => {
                            if !hits.is_empty() {
                                text.push_str(&format!(
                                    " ALL {}",
                                    seqsets(&hits, usize::MAX).join(",")
                                ));
                            }
                        }
                        _ => return Err(bad("Unknown RETURN option")),
                    }
                }
                line(out, &text);
            }
        }
        Ok("SEARCH completed (Success)".into())
    }

    fn store(
        &mut self,
        st: &mut State,
        args: &[Value],
        out: &mut Vec<u8>,
    ) -> Result<String, Refused> {
        let config = self.shared.config.clone();
        let view = self
            .view
            .as_ref()
            .ok_or_else(|| bad("No folder selected"))?;
        let set = parse_seqset(&args.first().and_then(Value::text).unwrap_or_default());
        // An optional `(UNCHANGEDSINCE n)` comes before the item name.
        let mut rest = &args[1.min(args.len())..];
        let mut unchanged_since: Option<u64> = None;
        if let Some(Value::List(modifiers)) = rest.first() {
            if modifiers
                .first()
                .is_some_and(|m| m.is_atom("UNCHANGEDSINCE"))
            {
                unchanged_since = modifiers.get(1).and_then(Value::number);
            }
            rest = &rest[1..];
        }
        let item = rest
            .first()
            .and_then(Value::text)
            .ok_or_else(|| bad("STORE needs an item"))?
            .to_ascii_uppercase();
        let values: Vec<String> = match rest.get(1) {
            Some(Value::List(list)) => list.iter().filter_map(Value::text).collect(),
            Some(other) => other.text().into_iter().collect(),
            None => return Err(bad("STORE needs a value")),
        };
        let (item, silent) = match item.strip_suffix(".SILENT") {
            Some(base) => (base.to_owned(), true),
            None => (item, false),
        };
        let (mode, what) = match item.as_bytes().first() {
            Some(b'+') => ('+', &item[1..]),
            Some(b'-') => ('-', &item[1..]),
            _ => ('=', item.as_str()),
        };
        let labels = match what {
            "FLAGS" => false,
            "X-GM-LABELS" if config.gmail => true,
            _ => return Err(bad("Unknown STORE item")),
        };
        let name = view.name.clone();
        let max = view.known.last().copied().unwrap_or(0);
        let targets: Vec<(usize, u32)> = view
            .known
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, uid)| in_set(&set, *uid, max))
            .collect();
        let mut failed: Vec<u32> = Vec::new();
        let mut touched: Vec<(usize, u32)> = Vec::new();
        for (i, uid) in targets {
            let Some(slot) = st
                .store
                .boxes
                .get(&name)
                .and_then(|m| m.entries.get(&uid))
                .copied()
            else {
                continue;
            };
            if unchanged_since.is_some_and(|n| slot.modseq > n) {
                failed.push(uid);
                continue;
            }
            let Some(msg) = st.store.msgs.get(&slot.id) else {
                continue;
            };
            if labels {
                let wanted: Vec<String> = values.iter().map(|v| utf7_decode(v)).collect();
                let current = st.store.gm_labels(msg, "");
                let (add, remove): (Vec<String>, Vec<String>) = match mode {
                    '+' => (wanted, Vec::new()),
                    '-' => (Vec::new(), wanted),
                    _ => (
                        wanted.clone(),
                        current
                            .into_iter()
                            .filter(|l| !wanted.contains(l))
                            .collect(),
                    ),
                };
                // `\Starred` is the \Flagged flag seen as a label.
                let star =
                    |list: &[String]| list.iter().any(|l| l.eq_ignore_ascii_case("\\Starred"));
                let plain = |list: Vec<String>| -> Vec<String> {
                    list.into_iter()
                        .filter(|l| !l.eq_ignore_ascii_case("\\Starred"))
                        .collect()
                };
                if star(&add) {
                    st.store.change_flags(slot.id, &["\\Flagged".into()], &[]);
                }
                if star(&remove) {
                    st.store.change_flags(slot.id, &[], &["\\Flagged".into()]);
                }
                st.store.change_labels(slot.id, &plain(add), &plain(remove));
            } else {
                let is_deleted = |f: &String| f.eq_ignore_ascii_case("\\Deleted");
                let wants_deleted = values.iter().any(is_deleted);
                let others: Vec<String> =
                    values.iter().filter(|f| !is_deleted(f)).cloned().collect();
                match mode {
                    '+' => {
                        st.store.change_flags(slot.id, &others, &[]);
                        if wants_deleted {
                            st.store.set_deleted(&name, uid, true);
                        }
                    }
                    '-' => {
                        st.store.change_flags(slot.id, &[], &others);
                        if wants_deleted {
                            st.store.set_deleted(&name, uid, false);
                        }
                    }
                    _ => {
                        let current: Vec<String> = msg.flags.iter().cloned().collect();
                        let remove: Vec<String> = current
                            .into_iter()
                            .filter(|f| !others.iter().any(|o| o.eq_ignore_ascii_case(f)))
                            .collect();
                        st.store.change_flags(slot.id, &others, &remove);
                        st.store.set_deleted(&name, uid, wants_deleted);
                    }
                }
            }
            touched.push((i, uid));
        }
        if !silent {
            for (i, uid) in touched {
                let Some(mbox) = st.store.boxes.get(&name) else {
                    continue;
                };
                // A label change can take the message out of this view.
                let Some(slot) = mbox.entries.get(&uid) else {
                    continue;
                };
                let mut text = format!(
                    "* {} FETCH (UID {uid} FLAGS ({})",
                    i + 1,
                    flags_of(&st.store, slot)
                );
                if labels && let Some(msg) = st.store.msgs.get(&slot.id) {
                    let listed: Vec<String> = st
                        .store
                        .gm_labels(msg, &name)
                        .iter()
                        .map(|l| quote(&utf7_encode(l)))
                        .collect();
                    text.push_str(&format!(" X-GM-LABELS ({})", listed.join(" ")));
                }
                if config.condstore {
                    text.push_str(&format!(" MODSEQ ({})", slot.modseq));
                }
                text.push(')');
                line(out, &text);
            }
        }
        self.settle(st);
        Ok(if failed.is_empty() {
            "Success".into()
        } else {
            format!(
                "[MODIFIED {}] Conditional STORE failed",
                seqsets(&failed, usize::MAX).join(",")
            )
        })
    }
}

/// UIDs flagged `\Deleted` among `known` (and in `set`, when given).
fn deleted_uids(mbox: Option<&Mbox>, set: Option<&[(u32, u32)]>, known: &[u32]) -> Vec<u32> {
    let Some(mbox) = mbox else {
        return Vec::new();
    };
    let max = known.last().copied().unwrap_or(0);
    known
        .iter()
        .copied()
        .filter(|uid| mbox.entries.get(uid).is_some_and(|s| s.deleted))
        .filter(|uid| set.is_none_or(|set| in_set(set, *uid, max)))
        .collect()
}

/// `LIST` wildcards: `*` matches anything, `%` anything but the delimiter.
fn glob(pattern: &str, name: &str, delimiter: char) -> bool {
    fn go(p: &[char], n: &[char], delimiter: char) -> bool {
        match p.first() {
            None => n.is_empty(),
            Some('*') => (0..=n.len()).any(|i| go(&p[1..], &n[i..], delimiter)),
            Some('%') => (0..=n.len())
                .take_while(|i| *i == 0 || n[*i - 1] != delimiter)
                .any(|i| go(&p[1..], &n[i..], delimiter)),
            Some(c) => {
                n.first().is_some_and(|x| x.eq_ignore_ascii_case(c))
                    && go(&p[1..], &n[1..], delimiter)
            }
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    go(&p, &n, delimiter)
}

/// The plaintext phase of a STARTTLS port: nothing but `CAPABILITY`,
/// `NOOP`, `LOGOUT` and `STARTTLS` is accepted. Returns the stream when
/// the client asked for TLS.
pub(crate) fn plaintext_phase(shared: &Arc<Shared>, mut io: LineIo) -> Option<LineIo> {
    let greeting = shared.state.lock().greeting.clone();
    match greeting {
        Some(bytes) => {
            let _ = io.write_all(&bytes);
            if !bytes.starts_with(b"* OK") {
                io.shutdown();
                return None;
            }
        }
        None => io.write_all(b"* OK Mock IMAP ready\r\n").ok()?,
    }
    loop {
        let unit = match io.read_unit(true) {
            Ok(unit) => unit,
            Err(_) => {
                io.shutdown();
                return None;
            }
        };
        let text = String::from_utf8_lossy(&unit).into_owned();
        let mut words = text.split_whitespace();
        let tag = words.next().unwrap_or("*").to_owned();
        let verb = words.next().unwrap_or("").to_ascii_uppercase();
        let offers = shared.config.starttls;
        let reply = match verb.as_str() {
            "CAPABILITY" => format!(
                "* CAPABILITY IMAP4rev1 LOGINDISABLED{}\r\n{tag} OK done\r\n",
                if offers { " STARTTLS" } else { "" }
            ),
            "NOOP" => format!("{tag} OK done\r\n"),
            "LOGOUT" => {
                let _ = io.write_all(format!("* BYE bye\r\n{tag} OK done\r\n").as_bytes());
                io.shutdown();
                return None;
            }
            "STARTTLS" if offers => {
                shared.state.lock().log.push("STARTTLS".into());
                io.write_all(format!("{tag} OK Begin TLS negotiation now\r\n").as_bytes())
                    .ok()?;
                return Some(io);
            }
            "LOGIN" | "AUTHENTICATE" => {
                // A client must never get here: credentials in the clear.
                shared.state.lock().plaintext_auth_attempts += 1;
                format!("{tag} NO [PRIVACYREQUIRED] TLS is required\r\n")
            }
            _ => format!("{tag} BAD Unknown command\r\n"),
        };
        if io.write_all(reply.as_bytes()).is_err() {
            io.shutdown();
            return None;
        }
    }
}

/// Used by the SMTP side to file a sent copy the way Gmail does.
pub(crate) fn file_sent_copy(store: &mut Store, raw: Vec<u8>, to_self: bool) {
    if store.gmail {
        let mut labels = vec!["\\Sent"];
        if to_self {
            labels.push("\\Inbox");
        }
        let id = store.insert_gmail(raw, &labels, &["\\Seen"], now_secs());
        store.set_place(id, Place::All);
    } else if to_self {
        store.append("INBOX", raw, &[], now_secs());
    }
}

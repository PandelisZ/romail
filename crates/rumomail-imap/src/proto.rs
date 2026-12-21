//! IMAP4rev1 wire format, shared by the client ([`crate::conn`]) and the
//! mock server (`crate::mock`): the value tokenizer (atoms, quoted strings,
//! literals, lists, NIL), response classification, `FETCH` items including
//! `BODYSTRUCTURE` and the Gmail items, sequence sets, modified UTF-7
//! mailbox names, `INTERNALDATE`, and the command encoder.
//!
//! References: RFC 3501 (formal syntax, section 9), RFC 7162
//! (CONDSTORE/QRESYNC: `MODSEQ`, `VANISHED`), RFC 4315 (UIDPLUS codes),
//! RFC 4731 (`ESEARCH`), RFC 6154 (SPECIAL-USE), RFC 7888 (`LITERAL+`),
//! Gmail's "IMAP extensions" page (`X-GM-MSGID`, `X-GM-THRID`,
//! `X-GM-LABELS`, `X-GM-RAW`).

use rumomail_core::{Error, Result};

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// One parsed IMAP data item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Nil,
    /// An atom (also flags such as `\Seen`, numbers, and bracketed fetch
    /// item names such as `BODY[HEADER.FIELDS (A B)]<0>`).
    Atom(String),
    /// A quoted string or a literal.
    Str(Vec<u8>),
    List(Vec<Value>),
}

impl Value {
    /// The text of an atom or (UTF-8, lossy) string; `None` for NIL/lists.
    pub fn text(&self) -> Option<String> {
        match self {
            Value::Atom(a) => Some(a.clone()),
            Value::Str(s) => Some(String::from_utf8_lossy(s).into_owned()),
            _ => None,
        }
    }
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Atom(a) => Some(a.as_bytes()),
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn number(&self) -> Option<u64> {
        match self {
            Value::Atom(a) => a.parse().ok(),
            Value::Str(s) => std::str::from_utf8(s).ok()?.parse().ok(),
            _ => None,
        }
    }
    pub fn list(&self) -> Option<&[Value]> {
        match self {
            Value::List(l) => Some(l),
            _ => None,
        }
    }
    pub fn is_atom(&self, name: &str) -> bool {
        matches!(self, Value::Atom(a) if a.eq_ignore_ascii_case(name))
    }
}

fn bad(what: &str) -> Error {
    Error::Invalid(format!("malformed IMAP data: {what}"))
}

/// Tokenizer over one complete response/command unit (a line with its
/// literals already read into the buffer).
pub struct Parser<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Parser { buf, pos: 0 }
    }

    pub fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos.min(self.buf.len())..]
    }

    fn peek(&self) -> Option<u8> {
        self.buf.get(self.pos).copied()
    }

    pub fn skip_spaces(&mut self) {
        while self.peek() == Some(b' ') {
            self.pos += 1;
        }
    }

    pub fn at_end(&mut self) -> bool {
        self.skip_spaces();
        matches!(self.peek(), None | Some(b'\r') | Some(b'\n'))
    }

    /// The next value, or `None` at the end of the unit.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Value>> {
        if self.at_end() {
            return Ok(None);
        }
        self.value(0).map(Some)
    }

    /// Every remaining value.
    pub fn all(&mut self) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        while let Some(v) = self.next()? {
            out.push(v);
        }
        Ok(out)
    }

    fn value(&mut self, depth: usize) -> Result<Value> {
        if depth > 64 {
            return Err(bad("nesting too deep"));
        }
        match self.peek() {
            None => Err(bad("unexpected end")),
            Some(b'(') => {
                self.pos += 1;
                let mut items = Vec::new();
                loop {
                    self.skip_spaces();
                    match self.peek() {
                        Some(b')') => {
                            self.pos += 1;
                            return Ok(Value::List(items));
                        }
                        None | Some(b'\r') | Some(b'\n') => return Err(bad("unclosed list")),
                        _ => items.push(self.value(depth + 1)?),
                    }
                }
            }
            Some(b'"') => {
                self.pos += 1;
                let mut out = Vec::new();
                loop {
                    match self.peek() {
                        None => return Err(bad("unclosed string")),
                        Some(b'"') => {
                            self.pos += 1;
                            return Ok(Value::Str(out));
                        }
                        Some(b'\\') => {
                            let c = *self.buf.get(self.pos + 1).ok_or_else(|| bad("escape"))?;
                            out.push(c);
                            self.pos += 2;
                        }
                        Some(c) => {
                            out.push(c);
                            self.pos += 1;
                        }
                    }
                }
            }
            Some(b'{') | Some(b'~') if self.literal_len().is_some() => {
                let (len, header) = self.literal_len().ok_or_else(|| bad("literal"))?;
                let start = self.pos + header;
                let end = start
                    .checked_add(len)
                    .filter(|e| *e <= self.buf.len())
                    .ok_or_else(|| bad("short literal"))?;
                self.pos = end;
                Ok(Value::Str(self.buf[start..end].to_vec()))
            }
            Some(_) => {
                let start = self.pos;
                while let Some(c) = self.peek() {
                    match c {
                        b' ' | b'(' | b')' | b'\r' | b'\n' => break,
                        b'[' => {
                            // A bracketed section spec: taken whole,
                            // spaces and parentheses included.
                            match self.buf[self.pos..].iter().position(|b| *b == b']') {
                                Some(close) => self.pos += close + 1,
                                None => return Err(bad("unclosed section")),
                            }
                        }
                        _ => self.pos += 1,
                    }
                }
                if self.pos == start {
                    return Err(bad("empty atom"));
                }
                let text = String::from_utf8_lossy(&self.buf[start..self.pos]).into_owned();
                if text.eq_ignore_ascii_case("NIL") {
                    Ok(Value::Nil)
                } else {
                    Ok(Value::Atom(text))
                }
            }
        }
    }

    /// `{n}CRLF`, `{n+}CRLF`, `{n-}CRLF` (optionally `~` first) at the
    /// cursor: (n, header length).
    fn literal_len(&self) -> Option<(usize, usize)> {
        let rest = &self.buf[self.pos..];
        let skip = usize::from(rest.first() == Some(&b'~'));
        if rest.get(skip) != Some(&b'{') {
            return None;
        }
        let close = rest.iter().position(|b| *b == b'}')?;
        let digits = std::str::from_utf8(&rest[skip + 1..close]).ok()?;
        let digits = digits.trim_end_matches(['+', '-']);
        let len: usize = digits.parse().ok()?;
        if rest.get(close + 1) != Some(&b'\r') || rest.get(close + 2) != Some(&b'\n') {
            return None;
        }
        Some((len, close + 3))
    }
}

/// If `line` (ending in CRLF) announces a literal, its length and whether
/// it is non-synchronising (`{n+}` / `{n-}`).
pub fn trailing_literal(line: &[u8]) -> Option<(usize, bool)> {
    let line = line.strip_suffix(b"\r\n").or(line.strip_suffix(b"\n"))?;
    let line = line.strip_suffix(b"}")?;
    let open = line.iter().rposition(|b| *b == b'{')?;
    let inner = std::str::from_utf8(&line[open + 1..]).ok()?;
    let non_sync = inner.ends_with(['+', '-']);
    let digits = inner.trim_end_matches(['+', '-']);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((digits.parse().ok()?, non_sync))
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    No,
    Bad,
    Bye,
    Preauth,
}

/// A status line: `OK [CODE args] text`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusLine {
    pub status: Status,
    /// The response code without brackets, e.g. `UIDVALIDITY 3`.
    pub code: Option<String>,
    pub text: String,
}

impl StatusLine {
    /// Upper-cased name of the response code.
    pub fn code_name(&self) -> Option<String> {
        self.code
            .as_deref()
            .map(|c| c.split(' ').next().unwrap_or("").to_ascii_uppercase())
    }
    pub fn code_args(&self) -> Option<&str> {
        self.code
            .as_deref()
            .map(|c| c.split_once(' ').map_or("", |(_, rest)| rest))
    }
    pub fn code_number(&self, name: &str) -> Option<u64> {
        (self.code_name().as_deref() == Some(name))
            .then(|| self.code_args()?.split(' ').next()?.parse().ok())
            .flatten()
    }
    /// Code and text as the server wrote them (for error classification).
    pub fn full_text(&self) -> String {
        match &self.code {
            Some(code) => format!("[{code}] {}", self.text),
            None => self.text.clone(),
        }
    }
}

fn status_line(status: Status, rest: &[u8]) -> StatusLine {
    let rest = String::from_utf8_lossy(rest);
    let rest = rest.trim_end_matches(['\r', '\n']).trim_start();
    if let Some(inner) = rest.strip_prefix('[')
        && let Some(close) = inner.find(']')
    {
        return StatusLine {
            status,
            code: Some(inner[..close].to_owned()),
            text: inner[close + 1..].trim().to_owned(),
        };
    }
    StatusLine {
        status,
        code: None,
        text: rest.to_owned(),
    }
}

fn status_word(word: &str) -> Option<Status> {
    Some(match word.to_ascii_uppercase().as_str() {
        "OK" => Status::Ok,
        "NO" => Status::No,
        "BAD" => Status::Bad,
        "BYE" => Status::Bye,
        "PREAUTH" => Status::Preauth,
        _ => return None,
    })
}

/// The data items of one `FETCH` response.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchItems {
    pub uid: Option<u32>,
    pub flags: Option<Vec<String>>,
    pub modseq: Option<u64>,
    /// Seconds since the epoch.
    pub internal_date: Option<i64>,
    pub size: Option<u64>,
    pub gm_msgid: Option<u64>,
    pub gm_thrid: Option<u64>,
    pub gm_labels: Option<Vec<String>>,
    pub body_structure: Option<BodyPart>,
    /// `BODY[<section>]<origin>` data: (section text upper-cased, bytes).
    pub sections: Vec<(String, Vec<u8>)>,
}

impl FetchItems {
    pub fn section(&self, name: &str) -> Option<&[u8]> {
        self.sections
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, data)| data.as_slice())
    }
    /// The first section whose name starts with `prefix` (header field
    /// lists come back with the server's own spelling of the list).
    pub fn section_starting(&self, prefix: &str) -> Option<&[u8]> {
        self.sections
            .iter()
            .find(|(n, _)| {
                n.len() >= prefix.len() && n[..prefix.len()].eq_ignore_ascii_case(prefix)
            })
            .map(|(_, data)| data.as_slice())
    }
    pub fn has_flag(&self, flag: &str) -> bool {
        self.flags
            .as_ref()
            .is_some_and(|f| f.iter().any(|x| x.eq_ignore_ascii_case(flag)))
    }
}

/// An untagged response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Untagged {
    Status(StatusLine),
    Capability(Vec<String>),
    Exists(u32),
    Recent(u32),
    Expunge(u32),
    Fetch {
        seq: u32,
        items: Box<FetchItems>,
    },
    Search(Vec<u32>),
    Esearch {
        count: Option<u32>,
        all: Option<Vec<(u32, u32)>>,
    },
    List {
        attrs: Vec<String>,
        delimiter: Option<char>,
        /// Decoded from modified UTF-7.
        name: String,
    },
    MailboxStatus {
        name: String,
        items: Vec<(String, u64)>,
    },
    Vanished {
        earlier: bool,
        uids: Vec<(u32, u32)>,
    },
    Enabled(Vec<String>),
    Other(String),
}

/// One unit read from the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerLine {
    Untagged(Untagged),
    Tagged { tag: String, status: StatusLine },
    Continuation(String),
}

/// Classify and parse one complete unit from the server.
pub fn parse_server_line(unit: &[u8]) -> Result<ServerLine> {
    if unit.starts_with(b"+") {
        let text = String::from_utf8_lossy(&unit[1..]).trim().to_owned();
        return Ok(ServerLine::Continuation(text));
    }
    if let Some(rest) = unit.strip_prefix(b"* ") {
        return Ok(ServerLine::Untagged(parse_untagged(rest)?));
    }
    let space = unit
        .iter()
        .position(|b| *b == b' ')
        .ok_or_else(|| bad("no tag"))?;
    let tag = String::from_utf8_lossy(&unit[..space]).into_owned();
    let rest = &unit[space + 1..];
    let word_end = rest
        .iter()
        .position(|b| matches!(b, b' ' | b'\r' | b'\n'))
        .unwrap_or(rest.len());
    let word = String::from_utf8_lossy(&rest[..word_end]);
    let status = status_word(&word).ok_or_else(|| bad("tagged status"))?;
    Ok(ServerLine::Tagged {
        tag,
        status: status_line(status, &rest[word_end..]),
    })
}

fn strings(values: &[Value]) -> Vec<String> {
    values.iter().filter_map(Value::text).collect()
}

fn parse_untagged(rest: &[u8]) -> Result<Untagged> {
    let word_end = rest
        .iter()
        .position(|b| matches!(b, b' ' | b'\r' | b'\n'))
        .unwrap_or(rest.len());
    let word = String::from_utf8_lossy(&rest[..word_end]).to_ascii_uppercase();
    let tail = &rest[word_end..];
    if let Some(status) = status_word(&word) {
        return Ok(Untagged::Status(status_line(status, tail)));
    }
    let other = || Untagged::Other(String::from_utf8_lossy(rest).trim_end().to_owned());
    if let Ok(number) = word.parse::<u32>() {
        let mut p = Parser::new(tail);
        let kind = p.next()?.and_then(|v| v.text()).unwrap_or_default();
        return Ok(match kind.to_ascii_uppercase().as_str() {
            "EXISTS" => Untagged::Exists(number),
            "RECENT" => Untagged::Recent(number),
            "EXPUNGE" => Untagged::Expunge(number),
            "FETCH" => {
                let list = p.next()?.ok_or_else(|| bad("FETCH without items"))?;
                Untagged::Fetch {
                    seq: number,
                    items: Box::new(parse_fetch_items(
                        list.list().ok_or_else(|| bad("FETCH items"))?,
                    )?),
                }
            }
            _ => other(),
        });
    }
    let mut p = Parser::new(tail);
    Ok(match word.as_str() {
        "CAPABILITY" => Untagged::Capability(
            strings(&p.all()?)
                .into_iter()
                .map(|c| c.to_ascii_uppercase())
                .collect(),
        ),
        "ENABLED" => Untagged::Enabled(
            strings(&p.all()?)
                .into_iter()
                .map(|c| c.to_ascii_uppercase())
                .collect(),
        ),
        "SEARCH" => {
            let mut uids = Vec::new();
            for v in p.all()? {
                match v {
                    // `(MODSEQ n)` trailer of a CONDSTORE search.
                    Value::List(_) => {}
                    v => {
                        if let Some(n) = v.number() {
                            uids.push(n as u32);
                        }
                    }
                }
            }
            Untagged::Search(uids)
        }
        "ESEARCH" => {
            let values = p.all()?;
            let mut count = None;
            let mut all = None;
            let mut i = 0;
            while i < values.len() {
                if values[i].is_atom("COUNT") {
                    count = values.get(i + 1).and_then(Value::number).map(|n| n as u32);
                    i += 1;
                } else if values[i].is_atom("ALL") {
                    all = values
                        .get(i + 1)
                        .and_then(Value::text)
                        .map(|s| parse_seqset(&s));
                    i += 1;
                }
                i += 1;
            }
            Untagged::Esearch { count, all }
        }
        "LIST" | "XLIST" => {
            let attrs = p.next()?.ok_or_else(|| bad("LIST attributes"))?;
            let delimiter = p.next()?.ok_or_else(|| bad("LIST delimiter"))?;
            let name = p.next()?.ok_or_else(|| bad("LIST name"))?;
            Untagged::List {
                attrs: strings(attrs.list().unwrap_or(&[]))
                    .into_iter()
                    .map(|a| a.to_ascii_lowercase())
                    .collect(),
                delimiter: delimiter.text().and_then(|d| d.chars().next()),
                name: utf7_decode(&name.text().unwrap_or_default()),
            }
        }
        "STATUS" => {
            let name = p.next()?.ok_or_else(|| bad("STATUS name"))?;
            let list = p.next()?.ok_or_else(|| bad("STATUS items"))?;
            let list = list.list().unwrap_or(&[]).to_vec();
            let mut items = Vec::new();
            for pair in list.chunks(2) {
                if let [key, value] = pair
                    && let (Some(key), Some(value)) = (key.text(), value.number())
                {
                    items.push((key.to_ascii_uppercase(), value));
                }
            }
            Untagged::MailboxStatus {
                name: utf7_decode(&name.text().unwrap_or_default()),
                items,
            }
        }
        "VANISHED" => {
            let values = p.all()?;
            let earlier = values
                .first()
                .and_then(Value::list)
                .is_some_and(|l| l.iter().any(|v| v.is_atom("EARLIER")));
            let set = values
                .iter()
                .rev()
                .find_map(|v| match v {
                    Value::Atom(a) => Some(a.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            Untagged::Vanished {
                earlier,
                uids: parse_seqset(&set),
            }
        }
        _ => other(),
    })
}

/// Parse the `(name value name value …)` list of a FETCH response.
pub fn parse_fetch_items(list: &[Value]) -> Result<FetchItems> {
    let mut items = FetchItems::default();
    let mut i = 0;
    while i + 1 < list.len() {
        let name = list[i].text().unwrap_or_default();
        let upper = name.to_ascii_uppercase();
        let value = &list[i + 1];
        i += 2;
        match upper.as_str() {
            "UID" => items.uid = value.number().map(|n| n as u32),
            "FLAGS" => items.flags = Some(strings(value.list().unwrap_or(&[]))),
            "MODSEQ" => {
                items.modseq = value
                    .list()
                    .and_then(|l| l.first())
                    .and_then(Value::number)
                    .or_else(|| value.number());
            }
            "INTERNALDATE" => {
                items.internal_date = value.text().and_then(|t| parse_internal_date(&t));
            }
            "RFC822.SIZE" => items.size = value.number(),
            "X-GM-MSGID" => items.gm_msgid = value.number(),
            "X-GM-THRID" => items.gm_thrid = value.number(),
            "X-GM-LABELS" => {
                items.gm_labels = Some(
                    strings(value.list().unwrap_or(&[]))
                        .into_iter()
                        .map(|l| utf7_decode(&l))
                        .collect(),
                );
            }
            "BODYSTRUCTURE" => {
                if let Some(list) = value.list() {
                    items.body_structure = Some(parse_body_structure(list, "", 0)?);
                }
            }
            _ if upper.starts_with("BODY[") => {
                let close = upper.find(']').unwrap_or(upper.len());
                let section = upper[5..close].to_owned();
                if let Some(bytes) = value.bytes() {
                    items.sections.push((section, bytes.to_vec()));
                } else {
                    // NIL: the section does not exist.
                    items.sections.push((section, Vec::new()));
                }
            }
            _ => {}
        }
    }
    Ok(items)
}

// ---------------------------------------------------------------------------
// BODYSTRUCTURE
// ---------------------------------------------------------------------------

/// One node of a message's MIME tree as `BODYSTRUCTURE` describes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BodyPart {
    /// IMAP section number (`"1"`, `"2.1"`); empty for a multipart root.
    pub section: String,
    /// Lower-case `type/subtype`.
    pub mime: String,
    /// Content-Type parameters, names lower-cased.
    pub params: Vec<(String, String)>,
    pub content_id: Option<String>,
    /// Lower-case transfer encoding (`base64`, `quoted-printable`, `7bit`…).
    pub encoding: String,
    /// Size of the encoded body in bytes.
    pub size: u64,
    /// Lower-case disposition type.
    pub disposition: Option<String>,
    pub disposition_params: Vec<(String, String)>,
    /// Non-empty for multiparts.
    pub children: Vec<BodyPart>,
}

impl BodyPart {
    pub fn is_multipart(&self) -> bool {
        self.mime.starts_with("multipart/")
    }
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    pub fn filename(&self) -> Option<&str> {
        self.disposition_params
            .iter()
            .find(|(k, _)| k == "filename")
            .or_else(|| self.params.iter().find(|(k, _)| k == "name"))
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.trim().is_empty())
    }
    /// Every leaf, depth first.
    pub fn leaves(&self) -> Vec<&BodyPart> {
        let mut out = Vec::new();
        fn walk<'a>(part: &'a BodyPart, out: &mut Vec<&'a BodyPart>) {
            if part.is_multipart() {
                for child in &part.children {
                    walk(child, out);
                }
            } else {
                out.push(part);
            }
        }
        walk(self, &mut out);
        out
    }
    pub fn find(&self, section: &str) -> Option<&BodyPart> {
        self.leaves().into_iter().find(|p| p.section == section)
    }
}

fn pairs(value: Option<&Value>) -> Vec<(String, String)> {
    let Some(list) = value.and_then(Value::list) else {
        return Vec::new();
    };
    list.chunks(2)
        .filter_map(|pair| match pair {
            [k, v] => Some((k.text()?.to_ascii_lowercase(), v.text()?)),
            _ => None,
        })
        .collect()
}

fn disposition(value: Option<&Value>) -> (Option<String>, Vec<(String, String)>) {
    let Some(list) = value.and_then(Value::list) else {
        return (None, Vec::new());
    };
    (
        list.first()
            .and_then(Value::text)
            .map(|t| t.to_ascii_lowercase()),
        pairs(list.get(1)),
    )
}

/// Parse a `BODYSTRUCTURE` value. `prefix` is the section of the enclosing
/// multipart (empty at the root).
pub fn parse_body_structure(list: &[Value], prefix: &str, depth: usize) -> Result<BodyPart> {
    if depth > 32 {
        return Err(bad("BODYSTRUCTURE too deep"));
    }
    let child_section = |index: usize| {
        if prefix.is_empty() {
            index.to_string()
        } else {
            format!("{prefix}.{index}")
        }
    };
    if matches!(list.first(), Some(Value::List(_))) {
        let mut children = Vec::new();
        let mut i = 0;
        while let Some(Value::List(child)) = list.get(i) {
            children.push(parse_body_structure(
                child,
                &child_section(i + 1),
                depth + 1,
            )?);
            i += 1;
        }
        // A multipart child that is itself a multipart numbers its own
        // children below its section, which `child_section` already did.
        let subtype = list
            .get(i)
            .and_then(Value::text)
            .unwrap_or_else(|| "mixed".into())
            .to_ascii_lowercase();
        let (disp, disp_params) = disposition(list.get(i + 2));
        return Ok(BodyPart {
            section: prefix.to_owned(),
            mime: format!("multipart/{subtype}"),
            params: pairs(list.get(i + 1)),
            disposition: disp,
            disposition_params: disp_params,
            children,
            ..Default::default()
        });
    }
    let text = |i: usize| list.get(i).and_then(Value::text);
    let kind = text(0).unwrap_or_else(|| "application".into());
    let subtype = text(1).unwrap_or_else(|| "octet-stream".into());
    let mime = format!("{kind}/{subtype}").to_ascii_lowercase();
    // Extension data starts after the basic fields: +1 (lines) for text,
    // +3 (envelope, body, lines) for message/rfc822.
    let mut ext = 7;
    if mime.starts_with("text/") {
        ext += 1;
    } else if mime == "message/rfc822" && matches!(list.get(7), Some(Value::List(_))) {
        ext += 3;
    }
    let (disp, disp_params) = disposition(list.get(ext + 1));
    Ok(BodyPart {
        // A message that is a single part: that part is section 1.
        section: if prefix.is_empty() {
            "1".to_owned()
        } else {
            prefix.to_owned()
        },
        mime,
        params: pairs(list.get(2)),
        content_id: text(3).map(|id| {
            id.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        }),
        encoding: text(5)
            .unwrap_or_else(|| "7bit".into())
            .to_ascii_lowercase(),
        size: list.get(6).and_then(Value::number).unwrap_or(0),
        disposition: disp,
        disposition_params: disp_params,
        children: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// Sequence sets
// ---------------------------------------------------------------------------

/// `1:3,7,9:*` -> ranges (`*` = `u32::MAX`).
pub fn parse_seqset(text: &str) -> Vec<(u32, u32)> {
    let number = |s: &str| {
        if s == "*" {
            Some(u32::MAX)
        } else {
            s.parse::<u32>().ok()
        }
    };
    text.split(',')
        .filter_map(|part| {
            let (a, b) = match part.split_once(':') {
                Some((a, b)) => (number(a.trim())?, number(b.trim())?),
                None => {
                    let n = number(part.trim())?;
                    (n, n)
                }
            };
            Some((a.min(b), a.max(b)))
        })
        .collect()
}

/// Numbers of the ranges, for sets known to be small.
pub fn expand_ranges(ranges: &[(u32, u32)]) -> Vec<u32> {
    let mut out = Vec::new();
    for (a, b) in ranges {
        for n in *a..=*b {
            out.push(n);
            if n == u32::MAX || out.len() > 5_000_000 {
                break;
            }
        }
    }
    out
}

pub fn ranges_contain(ranges: &[(u32, u32)], n: u32) -> bool {
    ranges.iter().any(|(a, b)| *a <= n && n <= *b)
}

/// Compress numbers into sequence-set texts of at most `max_ranges`
/// ranges each (servers limit the command line length).
pub fn seqsets(numbers: &[u32], max_ranges: usize) -> Vec<String> {
    let mut sorted = numbers.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for n in sorted {
        match ranges.last_mut() {
            Some((_, end)) if *end + 1 == n => *end = n,
            _ => ranges.push((n, n)),
        }
    }
    ranges
        .chunks(max_ranges.max(1))
        .map(|chunk| {
            chunk
                .iter()
                .map(|(a, b)| {
                    if a == b {
                        a.to_string()
                    } else {
                        format!("{a}:{b}")
                    }
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Modified UTF-7 (RFC 3501 section 5.1.3)
// ---------------------------------------------------------------------------

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+,";

pub fn utf7_encode(name: &str) -> String {
    let mut out = String::new();
    let mut pending: Vec<u16> = Vec::new();
    fn flush(pending: &mut Vec<u16>, out: &mut String) {
        if pending.is_empty() {
            return;
        }
        let bytes: Vec<u8> = pending.iter().flat_map(|u| u.to_be_bytes()).collect();
        out.push('&');
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            let chars = chunk.len() + 1;
            for i in 0..chars {
                out.push(B64[((n >> (18 - 6 * i)) & 63) as usize] as char);
            }
        }
        out.push('-');
        pending.clear();
    }
    for c in name.chars() {
        if (' '..='~').contains(&c) {
            flush(&mut pending, &mut out);
            if c == '&' {
                out.push_str("&-");
            } else {
                out.push(c);
            }
        } else {
            let mut buf = [0u16; 2];
            pending.extend_from_slice(c.encode_utf16(&mut buf));
        }
    }
    flush(&mut pending, &mut out);
    out
}

/// Lenient: malformed sequences are kept as written.
pub fn utf7_decode(name: &str) -> String {
    let bytes = name.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'&' {
            let ch_len = name[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&name[i..i + ch_len]);
            i += ch_len;
            continue;
        }
        let Some(end) = name[i..].find('-').map(|e| i + e) else {
            out.push_str(&name[i..]);
            break;
        };
        if end == i + 1 {
            out.push('&');
            i = end + 1;
            continue;
        }
        let mut bits: u32 = 0;
        let mut nbits = 0;
        let mut raw = Vec::new();
        let mut ok = true;
        for c in &bytes[i + 1..end] {
            let Some(v) = B64.iter().position(|b| b == c) else {
                ok = false;
                break;
            };
            bits = (bits << 6) | v as u32;
            nbits += 6;
            if nbits >= 8 {
                nbits -= 8;
                raw.push((bits >> nbits) as u8);
                bits &= (1 << nbits) - 1;
            }
        }
        if ok && raw.len() % 2 == 0 {
            let units: Vec<u16> = raw
                .chunks(2)
                .map(|p| u16::from_be_bytes([p[0], p[1]]))
                .collect();
            out.push_str(&String::from_utf16_lossy(&units));
        } else {
            out.push_str(&name[i..=end]);
        }
        i = end + 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `17-Jul-1996 02:44:25 -0700` -> seconds since the epoch.
pub fn parse_internal_date(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, rest) = text.split_once(' ')?;
    let mut d = date.split('-');
    let day: i64 = d.next()?.trim().parse().ok()?;
    let month = d.next()?;
    let month = MONTHS.iter().position(|m| m.eq_ignore_ascii_case(month))? as i64 + 1;
    let year: i64 = d.next()?.parse().ok()?;
    let (time, zone) = rest
        .trim()
        .split_once(' ')
        .unwrap_or((rest.trim(), "+0000"));
    let mut t = time.split(':');
    let h: i64 = t.next()?.parse().ok()?;
    let mi: i64 = t.next()?.parse().ok()?;
    let s: i64 = t.next().unwrap_or("0").parse().ok()?;
    let zone = zone.trim();
    let sign = if zone.starts_with('-') { -1 } else { 1 };
    let digits = zone.trim_start_matches(['+', '-']);
    let offset = if digits.len() == 4 {
        let zh: i64 = digits[..2].parse().ok()?;
        let zm: i64 = digits[2..].parse().ok()?;
        sign * (zh * 3600 + zm * 60)
    } else {
        0
    };
    Some(days_from_civil(year, month, day) * 86_400 + h * 3600 + mi * 60 + s - offset)
}

/// Seconds since the epoch -> `17-Jul-1996 02:44:25 +0000`.
pub fn format_internal_date(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:02}-{}-{:04} {:02}:{:02}:{:02} +0000",
        d,
        MONTHS[(m - 1) as usize],
        y,
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Seconds since the epoch -> the `d-Mon-yyyy` date of SEARCH keys.
pub fn format_search_date(secs: i64) -> String {
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    format!("{}-{}-{:04}", d, MONTHS[(m - 1) as usize], y)
}

/// `d-Mon-yyyy` -> seconds since the epoch at 00:00 UTC.
pub fn parse_search_date(text: &str) -> Option<i64> {
    parse_internal_date(&format!("{} 00:00:00 +0000", text.trim()))
}

/// `yyyy/mm/dd` or `yyyy-mm-dd` (Gmail query dates) -> seconds.
pub fn parse_query_date(text: &str) -> Option<i64> {
    let mut parts = text.split(['/', '-']);
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    ((1..=12).contains(&m) && (1..=31).contains(&d)).then(|| days_from_civil(y, m, d) * 86_400)
}

// ---------------------------------------------------------------------------
// Command encoder
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CmdPart {
    Text(String),
    Literal(Vec<u8>),
}

/// A command under construction: text interleaved with literals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cmd {
    pub parts: Vec<CmdPart>,
    /// The arguments are credentials: the tracer prints `<redacted>`.
    pub secret: bool,
    /// Some argument is not ASCII (SEARCH then needs `CHARSET UTF-8`).
    pub non_ascii: bool,
}

/// Whether `s` can be sent as a quoted string.
fn quotable(s: &str) -> bool {
    s.len() <= 512 && s.bytes().all(|b| b >= 0x20 && b != 0x7f && b < 0x80)
}

/// A quoted string (for text without line breaks or non-ASCII bytes).
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

impl Cmd {
    pub fn new(text: &str) -> Self {
        Cmd {
            parts: vec![CmdPart::Text(text.to_owned())],
            secret: false,
            non_ascii: false,
        }
    }

    /// The command name (first word), for tracing and the mock's log.
    pub fn name(&self) -> String {
        match self.parts.first() {
            Some(CmdPart::Text(t)) => {
                let mut words = t.split(' ');
                let first = words.next().unwrap_or("");
                if first.eq_ignore_ascii_case("UID") {
                    format!("UID {}", words.next().unwrap_or(""))
                } else {
                    first.to_owned()
                }
            }
            _ => String::new(),
        }
    }

    pub fn secret(mut self) -> Self {
        self.secret = true;
        self
    }

    fn push_text(&mut self, text: &str) {
        match self.parts.last_mut() {
            Some(CmdPart::Text(t)) => t.push_str(text),
            _ => self.parts.push(CmdPart::Text(text.to_owned())),
        }
    }

    /// Append ` text` verbatim.
    pub fn raw(mut self, text: &str) -> Self {
        self.push_text(" ");
        self.push_text(text);
        self
    }

    /// Append a string argument: quoted when possible, else a literal.
    pub fn string(mut self, value: &str) -> Self {
        self.push_text(" ");
        if quotable(value) {
            self.push_text(&quote(value));
        } else {
            self.non_ascii |= !value.is_ascii();
            self.parts.push(CmdPart::Literal(value.as_bytes().to_vec()));
        }
        self
    }

    /// Append a mailbox name (modified UTF-7).
    pub fn mailbox(self, name: &str) -> Self {
        let encoded = utf7_encode(name);
        self.string(&encoded)
    }

    /// Append a literal (message data).
    pub fn literal(mut self, data: Vec<u8>) -> Self {
        self.push_text(" ");
        self.parts.push(CmdPart::Literal(data));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizer_handles_strings_literals_lists_and_sections() {
        let unit = b"(UID 7 FLAGS (\\Seen $Junk) X \"a \\\"q\\\" b\" BODY[HEADER.FIELDS (A B)]<0> {5}\r\nhe)lo NIL)\r\n";
        let mut p = Parser::new(unit);
        let v = p.next().unwrap().unwrap();
        let list = v.list().unwrap();
        assert_eq!(list[0], Value::Atom("UID".into()));
        assert_eq!(list[1].number(), Some(7));
        assert_eq!(
            list[3],
            Value::List(vec![
                Value::Atom("\\Seen".into()),
                Value::Atom("$Junk".into())
            ])
        );
        assert_eq!(list[5].text().unwrap(), "a \"q\" b");
        assert_eq!(list[6], Value::Atom("BODY[HEADER.FIELDS (A B)]<0>".into()));
        assert_eq!(list[7], Value::Str(b"he)lo".to_vec()));
        assert_eq!(list[8], Value::Nil);
        assert!(p.at_end());
        assert!(Parser::new(b"(a (b").next().is_err());
        assert!(Parser::new(b"\"open").next().is_err());
        assert!(Parser::new(b"{10}\r\nshort").next().is_err());
    }

    #[test]
    fn trailing_literals_are_recognised() {
        assert_eq!(trailing_literal(b"A1 APPEND x {12}\r\n"), Some((12, false)));
        assert_eq!(trailing_literal(b"A1 LOGIN {3+}\r\n"), Some((3, true)));
        assert_eq!(trailing_literal(b"A1 LOGIN {3-}\r\n"), Some((3, true)));
        assert_eq!(trailing_literal(b"A1 NOOP\r\n"), None);
        assert_eq!(trailing_literal(b"* OK {x}\r\n"), None);
    }

    #[test]
    fn server_lines_are_classified() {
        match parse_server_line(b"* OK [UIDVALIDITY 3857529045] UIDs valid\r\n").unwrap() {
            ServerLine::Untagged(Untagged::Status(s)) => {
                assert_eq!(s.code_number("UIDVALIDITY"), Some(3_857_529_045));
                assert_eq!(s.text, "UIDs valid");
            }
            other => panic!("{other:?}"),
        }
        match parse_server_line(b"A7 NO [AUTHENTICATIONFAILED] Invalid credentials (Failure)\r\n")
            .unwrap()
        {
            ServerLine::Tagged { tag, status } => {
                assert_eq!(tag, "A7");
                assert_eq!(status.status, Status::No);
                assert_eq!(status.code_name().as_deref(), Some("AUTHENTICATIONFAILED"));
                assert!(status.full_text().contains("Invalid credentials"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            parse_server_line(b"+ idling\r\n").unwrap(),
            ServerLine::Continuation("idling".into())
        );
        assert_eq!(
            parse_server_line(b"* 23 EXISTS\r\n").unwrap(),
            ServerLine::Untagged(Untagged::Exists(23))
        );
        assert_eq!(
            parse_server_line(b"* VANISHED (EARLIER) 41,43:45\r\n").unwrap(),
            ServerLine::Untagged(Untagged::Vanished {
                earlier: true,
                uids: vec![(41, 41), (43, 45)]
            })
        );
        assert_eq!(
            parse_server_line(b"* SEARCH 2 84 882 (MODSEQ 917162500)\r\n").unwrap(),
            ServerLine::Untagged(Untagged::Search(vec![2, 84, 882]))
        );
        assert_eq!(
            parse_server_line(b"* ESEARCH (TAG \"A1\") UID COUNT 3 ALL 1:2,9\r\n").unwrap(),
            ServerLine::Untagged(Untagged::Esearch {
                count: Some(3),
                all: Some(vec![(1, 2), (9, 9)])
            })
        );
        match parse_server_line(
            b"* LIST (\\HasNoChildren \\Trash) \"/\" \"[Gmail]/Papelera &AOk-\"\r\n",
        )
        .unwrap()
        {
            ServerLine::Untagged(Untagged::List {
                attrs,
                delimiter,
                name,
            }) => {
                assert!(attrs.contains(&"\\trash".to_owned()));
                assert_eq!(delimiter, Some('/'));
                assert_eq!(name, "[Gmail]/Papelera é");
            }
            other => panic!("{other:?}"),
        }
        match parse_server_line(
            b"* STATUS \"INBOX\" (MESSAGES 3 UIDNEXT 9 UIDVALIDITY 1 HIGHESTMODSEQ 77)\r\n",
        )
        .unwrap()
        {
            ServerLine::Untagged(Untagged::MailboxStatus { name, items }) => {
                assert_eq!(name, "INBOX");
                assert!(items.contains(&("HIGHESTMODSEQ".into(), 77)));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn fetch_items_including_gmail_extensions() {
        let line = b"* 12 FETCH (UID 99 FLAGS (\\Seen \\Flagged) MODSEQ (4711) INTERNALDATE \"17-Jul-1996 02:44:25 -0700\" RFC822.SIZE 4286 X-GM-MSGID 1278455344230334865 X-GM-THRID 1266894439832287888 X-GM-LABELS (\\Inbox \"\\\\Sent\" Important \"Muy &AOk-\") BODY[1]<0> {3}\r\nabc BODY[HEADER.FIELDS (SUBJECT)] \"Subject: x\")\r\n";
        let ServerLine::Untagged(Untagged::Fetch { seq, items }) = parse_server_line(line).unwrap()
        else {
            panic!("not a fetch");
        };
        assert_eq!(seq, 12);
        assert_eq!(items.uid, Some(99));
        assert!(items.has_flag("\\seen"));
        assert_eq!(items.modseq, Some(4711));
        assert_eq!(items.internal_date, Some(837_596_665));
        assert_eq!(items.size, Some(4286));
        assert_eq!(items.gm_msgid, Some(1_278_455_344_230_334_865));
        assert_eq!(items.gm_thrid, Some(1_266_894_439_832_287_888));
        assert_eq!(
            items.gm_labels.as_deref().unwrap(),
            ["\\Inbox", "\\Sent", "Important", "Muy é"]
        );
        assert_eq!(items.section("1"), Some(&b"abc"[..]));
        assert_eq!(
            items.section_starting("HEADER.FIELDS"),
            Some(&b"Subject: x"[..])
        );
    }

    #[test]
    fn body_structure_sections_and_attachments() {
        // multipart/mixed( multipart/alternative(text/plain, text/html), application/pdf )
        let text = b"(((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"utf-8\") NIL NIL \"QUOTED-PRINTABLE\" 120 4 NIL NIL NIL)(\"TEXT\" \"HTML\" (\"CHARSET\" \"utf-8\") NIL NIL \"BASE64\" 900 12 NIL NIL NIL) \"ALTERNATIVE\" (\"BOUNDARY\" \"b2\") NIL NIL)(\"APPLICATION\" \"PDF\" (\"NAME\" \"Q3 plan.pdf\") \"<cid1>\" NIL \"BASE64\" 34000 NIL (\"ATTACHMENT\" (\"FILENAME\" \"Q3 plan.pdf\")) NIL) \"MIXED\" (\"BOUNDARY\" \"b1\") NIL NIL)";
        let value = Parser::new(text).next().unwrap().unwrap();
        let root = parse_body_structure(value.list().unwrap(), "", 0).unwrap();
        assert_eq!(root.mime, "multipart/mixed");
        let leaves = root.leaves();
        assert_eq!(
            leaves
                .iter()
                .map(|l| (l.section.as_str(), l.mime.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("1.1", "text/plain"),
                ("1.2", "text/html"),
                ("2", "application/pdf")
            ]
        );
        assert_eq!(leaves[0].encoding, "quoted-printable");
        assert_eq!(leaves[0].param("charset"), Some("utf-8"));
        assert_eq!(leaves[2].filename(), Some("Q3 plan.pdf"));
        assert_eq!(leaves[2].disposition.as_deref(), Some("attachment"));
        assert_eq!(leaves[2].content_id.as_deref(), Some("cid1"));
        assert_eq!(leaves[2].size, 34_000);

        // A single-part message is section 1; message/rfc822 is a leaf.
        let single = b"(\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 5 1)";
        let value = Parser::new(single).next().unwrap().unwrap();
        let part = parse_body_structure(value.list().unwrap(), "", 0).unwrap();
        assert_eq!(part.section, "1");
        let nested = b"((\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 5 1)(\"MESSAGE\" \"RFC822\" NIL NIL NIL \"7BIT\" 300 (NIL \"s\" NIL NIL NIL NIL NIL NIL NIL NIL) (\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 5 1) 9 NIL (\"ATTACHMENT\" (\"FILENAME\" \"fwd.eml\")) NIL) \"MIXED\")";
        let value = Parser::new(nested).next().unwrap().unwrap();
        let root = parse_body_structure(value.list().unwrap(), "", 0).unwrap();
        let leaves = root.leaves();
        assert_eq!(leaves.len(), 2);
        assert_eq!(leaves[1].mime, "message/rfc822");
        assert_eq!(leaves[1].filename(), Some("fwd.eml"));
    }

    #[test]
    fn sequence_sets_round_trip() {
        assert_eq!(seqsets(&[5, 1, 2, 3, 9, 10, 2], 100), vec!["1:3,5,9:10"]);
        assert_eq!(seqsets(&[1, 3, 5], 2), vec!["1,3", "5"]);
        assert!(seqsets(&[], 10).is_empty());
        let ranges = parse_seqset("1:3,5,9:*");
        assert_eq!(ranges, vec![(1, 3), (5, 5), (9, u32::MAX)]);
        assert!(ranges_contain(&ranges, 2) && !ranges_contain(&ranges, 4));
        assert_eq!(expand_ranges(&[(1, 3), (7, 7)]), vec![1, 2, 3, 7]);
    }

    #[test]
    fn modified_utf7_round_trips() {
        for (plain, encoded) in [
            ("INBOX", "INBOX"),
            ("Entwürfe", "Entw&APw-rfe"),
            ("R&D", "R&-D"),
            ("日本語", "&ZeVnLIqe-"),
            ("a/😀/b", "a/&2D3eAA-/b"),
        ] {
            assert_eq!(utf7_encode(plain), encoded, "{plain}");
            assert_eq!(utf7_decode(encoded), plain, "{encoded}");
        }
        // Malformed input is kept, never a panic.
        assert_eq!(utf7_decode("a&b"), "a&b");
        assert_eq!(utf7_decode("&!!-x"), "&!!-x");
    }

    #[test]
    fn dates() {
        assert_eq!(
            parse_internal_date("17-Jul-1996 02:44:25 -0700"),
            Some(837_596_665)
        );
        assert_eq!(parse_internal_date(" 1-Jan-1970 00:00:00 +0000"), Some(0));
        assert_eq!(
            format_internal_date(837_596_665),
            "17-Jul-1996 09:44:25 +0000"
        );
        assert_eq!(
            parse_internal_date(&format_internal_date(1_800_000_000)),
            Some(1_800_000_000)
        );
        assert_eq!(format_search_date(86_400 * 365), "1-Jan-1971");
        assert_eq!(parse_search_date("1-Jan-1971"), Some(86_400 * 365));
        assert_eq!(parse_query_date("1971/01/01"), Some(86_400 * 365));
        assert_eq!(parse_query_date("nope"), None);
    }

    #[test]
    fn commands_quote_or_use_literals() {
        let cmd = Cmd::new("UID SEARCH")
            .raw("X-GM-RAW")
            .string("from:\"ada\" café");
        assert_eq!(cmd.parts.len(), 2);
        assert!(cmd.non_ascii);
        assert_eq!(cmd.name(), "UID SEARCH");
        let cmd = Cmd::new("SELECT").mailbox("Entwürfe \"x\"");
        assert_eq!(
            cmd.parts,
            vec![CmdPart::Text("SELECT \"Entw&APw-rfe \\\"x\\\"\"".into())]
        );
        let cmd = Cmd::new("LOGIN").string("a\r\nb").secret();
        assert!(cmd.secret);
        assert!(matches!(cmd.parts[1], CmdPart::Literal(_)));
    }
}

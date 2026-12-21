//! The mock server's mailboxes: messages, threads, labels, drafts and a
//! history log, with the operations the Gmail API exposes on them.

use super::search::{SearchDoc, thread_matches};
use crate::mime::parse::{ParsedRaw, parse_rfc822};
use crate::mime::render::html_to_blocks;
use crate::util::{b64_encode, b64url_encode};
use rumomail_core::search::SearchQuery;
use rumomail_core::{Address, Timestamp, system_labels};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Debug)]
pub(crate) struct MockAttachment {
    pub attachment_id: String,
    pub filename: String,
    pub mime_type: String,
    pub data: Vec<u8>,
    pub content_id: Option<String>,
    pub inline: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct MockMessage {
    pub id: String,
    pub thread_id: String,
    pub label_ids: Vec<String>,
    pub internal_date: i64,
    pub history_id: u64,
    pub from: Address,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub reply_to: Vec<Address>,
    pub subject: String,
    /// With angle brackets.
    pub message_id: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub plain: Option<String>,
    pub html: Option<String>,
    pub attachments: Vec<MockAttachment>,
    /// Raw `List-Unsubscribe` header value, if the sender set one.
    pub list_unsubscribe: Option<String>,
    /// Raw `List-Unsubscribe-Post` header value.
    pub list_unsubscribe_post: Option<String>,
}

impl MockMessage {
    pub fn has(&self, label: &str) -> bool {
        self.label_ids.iter().any(|l| l == label)
    }

    fn hidden(&self) -> bool {
        self.has(system_labels::TRASH) || self.has(system_labels::SPAM)
    }

    pub fn text(&self) -> String {
        match (&self.plain, &self.html) {
            (Some(plain), _) => plain.clone(),
            (None, Some(html)) => html_to_blocks(html).to_plain_text(),
            _ => String::new(),
        }
    }

    /// Gmail-style snippet: the first ~100 characters, HTML-escaped.
    pub fn snippet(&self) -> String {
        let text = self.text();
        let flat: String = text
            .lines()
            .filter(|l| !l.trim_start().starts_with('>'))
            .collect::<Vec<_>>()
            .join(" ");
        let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
        let short: String = flat.chars().take(100).collect();
        short
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&#39;")
    }

    pub fn size_estimate(&self) -> u64 {
        let attachments: usize = self.attachments.iter().map(|a| a.data.len() * 4 / 3).sum();
        (self.plain.as_deref().map_or(0, str::len)
            + self.html.as_deref().map_or(0, str::len)
            + attachments
            + 600) as u64
    }
}

#[derive(Clone, Debug)]
pub(crate) struct MockLabel {
    pub id: String,
    pub name: String,
    pub system: bool,
    pub color: Option<(String, String)>,
    pub show: bool,
}

#[derive(Clone, Debug)]
pub(crate) enum HistoryKind {
    Added,
    Deleted,
    LabelsAdded(Vec<String>),
    LabelsRemoved(Vec<String>),
}

#[derive(Clone, Debug)]
pub(crate) struct HistoryRecord {
    pub id: u64,
    pub message_id: String,
    pub thread_id: String,
    pub labels: Vec<String>,
    pub kind: HistoryKind,
}

/// A request the mock cannot satisfy: `(status, message)`.
pub(crate) type ApiResult<T> = Result<T, (u16, String)>;

fn not_found(what: &str) -> (u16, String) {
    (404, format!("Requested entity was not found: {what}"))
}

fn bad_request(why: &str) -> (u16, String) {
    (400, why.to_owned())
}

const SYSTEM_LABELS: [&str; 14] = [
    "INBOX",
    "SENT",
    "DRAFT",
    "TRASH",
    "SPAM",
    "STARRED",
    "UNREAD",
    "IMPORTANT",
    "CHAT",
    "CATEGORY_PERSONAL",
    "CATEGORY_SOCIAL",
    "CATEGORY_PROMOTIONS",
    "CATEGORY_UPDATES",
    "CATEGORY_FORUMS",
];

pub(crate) struct Mailbox {
    pub email: String,
    pub name: String,
    pub labels: Vec<MockLabel>,
    pub messages: HashMap<String, MockMessage>,
    /// Thread id -> message ids, oldest first.
    pub threads: HashMap<String, Vec<String>>,
    /// Draft id -> message id.
    pub drafts: BTreeMap<String, String>,
    pub history: Vec<HistoryRecord>,
    pub history_id: u64,
    /// `history.list` with a start id below this answers 404.
    pub history_floor: u64,
    next_id: u64,
    next_label: u32,
    next_draft: u64,
    /// `users.settings.filters`: `(id, {"criteria": .., "action": ..})`.
    pub filters: Vec<(String, Value)>,
    next_filter: u64,
    /// `users.settings.vacation` resource.
    pub vacation: Value,
    /// `users.settings.sendAs` resources besides the primary address (which
    /// is always listed first, built from `email` and `name`).
    pub send_as: Vec<Value>,
}

/// RFC 2047 "B" encoding for non-ASCII header text, like real servers send.
fn encode_header_text(text: &str) -> String {
    if text.is_ascii() {
        text.to_owned()
    } else {
        format!("=?UTF-8?B?{}?=", b64_encode(text.as_bytes()))
    }
}

fn address_header(address: &Address) -> String {
    match address.name.as_deref().filter(|n| !n.trim().is_empty()) {
        Some(name) if name.is_ascii() => {
            format!(
                "\"{}\" <{}>",
                name.replace('\\', "\\\\").replace('"', "\\\""),
                address.email
            )
        }
        Some(name) => format!("{} <{}>", encode_header_text(name), address.email),
        None => address.email.clone(),
    }
}

fn address_list_header(list: &[Address]) -> String {
    list.iter()
        .map(address_header)
        .collect::<Vec<_>>()
        .join(", ")
}

fn rfc822_date(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Utc
        .timestamp_millis_opt(ms)
        .single()
        .map(|d| d.format("%a, %d %b %Y %H:%M:%S +0000").to_string())
        .unwrap_or_default()
}

impl Mailbox {
    pub fn new(email: &str, name: &str, id_base: u64) -> Self {
        let labels = SYSTEM_LABELS
            .iter()
            .map(|id| MockLabel {
                id: (*id).to_owned(),
                name: (*id).to_owned(),
                system: true,
                color: None,
                show: !matches!(*id, "CHAT" | "UNREAD"),
            })
            .collect();
        Mailbox {
            email: email.to_ascii_lowercase(),
            name: name.to_owned(),
            labels,
            messages: HashMap::new(),
            threads: HashMap::new(),
            drafts: BTreeMap::new(),
            history: Vec::new(),
            history_id: 1000,
            history_floor: 0,
            next_id: id_base,
            next_label: 1,
            next_draft: 1,
            filters: Vec::new(),
            next_filter: 1,
            vacation: json!({"enableAutoReply": false}),
            send_as: Vec::new(),
        }
    }

    /// `users.settings.sendAs.list`: the primary address, then the aliases.
    pub fn list_send_as(&self) -> Value {
        let has_default = self
            .send_as
            .iter()
            .any(|s| s["isDefault"].as_bool() == Some(true));
        let mut list = vec![json!({
            "sendAsEmail": self.email,
            "displayName": self.name,
            "replyToAddress": "",
            "isPrimary": true,
            "isDefault": !has_default,
            "treatAsAlias": false,
        })];
        list.extend(self.send_as.iter().cloned());
        json!({ "sendAs": list })
    }

    /// Whether Gmail would send as `email` for this account: the primary
    /// address or a verified send-as alias.
    pub fn may_send_as(&self, email: &str) -> bool {
        email.trim().eq_ignore_ascii_case(&self.email)
            || self.send_as.iter().any(|s| {
                s["sendAsEmail"]
                    .as_str()
                    .is_some_and(|e| e.eq_ignore_ascii_case(email.trim()))
                    && s["verificationStatus"].as_str() != Some("pending")
            })
    }

    // ----- settings: filters and vacation ---------------------------------------

    fn filter_json(id: &str, body: &Value) -> Value {
        json!({"id": id, "criteria": body["criteria"], "action": body["action"]})
    }

    /// Drop nulls and empty values so equal filters compare equal however
    /// the client spelled them.
    fn normalized_filter(body: &Value) -> Value {
        fn prune(value: &Value) -> Value {
            match value {
                Value::Object(map) => Value::Object(
                    map.iter()
                        .filter(|(_, v)| match v {
                            Value::Null => false,
                            Value::Bool(b) => *b,
                            Value::String(s) => !s.is_empty(),
                            Value::Array(a) => !a.is_empty(),
                            _ => true,
                        })
                        .map(|(k, v)| (k.clone(), prune(v)))
                        .collect(),
                ),
                other => other.clone(),
            }
        }
        json!({"criteria": prune(&body["criteria"]), "action": prune(&body["action"])})
    }

    /// `settings.filters.list`.
    pub fn list_filters(&self) -> Value {
        json!({"filter": self.filters.iter().map(|(id, body)| Self::filter_json(id, body)).collect::<Vec<_>>()})
    }

    /// `settings.filters.create`. Like Gmail: a filter needs criteria and an
    /// action, its labels must exist, and an identical filter is refused
    /// with 400 "Filter already exists".
    pub fn create_filter(&mut self, body: &Value) -> ApiResult<Value> {
        let filter = Self::normalized_filter(body);
        let empty = |v: &Value| v.as_object().is_none_or(|m| m.is_empty());
        if empty(&filter["criteria"]) {
            return Err(bad_request("Filter doesn't have any criteria"));
        }
        if empty(&filter["action"]) {
            return Err(bad_request("Filter doesn't have any actions"));
        }
        for key in ["addLabelIds", "removeLabelIds"] {
            for id in filter["action"][key].as_array().into_iter().flatten() {
                let id = id.as_str().unwrap_or("");
                if !self.label_exists(id) {
                    return Err(bad_request(&format!("Label {id} does not exist")));
                }
            }
        }
        if self.filters.iter().any(|(_, existing)| *existing == filter) {
            return Err(bad_request("Filter already exists"));
        }
        let id = format!("ANe1Bmj{:06}", self.next_filter);
        self.next_filter += 1;
        let out = Self::filter_json(&id, &filter);
        self.filters.push((id, filter));
        Ok(out)
    }

    pub fn get_filter(&self, id: &str) -> ApiResult<Value> {
        self.filters
            .iter()
            .find(|(fid, _)| fid == id)
            .map(|(fid, body)| Self::filter_json(fid, body))
            .ok_or_else(|| not_found("Filter"))
    }

    /// `settings.filters.delete`.
    pub fn delete_filter(&mut self, id: &str) -> ApiResult<()> {
        let before = self.filters.len();
        self.filters.retain(|(fid, _)| fid != id);
        if self.filters.len() == before {
            return Err(not_found("Filter"));
        }
        Ok(())
    }

    /// `settings.updateVacation`.
    pub fn update_vacation(&mut self, body: &Value) -> ApiResult<Value> {
        if !body.is_object() {
            return Err(bad_request("Invalid vacation settings"));
        }
        let number = |v: &Value| match v {
            Value::String(s) => s.parse::<i64>().ok(),
            Value::Number(n) => n.as_i64(),
            _ => None,
        };
        if let (Some(start), Some(end)) = (number(&body["startTime"]), number(&body["endTime"]))
            && end <= start
        {
            return Err(bad_request("endTime must be after startTime"));
        }
        let mut stored = body.clone();
        if stored["enableAutoReply"].is_null() {
            stored["enableAutoReply"] = json!(false);
        }
        self.vacation = stored;
        Ok(self.vacation.clone())
    }

    /// Apply the mailbox's filters to a message that is arriving (the mock
    /// matches `from`, `to` and `subject` criteria, case-insensitively by
    /// substring; enough for "block sender" and simple label rules).
    pub fn apply_filters(&self, message: &mut MockMessage) {
        let contains = |haystack: &str, needle: &Value| {
            needle
                .as_str()
                .is_none_or(|n| haystack.to_lowercase().contains(&n.to_lowercase()))
        };
        for (_, filter) in &self.filters {
            let criteria = &filter["criteria"];
            let recipients = message
                .to
                .iter()
                .chain(&message.cc)
                .map(|a| a.email.clone())
                .collect::<Vec<_>>()
                .join(" ");
            let sender = format!(
                "{} {}",
                message.from.name.as_deref().unwrap_or_default(),
                message.from.email
            );
            let supported = criteria.as_object().is_some_and(|m| {
                m.keys()
                    .all(|k| matches!(k.as_str(), "from" | "to" | "subject"))
            });
            if !supported
                || !contains(&sender, &criteria["from"])
                || !contains(&recipients, &criteria["to"])
                || !contains(&message.subject, &criteria["subject"])
            {
                continue;
            }
            let ids = |key: &str| -> Vec<String> {
                filter["action"][key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            };
            let remove = ids("removeLabelIds");
            message.label_ids.retain(|l| !remove.contains(l));
            for id in ids("addLabelIds") {
                if id == "TRASH" {
                    message.label_ids.retain(|l| l != "INBOX");
                }
                if !message.label_ids.contains(&id) {
                    message.label_ids.push(id);
                }
            }
        }
    }

    pub fn next_id(&mut self) -> String {
        self.next_id += 1;
        format!("{:016x}", self.next_id)
    }

    fn bump(&mut self) -> u64 {
        self.history_id += 1;
        self.history_id
    }

    fn record(&mut self, message_id: &str, kind: HistoryKind) {
        let Some(message) = self.messages.get(message_id) else {
            return;
        };
        let (thread_id, labels) = (message.thread_id.clone(), message.label_ids.clone());
        let id = self.bump();
        if let Some(message) = self.messages.get_mut(message_id) {
            message.history_id = id;
        }
        self.history.push(HistoryRecord {
            id,
            message_id: message_id.to_owned(),
            thread_id,
            labels,
            kind,
        });
    }

    pub fn label_exists(&self, id: &str) -> bool {
        self.labels.iter().any(|l| l.id == id)
    }

    pub fn label_name(&self, id: &str) -> String {
        self.labels
            .iter()
            .find(|l| l.id == id)
            .map(|l| l.name.clone())
            .unwrap_or_else(|| id.to_owned())
    }

    // ----- labels ------------------------------------------------------------

    pub fn label_json(label: &MockLabel) -> Value {
        let mut value = json!({
            "id": label.id,
            "name": label.name,
            "type": if label.system { "system" } else { "user" },
            "labelListVisibility": if label.show { "labelShow" } else { "labelHide" },
            "messageListVisibility": "show",
        });
        if let Some((background, text)) = &label.color {
            value["color"] = json!({"backgroundColor": background, "textColor": text});
        }
        value
    }

    /// Apply a label resource body. `replace` is `labels.update` (PUT: the
    /// resource is replaced, so a missing colour clears it); otherwise
    /// `labels.patch` (only the fields present change; `"color": null`
    /// clears). Colours outside Gmail's palette are refused like the real
    /// API does.
    fn apply_label_body(label: &mut MockLabel, body: &Value, replace: bool) -> ApiResult<()> {
        let color = match body.get("color") {
            None if replace => Some(None),
            None => None,
            Some(Value::Null) => Some(None),
            Some(color) => {
                let background = color["backgroundColor"].as_str().unwrap_or("");
                let text = color["textColor"].as_str().unwrap_or("");
                for value in [background, text] {
                    if !crate::palette::GMAIL_LABEL_COLORS.contains(&value) {
                        return Err(bad_request(&format!(
                            "Invalid label color: {value} is not in the color palette"
                        )));
                    }
                }
                Some(Some((background.to_owned(), text.to_owned())))
            }
        };
        if let Some(name) = body["name"].as_str() {
            label.name = name.trim().to_owned();
        }
        if let Some(visibility) = body["labelListVisibility"].as_str() {
            label.show = visibility != "labelHide";
        }
        if let Some(color) = color {
            label.color = color;
        }
        Ok(())
    }

    fn name_taken(&self, name: &str, except: Option<&str>) -> bool {
        self.labels
            .iter()
            .any(|l| Some(l.id.as_str()) != except && l.name.eq_ignore_ascii_case(name.trim()))
    }

    pub fn create_label(&mut self, body: &Value) -> ApiResult<Value> {
        let name = body["name"].as_str().unwrap_or("").trim().to_owned();
        if name.is_empty() {
            return Err(bad_request("Label name is required"));
        }
        if self.name_taken(&name, None) {
            return Err((409, "Label name exists or conflicts".into()));
        }
        let mut label = MockLabel {
            id: format!("Label_{}", self.next_label),
            name,
            system: false,
            color: None,
            show: true,
        };
        Self::apply_label_body(&mut label, body, true)?;
        self.next_label += 1;
        let value = Self::label_json(&label);
        self.labels.push(label);
        Ok(value)
    }

    pub fn update_label(&mut self, id: &str, body: &Value, replace: bool) -> ApiResult<Value> {
        let index = self
            .labels
            .iter()
            .position(|l| l.id == id)
            .ok_or_else(|| not_found("label"))?;
        if self.labels[index].system {
            return Err(bad_request("System labels cannot be changed"));
        }
        if let Some(name) = body["name"].as_str() {
            if name.trim().is_empty() {
                return Err(bad_request("Label name is required"));
            }
            if self.name_taken(name, Some(id)) {
                return Err((409, "Label name exists or conflicts".into()));
            }
        }
        let mut label = self.labels[index].clone();
        Self::apply_label_body(&mut label, body, replace)?;
        self.labels[index] = label;
        Ok(Self::label_json(&self.labels[index]))
    }

    pub fn delete_label(&mut self, id: &str) -> ApiResult<()> {
        let index = self
            .labels
            .iter()
            .position(|l| l.id == id)
            .ok_or_else(|| not_found("label"))?;
        if self.labels[index].system {
            return Err(bad_request("System labels cannot be deleted"));
        }
        // Strip it from messages first (recorded in the history like any
        // other label removal), then drop the label itself.
        let mut carriers: Vec<String> = self
            .messages
            .values()
            .filter(|m| m.has(id))
            .map(|m| m.id.clone())
            .collect();
        carriers.sort();
        for message_id in carriers {
            self.modify_message(&message_id, &[], &[id.to_owned()])?;
        }
        self.labels.remove(index);
        Ok(())
    }

    // ----- messages ------------------------------------------------------------

    /// Insert a complete message (ids must already be set) and log it.
    pub fn insert(&mut self, mut message: MockMessage, log: bool) {
        message.label_ids.dedup();
        let id = message.id.clone();
        let thread = self.threads.entry(message.thread_id.clone()).or_default();
        thread.push(id.clone());
        self.messages.insert(id.clone(), message);
        let messages = &self.messages;
        if let Some(thread) = self.threads.get_mut(&messages[&id].thread_id) {
            thread.sort_by_key(|m| messages.get(m).map_or(0, |m| m.internal_date));
        }
        if log {
            self.record(&id, HistoryKind::Added);
        }
    }

    pub fn modify_message(&mut self, id: &str, add: &[String], remove: &[String]) -> ApiResult<()> {
        for label in add.iter().chain(remove) {
            if !self.label_exists(label) {
                return Err(bad_request(&format!("Invalid label: {label}")));
            }
        }
        let message = self
            .messages
            .get_mut(id)
            .ok_or_else(|| not_found("message"))?;
        let removed: Vec<String> = remove
            .iter()
            .filter(|l| message.has(l) && !add.contains(l))
            .cloned()
            .collect();
        message.label_ids.retain(|l| !removed.contains(l));
        let added: Vec<String> = add.iter().filter(|l| !message.has(l)).cloned().collect();
        message.label_ids.extend(added.iter().cloned());
        if !removed.is_empty() {
            self.record(id, HistoryKind::LabelsRemoved(removed));
        }
        if !added.is_empty() {
            self.record(id, HistoryKind::LabelsAdded(added));
        }
        Ok(())
    }

    pub fn modify_thread(&mut self, id: &str, add: &[String], remove: &[String]) -> ApiResult<()> {
        let ids = self
            .threads
            .get(id)
            .cloned()
            .ok_or_else(|| not_found("thread"))?;
        for message_id in ids {
            self.modify_message(&message_id, add, remove)?;
        }
        Ok(())
    }

    /// Permanently delete a message (what "delete forever" or Trash expiry
    /// does on the real service).
    pub fn delete_message(&mut self, id: &str) -> bool {
        let Some(message) = self.messages.get(id).cloned() else {
            return false;
        };
        // Log before removal so the record can read the message.
        self.record(id, HistoryKind::Deleted);
        self.messages.remove(id);
        if let Some(thread) = self.threads.get_mut(&message.thread_id) {
            thread.retain(|m| m != id);
            if thread.is_empty() {
                self.threads.remove(&message.thread_id);
            }
        }
        self.drafts.retain(|_, message_id| message_id != id);
        true
    }

    fn thread_last_date(&self, thread_id: &str) -> i64 {
        self.threads
            .get(thread_id)
            .into_iter()
            .flatten()
            .filter_map(|id| self.messages.get(id))
            .map(|m| m.internal_date)
            .max()
            .unwrap_or(0)
    }

    fn doc<'a>(&'a self, message: &'a MockMessage, text: &'a str) -> SearchDoc<'a> {
        SearchDoc {
            from: &message.from,
            to: &message.to,
            cc: &message.cc,
            bcc: &message.bcc,
            subject: &message.subject,
            text,
            label_ids: message.label_ids.iter().map(String::as_str).collect(),
            label_names: message
                .label_ids
                .iter()
                .map(|l| self.label_name(l))
                .collect(),
            filenames: message
                .attachments
                .iter()
                .map(|a| a.filename.as_str())
                .collect(),
            date: Timestamp(message.internal_date),
        }
    }

    /// `threads.list`: ids newest first, filtered like Gmail does.
    pub fn list_threads(
        &self,
        label_ids: &[String],
        query: Option<&str>,
        include_spam_trash: bool,
    ) -> Vec<String> {
        // `rfc822msgid:<id>` (exact Message-ID lookup) is evaluated here;
        // the rest of the query goes through the shared evaluator.
        let mut wanted_ids: Vec<String> = Vec::new();
        let remaining = query.map(|q| {
            q.split_whitespace()
                .filter(|word| match word.strip_prefix("rfc822msgid:") {
                    Some(id) => {
                        wanted_ids
                            .push(id.trim_start_matches('<').trim_end_matches('>').to_owned());
                        false
                    }
                    None => true,
                })
                .collect::<Vec<_>>()
                .join(" ")
        });
        let parsed = remaining
            .as_deref()
            .filter(|q| !q.is_empty())
            .map(SearchQuery::parse);
        let names_hidden = label_ids
            .iter()
            .any(|l| l == system_labels::TRASH || l == system_labels::SPAM);
        let mut matching: Vec<(i64, &String)> = self
            .threads
            .iter()
            .filter(|(_, message_ids)| {
                let messages: Vec<&MockMessage> = message_ids
                    .iter()
                    .filter_map(|id| self.messages.get(id))
                    .collect();
                let visible: Vec<&MockMessage> = messages
                    .iter()
                    .copied()
                    .filter(|m| include_spam_trash || names_hidden || !m.hidden())
                    .collect();
                if visible.is_empty() {
                    return false;
                }
                if !label_ids
                    .iter()
                    .all(|label| visible.iter().any(|m| m.has(label)))
                {
                    return false;
                }
                if !wanted_ids.iter().all(|wanted| {
                    visible.iter().any(|m| {
                        m.message_id.trim_start_matches('<').trim_end_matches('>') == wanted
                    })
                }) {
                    return false;
                }
                match &parsed {
                    None => true,
                    Some(query) => {
                        let texts: Vec<String> = messages.iter().map(|m| m.text()).collect();
                        let docs: Vec<SearchDoc<'_>> = messages
                            .iter()
                            .zip(&texts)
                            .map(|(m, text)| self.doc(m, text))
                            .collect();
                        thread_matches(query, &docs, Timestamp::now())
                    }
                }
            })
            .map(|(id, _)| (self.thread_last_date(id), id))
            .collect();
        matching.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(a.1)));
        matching.into_iter().map(|(_, id)| id.clone()).collect()
    }

    // ----- JSON views ---------------------------------------------------------------

    fn headers_json(&self, message: &MockMessage, only: &[String]) -> Value {
        let mut headers: Vec<(&str, String)> = vec![
            ("MIME-Version", "1.0".to_owned()),
            ("Date", rfc822_date(message.internal_date)),
            ("Message-ID", message.message_id.clone()),
            ("Subject", encode_header_text(&message.subject)),
            ("From", address_header(&message.from)),
        ];
        if !message.to.is_empty() {
            headers.push(("To", address_list_header(&message.to)));
        }
        if !message.cc.is_empty() {
            headers.push(("Cc", address_list_header(&message.cc)));
        }
        if !message.bcc.is_empty() {
            headers.push(("Bcc", address_list_header(&message.bcc)));
        }
        if !message.reply_to.is_empty() {
            headers.push(("Reply-To", address_list_header(&message.reply_to)));
        }
        if let Some(in_reply_to) = &message.in_reply_to {
            headers.push(("In-Reply-To", in_reply_to.clone()));
        }
        if !message.references.is_empty() {
            headers.push(("References", message.references.join(" ")));
        }
        if let Some(value) = &message.list_unsubscribe {
            headers.push(("List-Unsubscribe", value.clone()));
        }
        if let Some(value) = &message.list_unsubscribe_post {
            headers.push(("List-Unsubscribe-Post", value.clone()));
        }
        Value::Array(
            headers
                .into_iter()
                .filter(|(name, _)| {
                    only.is_empty() || only.iter().any(|o| o.eq_ignore_ascii_case(name))
                })
                .map(|(name, value)| json!({"name": name, "value": value}))
                .collect(),
        )
    }

    fn text_part(part_id: &str, mime: &str, text: &str) -> Value {
        json!({
            "partId": part_id,
            "mimeType": mime,
            "filename": "",
            "headers": [
                {"name": "Content-Type", "value": format!("{mime}; charset=\"UTF-8\"")},
            ],
            "body": {"size": text.len(), "data": b64url_encode(text.as_bytes())},
        })
    }

    fn attachment_part(part_id: &str, attachment: &MockAttachment) -> Value {
        let disposition = if attachment.inline {
            "inline"
        } else {
            "attachment"
        };
        let mut headers = vec![
            json!({"name": "Content-Type", "value": format!("{}; name=\"{}\"", attachment.mime_type, attachment.filename)}),
            json!({"name": "Content-Disposition", "value": format!("{disposition}; filename=\"{}\"", attachment.filename)}),
            json!({"name": "Content-Transfer-Encoding", "value": "base64"}),
        ];
        if let Some(content_id) = &attachment.content_id {
            headers.push(json!({"name": "Content-ID", "value": format!("<{content_id}>")}));
        }
        // Tiny parts are inlined in the payload, like the real API may do.
        let body = if attachment.data.len() <= 128 {
            json!({"size": attachment.data.len(), "data": b64url_encode(&attachment.data)})
        } else {
            json!({"size": attachment.data.len(), "attachmentId": attachment.attachment_id})
        };
        json!({
            "partId": part_id,
            "mimeType": attachment.mime_type,
            "filename": attachment.filename,
            "headers": headers,
            "body": body,
        })
    }

    fn payload_json(&self, message: &MockMessage) -> Value {
        let headers = self.headers_json(message, &[]);
        let has_attachments = !message.attachments.is_empty();
        let prefix = if has_attachments { "0" } else { "" };
        let child = |index: usize| {
            if prefix.is_empty() {
                index.to_string()
            } else {
                format!("{prefix}.{index}")
            }
        };
        let body_part = match (&message.plain, &message.html) {
            (Some(plain), Some(html)) => json!({
                "partId": prefix,
                "mimeType": "multipart/alternative",
                "filename": "",
                "headers": [],
                "body": {"size": 0},
                "parts": [
                    Self::text_part(&child(0), "text/plain", plain),
                    Self::text_part(&child(1), "text/html", html),
                ],
            }),
            (Some(plain), None) => Self::text_part(prefix, "text/plain", plain),
            (None, Some(html)) => Self::text_part(prefix, "text/html", html),
            (None, None) => Self::text_part(prefix, "text/plain", ""),
        };
        let mut payload = if has_attachments {
            let mut parts = vec![body_part];
            for (index, attachment) in message.attachments.iter().enumerate() {
                parts.push(Self::attachment_part(&(index + 1).to_string(), attachment));
            }
            json!({
                "partId": "",
                "mimeType": "multipart/mixed",
                "filename": "",
                "body": {"size": 0},
                "parts": parts,
            })
        } else {
            body_part
        };
        payload["headers"] = match payload["headers"].take() {
            Value::Array(mut own) => {
                let mut all = headers.as_array().cloned().unwrap_or_default();
                all.append(&mut own);
                Value::Array(all)
            }
            _ => headers,
        };
        payload
    }

    /// The message in RFC 5322 form (for `format=raw`).
    pub fn rfc822(&self, message: &MockMessage) -> Vec<u8> {
        use mail_builder::MessageBuilder;
        use mail_builder::headers::address::Address as B;
        let one = |a: &Address| B::new_address(a.name.clone(), a.email.clone());
        let list = |l: &[Address]| B::new_list(l.iter().map(one).collect());
        let strip = |id: &str| id.trim_start_matches('<').trim_end_matches('>').to_owned();
        let mut builder = MessageBuilder::new()
            .from(one(&message.from))
            .subject(message.subject.clone())
            .date(message.internal_date / 1000)
            .message_id(strip(&message.message_id));
        if !message.to.is_empty() {
            builder = builder.to(list(&message.to));
        }
        if !message.cc.is_empty() {
            builder = builder.cc(list(&message.cc));
        }
        if !message.reply_to.is_empty() {
            builder = builder.reply_to(list(&message.reply_to));
        }
        if let Some(in_reply_to) = &message.in_reply_to {
            builder = builder.in_reply_to(strip(in_reply_to));
        }
        if !message.references.is_empty() {
            builder = builder.references(
                message
                    .references
                    .iter()
                    .map(|r| strip(r))
                    .collect::<Vec<_>>(),
            );
        }
        if let Some(plain) = &message.plain {
            builder = builder.text_body(plain.replace('\n', "\r\n"));
        }
        if let Some(html) = &message.html {
            builder = builder.html_body(html.clone());
        }
        for attachment in &message.attachments {
            builder = builder.attachment(
                attachment.mime_type.clone(),
                attachment.filename.clone(),
                attachment.data.clone(),
            );
        }
        builder.write_to_vec().unwrap_or_default()
    }

    /// `format`: "minimal", "metadata", "full" or "raw".
    pub fn message_json(
        &self,
        message: &MockMessage,
        format: &str,
        metadata_headers: &[String],
    ) -> Value {
        let mut value = json!({
            "id": message.id,
            "threadId": message.thread_id,
            "labelIds": message.label_ids,
            "snippet": message.snippet(),
            "historyId": message.history_id.to_string(),
            "internalDate": message.internal_date.to_string(),
            "sizeEstimate": message.size_estimate(),
        });
        match format {
            "minimal" => {}
            "raw" => value["raw"] = json!(b64url_encode(&self.rfc822(message))),
            "metadata" => {
                value["payload"] = json!({
                    "partId": "",
                    "mimeType": if message.attachments.is_empty() { "text/plain" } else { "multipart/mixed" },
                    "headers": self.headers_json(message, metadata_headers),
                });
            }
            _ => value["payload"] = self.payload_json(message),
        }
        value
    }

    pub fn thread_json(
        &self,
        thread_id: &str,
        format: &str,
        metadata_headers: &[String],
    ) -> ApiResult<Value> {
        let ids = self
            .threads
            .get(thread_id)
            .ok_or_else(|| not_found("thread"))?;
        let messages: Vec<&MockMessage> =
            ids.iter().filter_map(|id| self.messages.get(id)).collect();
        let history_id = messages.iter().map(|m| m.history_id).max().unwrap_or(0);
        Ok(json!({
            "id": thread_id,
            "historyId": history_id.to_string(),
            "messages": messages
                .iter()
                .map(|m| self.message_json(m, format, metadata_headers))
                .collect::<Vec<_>>(),
        }))
    }

    pub fn history_json(
        &self,
        start: u64,
        page_token: Option<&str>,
        max_results: usize,
    ) -> ApiResult<Value> {
        if start < self.history_floor {
            return Err(not_found("history"));
        }
        let offset: usize = page_token.and_then(|t| t.parse().ok()).unwrap_or(0);
        let newer: Vec<&HistoryRecord> = self.history.iter().filter(|r| r.id > start).collect();
        let page: Vec<Value> = newer
            .iter()
            .skip(offset)
            .take(max_results)
            .map(|record| {
                let message = json!({
                    "id": record.message_id,
                    "threadId": record.thread_id,
                    "labelIds": record.labels,
                });
                let mut value = json!({
                    "id": record.id.to_string(),
                    "messages": [{"id": record.message_id, "threadId": record.thread_id}],
                });
                match &record.kind {
                    HistoryKind::Added => value["messagesAdded"] = json!([{ "message": message }]),
                    HistoryKind::Deleted => {
                        value["messagesDeleted"] = json!([{ "message": message }])
                    }
                    HistoryKind::LabelsAdded(labels) => {
                        value["labelsAdded"] = json!([{ "message": message, "labelIds": labels }])
                    }
                    HistoryKind::LabelsRemoved(labels) => {
                        value["labelsRemoved"] = json!([{ "message": message, "labelIds": labels }])
                    }
                }
                value
            })
            .collect();
        let mut value = json!({ "historyId": self.history_id.to_string() });
        if !page.is_empty() {
            value["history"] = Value::Array(page);
        }
        if offset + max_results < newer.len() {
            value["nextPageToken"] = json!((offset + max_results).to_string());
        }
        Ok(value)
    }

    // ----- sending and drafts -----------------------------------------------------------

    /// Which thread a new outgoing message belongs to: the requested one if
    /// it exists, else the thread of the message it replies to, else new.
    fn thread_for(&mut self, requested: Option<&str>, parsed: &ParsedRaw) -> ApiResult<String> {
        if let Some(requested) = requested.filter(|t| !t.is_empty()) {
            return if self.threads.contains_key(requested) {
                Ok(requested.to_owned())
            } else {
                Err(not_found("thread"))
            };
        }
        let mut candidates: Vec<&String> = parsed.fields.references.iter().collect();
        if let Some(in_reply_to) = &parsed.fields.in_reply_to {
            candidates.push(in_reply_to);
        }
        let found = self
            .messages
            .values()
            .find(|m| candidates.iter().any(|c| **c == m.message_id))
            .map(|m| m.thread_id.clone());
        Ok(found.unwrap_or_else(|| self.next_id()))
    }

    fn message_from_raw(
        &mut self,
        raw: &[u8],
        thread_id: Option<&str>,
        labels: Vec<String>,
    ) -> ApiResult<MockMessage> {
        let parsed = parse_rfc822(raw).map_err(|e| bad_request(&e.to_string()))?;
        let thread_id = self.thread_for(thread_id, &parsed)?;
        let id = self.next_id();
        let attachments = parsed
            .attachments
            .iter()
            .enumerate()
            .map(|(index, a)| MockAttachment {
                attachment_id: format!("ATT-{id}-{index}"),
                filename: a.meta.filename.clone(),
                mime_type: a.meta.mime_type.clone(),
                data: a.data.clone(),
                content_id: a.meta.content_id.clone(),
                inline: a.meta.inline,
            })
            .collect();
        let me = Address::new(self.name.clone(), self.email.clone());
        Ok(MockMessage {
            id: id.clone(),
            thread_id,
            label_ids: labels,
            internal_date: Timestamp::now().as_millis(),
            history_id: 0,
            from: if parsed.fields.from.email.is_empty() {
                me
            } else {
                parsed.fields.from.clone()
            },
            to: parsed.fields.to.clone(),
            cc: parsed.fields.cc.clone(),
            bcc: parsed.fields.bcc.clone(),
            reply_to: parsed.fields.reply_to.clone(),
            subject: parsed.fields.subject.clone(),
            message_id: parsed
                .fields
                .message_id
                .clone()
                .unwrap_or_else(|| format!("<{id}@mock.rumomail.invalid>")),
            in_reply_to: parsed.fields.in_reply_to.clone(),
            references: parsed.fields.references.clone(),
            plain: parsed.body.plain.clone(),
            html: parsed.body.html.clone(),
            attachments,
            list_unsubscribe: None,
            list_unsubscribe_post: None,
        })
    }

    /// `messages.send`.
    pub fn send(&mut self, raw: &[u8], thread_id: Option<&str>) -> ApiResult<Value> {
        let mut message = self.message_from_raw(raw, thread_id, vec!["SENT".into()])?;
        // Like Gmail: a From that is not the account or one of its verified
        // send-as aliases is rewritten to the account's address.
        if !self.may_send_as(&message.from.email) {
            message.from = Address::new(self.name.clone(), self.email.clone());
        }
        let no_recipients =
            message.to.is_empty() && message.cc.is_empty() && message.bcc.is_empty();
        if no_recipients {
            return Err(bad_request("Recipient address required"));
        }
        // Mail to yourself also arrives.
        let to_self = message
            .to
            .iter()
            .chain(&message.cc)
            .chain(&message.bcc)
            .any(|a| a.same_mailbox(&self.email));
        if to_self {
            message
                .label_ids
                .extend(["INBOX".to_owned(), "UNREAD".to_owned()]);
        }
        let value =
            json!({"id": message.id, "threadId": message.thread_id, "labelIds": message.label_ids});
        self.insert(message, true);
        Ok(value)
    }

    /// Mail arriving from outside (or from another mock mailbox): lands in
    /// the Inbox, unread, threaded by its References/In-Reply-To headers.
    pub fn receive_raw(&mut self, raw: &[u8]) -> ApiResult<(String, String)> {
        let mut message =
            self.message_from_raw(raw, None, vec!["INBOX".into(), "UNREAD".into()])?;
        self.apply_filters(&mut message);
        let ids = (message.id.clone(), message.thread_id.clone());
        self.insert(message, true);
        Ok(ids)
    }

    fn draft_json(&self, draft_id: &str, format: Option<&str>) -> ApiResult<Value> {
        let message_id = self
            .drafts
            .get(draft_id)
            .ok_or_else(|| not_found("draft"))?;
        let message = self
            .messages
            .get(message_id)
            .ok_or_else(|| not_found("draft message"))?;
        let message_value = match format {
            Some(format) => self.message_json(message, format, &[]),
            None => {
                json!({"id": message.id, "threadId": message.thread_id, "labelIds": message.label_ids})
            }
        };
        Ok(json!({"id": draft_id, "message": message_value}))
    }

    pub fn list_drafts(&self) -> Value {
        let drafts: Vec<Value> = self
            .drafts
            .keys()
            .filter_map(|id| self.draft_json(id, None).ok())
            .collect();
        json!({"drafts": drafts, "resultSizeEstimate": self.drafts.len()})
    }

    pub fn get_draft(&self, draft_id: &str, format: &str) -> ApiResult<Value> {
        self.draft_json(draft_id, Some(format))
    }

    pub fn create_draft(&mut self, raw: &[u8], thread_id: Option<&str>) -> ApiResult<Value> {
        let message = self.message_from_raw(raw, thread_id, vec!["DRAFT".into()])?;
        let draft_id = format!("r{}", 7_000_000_000u64 + self.next_draft);
        self.next_draft += 1;
        self.drafts.insert(draft_id.clone(), message.id.clone());
        self.insert(message, true);
        self.draft_json(&draft_id, None)
    }

    /// `drafts.update`: like Gmail, the draft's message is replaced by a new
    /// message (new id) in the same thread.
    pub fn update_draft(
        &mut self,
        draft_id: &str,
        raw: &[u8],
        thread_id: Option<&str>,
    ) -> ApiResult<Value> {
        let old_id = self
            .drafts
            .get(draft_id)
            .cloned()
            .ok_or_else(|| not_found("draft"))?;
        let old_thread = self.messages.get(&old_id).map(|m| m.thread_id.clone());
        let thread = thread_id.map(str::to_owned).or(old_thread);
        let message = self.message_from_raw(raw, thread.as_deref(), vec!["DRAFT".into()])?;
        let new_id = message.id.clone();
        // Insert first so the thread never disappears in between.
        self.insert(message, true);
        self.delete_message(&old_id);
        self.drafts.insert(draft_id.to_owned(), new_id);
        self.draft_json(draft_id, None)
    }

    pub fn delete_draft(&mut self, draft_id: &str) -> ApiResult<()> {
        let message_id = self
            .drafts
            .remove(draft_id)
            .ok_or_else(|| not_found("draft"))?;
        self.delete_message(&message_id);
        Ok(())
    }

    /// `drafts.send`: the draft message becomes a sent message.
    pub fn send_draft(&mut self, draft_id: &str) -> ApiResult<Value> {
        let message_id = self
            .drafts
            .get(draft_id)
            .cloned()
            .ok_or_else(|| not_found("draft"))?;
        let message = self
            .messages
            .get(&message_id)
            .cloned()
            .ok_or_else(|| not_found("draft message"))?;
        let raw = self.rfc822(&message);
        let thread = message.thread_id.clone();
        // Keep the thread alive across the swap.
        let sent = self.send(&raw, Some(&thread))?;
        self.drafts.remove(draft_id);
        self.delete_message(&message_id);
        Ok(sent)
    }

    pub fn attachment(&self, message_id: &str, attachment_id: &str) -> ApiResult<Value> {
        let message = self
            .messages
            .get(message_id)
            .ok_or_else(|| not_found("message"))?;
        let attachment = message
            .attachments
            .iter()
            .find(|a| a.attachment_id == attachment_id)
            .ok_or_else(|| not_found("attachment"))?;
        Ok(json!({"size": attachment.data.len(), "data": b64url_encode(&attachment.data)}))
    }

    pub fn profile_json(&self) -> Value {
        json!({
            "emailAddress": self.email,
            "messagesTotal": self.messages.len(),
            "threadsTotal": self.threads.len(),
            "historyId": self.history_id.to_string(),
        })
    }
}

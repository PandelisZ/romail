//! `users.settings.*`: filters and the vacation responder, and the scope
//! check that guards them.
//!
//! These calls need `gmail.settings.basic`. An account authorised by a build
//! that did not request it holds a grant without the scope; that is detected
//! from the stored token's scope string (no request is made) and, as a
//! safety net, from Google's 403 `insufficientPermissions` answer. Either way
//! the caller gets `Error::MissingScope` and `capabilities()` reports
//! `needs_reauthorization` until the account is re-authorised.

use super::{GmailClient, seg};
use crate::http::{Method, Payload};
use crate::oauth::SCOPE_GMAIL_SETTINGS;
use rumomail_core::account::Capabilities;
use rumomail_core::filters::{
    FilterAction, FilterCriteria, FilterSize, FilterSpec, RemoteFilter, SizeComparison,
    VacationSettings,
};
use rumomail_core::identity::RemoteIdentity;
use rumomail_core::ids::FilterId;
use rumomail_core::{Error, LabelId, Result, Timestamp};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn label_ids(value: &Value) -> Vec<LabelId> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .map(LabelId::new)
        .collect()
}

fn millis(value: &Value) -> Option<Timestamp> {
    match value {
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
    .map(Timestamp)
}

/// Gmail's `Filter` resource -> the contract's shape. `None` without an id.
pub(crate) fn filter_from_json(json: &Value) -> Option<RemoteFilter> {
    let id = json["id"].as_str().filter(|s| !s.is_empty())?;
    let criteria = &json["criteria"];
    let action = &json["action"];
    let size = criteria["size"].as_u64().map(|bytes| FilterSize {
        comparison: match criteria["sizeComparison"].as_str() {
            Some("smaller") => SizeComparison::Smaller,
            _ => SizeComparison::Larger,
        },
        bytes,
    });
    Some(RemoteFilter {
        id: FilterId::new(id),
        spec: FilterSpec {
            criteria: FilterCriteria {
                from: text(&criteria["from"]),
                to: text(&criteria["to"]),
                subject: text(&criteria["subject"]),
                query: text(&criteria["query"]),
                negated_query: text(&criteria["negatedQuery"]),
                has_attachment: criteria["hasAttachment"].as_bool().unwrap_or(false),
                exclude_chats: criteria["excludeChats"].as_bool().unwrap_or(false),
                size,
            },
            action: FilterAction {
                add_label_ids: label_ids(&action["addLabelIds"]),
                remove_label_ids: label_ids(&action["removeLabelIds"]),
                forward: text(&action["forward"]),
            },
        },
    })
}

/// The request body of `settings.filters.create`. Absent fields are left out
/// (Gmail treats an empty string as a criterion that matches nothing).
pub(crate) fn filter_body(spec: &FilterSpec) -> Value {
    let mut criteria = serde_json::Map::new();
    let c = &spec.criteria;
    let mut put = |key: &str, value: &Option<String>| {
        if let Some(v) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            criteria.insert(key.to_owned(), json!(v));
        }
    };
    put("from", &c.from);
    put("to", &c.to);
    put("subject", &c.subject);
    put("query", &c.query);
    put("negatedQuery", &c.negated_query);
    if c.has_attachment {
        criteria.insert("hasAttachment".into(), json!(true));
    }
    if c.exclude_chats {
        criteria.insert("excludeChats".into(), json!(true));
    }
    if let Some(size) = c.size {
        criteria.insert("size".into(), json!(size.bytes));
        criteria.insert(
            "sizeComparison".into(),
            json!(match size.comparison {
                SizeComparison::Larger => "larger",
                SizeComparison::Smaller => "smaller",
            }),
        );
    }
    let mut action = serde_json::Map::new();
    let ids =
        |ids: &[LabelId]| -> Vec<String> { ids.iter().map(|id| id.as_str().to_owned()).collect() };
    if !spec.action.add_label_ids.is_empty() {
        action.insert("addLabelIds".into(), json!(ids(&spec.action.add_label_ids)));
    }
    if !spec.action.remove_label_ids.is_empty() {
        action.insert(
            "removeLabelIds".into(),
            json!(ids(&spec.action.remove_label_ids)),
        );
    }
    if let Some(forward) = &spec.action.forward {
        action.insert("forward".into(), json!(forward));
    }
    json!({"criteria": criteria, "action": action})
}

/// Whether two specs describe the same filter as far as Gmail is concerned
/// (blank strings are absent, label order does not matter).
pub(crate) fn same_filter(a: &FilterSpec, b: &FilterSpec) -> bool {
    fn canonical(spec: &FilterSpec) -> Value {
        let mut body = filter_body(spec);
        for key in ["addLabelIds", "removeLabelIds"] {
            if let Some(list) = body["action"][key].as_array_mut() {
                list.sort_by(|x, y| x.as_str().cmp(&y.as_str()));
            }
        }
        body
    }
    canonical(a) == canonical(b)
}

/// Very small HTML-to-text for a vacation response written elsewhere as
/// HTML only: tags dropped, the common entities decoded.
fn html_to_text(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    let mut tag = String::new();
    for c in html.chars() {
        match c {
            '<' => {
                in_tag = true;
                tag.clear();
            }
            '>' if in_tag => {
                in_tag = false;
                let name = tag
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_ascii_lowercase();
                if matches!(name.as_str(), "br" | "p" | "div" | "li" | "tr")
                    && !out.ends_with('\n')
                    && !out.is_empty()
                {
                    out.push('\n');
                }
            }
            _ if in_tag => tag.push(c),
            _ => out.push(c),
        }
    }
    crate::mime::parse::decode_entities(&out).trim().to_owned()
}

pub(crate) fn vacation_from_json(json: &Value) -> VacationSettings {
    let body = match text(&json["responseBodyPlainText"]) {
        Some(plain) => plain.replace("\r\n", "\n"),
        None => json["responseBodyHtml"]
            .as_str()
            .map(html_to_text)
            .unwrap_or_default(),
    };
    VacationSettings {
        enabled: json["enableAutoReply"].as_bool().unwrap_or(false),
        subject: json["responseSubject"].as_str().unwrap_or("").to_owned(),
        body,
        contacts_only: json["restrictToContacts"].as_bool().unwrap_or(false),
        domain_only: json["restrictToDomain"].as_bool().unwrap_or(false),
        start: millis(&json["startTime"]),
        end: millis(&json["endTime"]),
    }
}

pub(crate) fn vacation_body(settings: &VacationSettings) -> Value {
    let mut body = json!({
        "enableAutoReply": settings.enabled,
        "responseSubject": settings.subject,
        "responseBodyPlainText": settings.body.replace("\r\n", "\n"),
        "restrictToContacts": settings.contacts_only,
        "restrictToDomain": settings.domain_only,
    });
    // int64 fields travel as decimal strings.
    if let Some(start) = settings.start {
        body["startTime"] = json!(start.as_millis().to_string());
    }
    if let Some(end) = settings.end {
        body["endTime"] = json!(end.as_millis().to_string());
    }
    body
}

/// Gmail's `SendAs` resource -> a [`RemoteIdentity`]. `None` without an
/// address.
pub(crate) fn send_as_from_json(json: &Value) -> Option<RemoteIdentity> {
    let email = text(&json["sendAsEmail"])?;
    Some(RemoteIdentity {
        email: email.to_lowercase(),
        name: text(&json["displayName"]).unwrap_or_default(),
        reply_to: text(&json["replyToAddress"]),
        is_primary: json["isPrimary"].as_bool().unwrap_or(false),
        is_default: json["isDefault"].as_bool().unwrap_or(false),
        // Only "pending" means Gmail would not send as it yet; the primary
        // address and aliases of the account's own domain have no status.
        verified: json["verificationStatus"].as_str() != Some("pending"),
    })
}

impl GmailClient {
    /// `users.settings.sendAs.list`. Unlike the other settings calls this
    /// one only needs `gmail.modify` (or `gmail.readonly` /
    /// `gmail.settings.basic`), which every RumoMail grant has had, so no
    /// re-consent is ever needed for it.
    pub(crate) fn send_as_list(&self) -> Result<Vec<RemoteIdentity>> {
        let json = self.get("/settings/sendAs", 1)?;
        Ok(json["sendAs"]
            .as_array()
            .map(|list| list.iter().filter_map(send_as_from_json).collect())
            .unwrap_or_default())
    }

    /// Whether the stored grant includes `gmail.settings.basic`.
    ///
    /// `false` when the token's scope string is known and lacks it, or when
    /// Google has refused a settings call for that reason. An unknown scope
    /// string (very old token files) counts as granted: the first settings
    /// call then finds out.
    pub fn has_settings_scope(&self) -> bool {
        if self.settings_denied.load(Ordering::SeqCst) {
            return false;
        }
        match self.tokens.granted_scope() {
            Some(scope) if !scope.trim().is_empty() => {
                scope.split_whitespace().any(|s| s == SCOPE_GMAIL_SETTINGS)
            }
            _ => true,
        }
    }

    pub(crate) fn scoped_capabilities(&self) -> Capabilities {
        if self.has_settings_scope() {
            Capabilities::gmail_api()
        } else {
            Capabilities::gmail_api_without_settings()
        }
    }

    /// Run a `users.settings.*` call with the scope rules applied.
    fn settings_call<T>(&self, call: impl FnOnce() -> Result<T>) -> Result<T> {
        if !self.has_settings_scope() {
            return Err(Error::MissingScope(SCOPE_GMAIL_SETTINGS.to_owned()));
        }
        match call() {
            Err(Error::Http {
                status: 403,
                message,
            }) if message.to_ascii_lowercase().contains("insufficient") => {
                self.settings_denied.store(true, Ordering::SeqCst);
                Err(Error::MissingScope(SCOPE_GMAIL_SETTINGS.to_owned()))
            }
            other => other,
        }
    }

    pub(crate) fn filters_list(&self) -> Result<Vec<RemoteFilter>> {
        self.settings_call(|| {
            let json = self.get("/settings/filters", 1)?;
            Ok(json["filter"]
                .as_array()
                .map(|list| list.iter().filter_map(filter_from_json).collect())
                .unwrap_or_default())
        })
    }

    pub(crate) fn filter_create(&self, spec: &FilterSpec) -> Result<RemoteFilter> {
        self.settings_call(|| {
            match self.post("/settings/filters", &filter_body(spec), 5) {
                Ok(json) => filter_from_json(&json)
                    .ok_or_else(|| Error::Invalid("filter response without an id".into())),
                // An identical filter exists (made elsewhere, or by an
                // earlier attempt whose answer was lost): adopt it, so a
                // replayed create is idempotent.
                Err(Error::Http {
                    status: 400,
                    message,
                }) if message.to_ascii_lowercase().contains("already exists") => self
                    .get("/settings/filters", 1)?["filter"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(filter_from_json)
                    .find(|existing| same_filter(&existing.spec, spec))
                    .ok_or(Error::Http {
                        status: 400,
                        message,
                    }),
                Err(e) => Err(e),
            }
        })
    }

    pub(crate) fn filter_delete(&self, id: &FilterId) -> Result<()> {
        self.settings_call(|| {
            match self.request(
                Method::Delete,
                &format!("{}/settings/filters/{}", self.base, seg(id.as_str())),
                Payload::None,
                5,
            ) {
                Ok(_) | Err(Error::NotFound(_)) => Ok(()),
                Err(e) => Err(e),
            }
        })
    }

    pub(crate) fn vacation_get(&self) -> Result<VacationSettings> {
        self.settings_call(|| Ok(vacation_from_json(&self.get("/settings/vacation", 1)?)))
    }

    pub(crate) fn vacation_set(&self, settings: &VacationSettings) -> Result<VacationSettings> {
        self.settings_call(|| {
            let json = self.request(
                Method::Put,
                &format!("{}/settings/vacation", self.base),
                Payload::Json(&vacation_body(settings)),
                5,
            )?;
            Ok(vacation_from_json(&json))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_round_trip_through_gmail_json() {
        let spec = FilterSpec {
            criteria: FilterCriteria {
                from: Some("news@example.com".into()),
                subject: Some("  ".into()),
                has_attachment: true,
                size: Some(FilterSize {
                    comparison: SizeComparison::Smaller,
                    bytes: 4096,
                }),
                ..FilterCriteria::default()
            },
            action: FilterAction {
                add_label_ids: vec![LabelId::new("Label_2"), LabelId::new("STARRED")],
                remove_label_ids: vec![LabelId::new("INBOX")],
                forward: None,
            },
        };
        let body = filter_body(&spec);
        assert_eq!(body["criteria"]["from"], "news@example.com");
        assert!(
            body["criteria"].get("subject").is_none(),
            "blank criteria are left out"
        );
        assert_eq!(body["criteria"]["sizeComparison"], "smaller");
        let mut resource = body.clone();
        resource["id"] = json!("F1");
        let parsed = filter_from_json(&resource).unwrap();
        assert_eq!(parsed.id.as_str(), "F1");
        assert_eq!(parsed.spec.criteria.subject, None);
        assert!(same_filter(&parsed.spec, &spec));
        // Label order is irrelevant; a different action is a different filter.
        let mut reordered = spec.clone();
        reordered.action.add_label_ids.reverse();
        assert!(same_filter(&reordered, &spec));
        reordered.action.remove_label_ids.clear();
        assert!(!same_filter(&reordered, &spec));
        assert!(filter_from_json(&json!({"criteria": {}})).is_none());
    }

    #[test]
    fn vacation_settings_map_both_ways() {
        let settings = VacationSettings {
            enabled: true,
            subject: "Away".into(),
            body: "Back on Monday.\nAda".into(),
            contacts_only: true,
            domain_only: false,
            start: Some(Timestamp(1_700_000_000_000)),
            end: Some(Timestamp(1_700_600_000_000)),
        };
        let body = vacation_body(&settings);
        assert_eq!(body["startTime"], "1700000000000");
        assert_eq!(vacation_from_json(&body), settings);
        // An HTML-only response written elsewhere is shown as text.
        let html = json!({
            "enableAutoReply": true,
            "responseSubject": "Out",
            "responseBodyHtml": "<div>Out &amp; about<br>until <b>May</b></div>",
            "startTime": 5,
        });
        let parsed = vacation_from_json(&html);
        assert_eq!(parsed.body, "Out & about\nuntil May");
        assert_eq!(parsed.start, Some(Timestamp(5)));
        assert_eq!(parsed.end, None);
    }
}

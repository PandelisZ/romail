//! Gmail filters and unsubscribe.
//!
//! Filters exist only on accounts whose backend has them (Gmail API with
//! the settings scope); for any other account the tools answer with the
//! same sentence the app shows, before anything is asked of the user.
//!
//! `unsubscribe` contacts a third party named by the mail itself. The
//! service contract makes that an explicit user action, so over MCP it is
//! always confirmed in the app (see `catalog::always_asks`), and what the
//! user is shown is where the request goes, taken from the stored headers
//! and never from anything the client says.

use super::{
    Confirm, Ctx, LabelIndex, OneOrMany, Output, Plan, ToolError, ToolResult, address, detail, iso,
    parse, put, require_feature, resolve_account, single_line, system_label_id, truncate_chars,
};
use rumomail_core::account::Feature;
use rumomail_core::cancel::CancelToken;
use rumomail_core::filters::{
    Filter, FilterAction, FilterCriteria, FilterSize, FilterSpec, SizeComparison,
};
use rumomail_core::ids::{AccountId, FilterId, LabelId, MessageId, ThreadKey};
use rumomail_core::model::{Account, LabelKind, system_labels};
use rumomail_core::unsubscribe::{UnsubscribeMethod, UnsubscribeOutcome};
use serde::Deserialize;
use serde_json::{Map, Value, json};

/// Longest accepted criterion (Gmail's own limit on a query is far below
/// its request limit; this only keeps nonsense out).
const MAX_CRITERION_CHARS: usize = 1500;
const MAX_FILTER_LABELS: usize = 20;

// ---------------------------------------------------------------------------
// Describing a filter
// ---------------------------------------------------------------------------

fn criteria_lines(c: &FilterCriteria) -> Vec<String> {
    let mut out = Vec::new();
    let mut text = |label: &str, value: &Option<String>| {
        if let Some(v) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            out.push(format!("{label}: {v}"));
        }
    };
    text("from", &c.from);
    text("to", &c.to);
    text("subject contains", &c.subject);
    text("has the words", &c.query);
    text("does not have", &c.negated_query);
    if c.has_attachment {
        out.push("has an attachment".into());
    }
    if c.exclude_chats {
        out.push("excluding chats".into());
    }
    if let Some(size) = c.size {
        out.push(format!(
            "{} than {} bytes",
            match size.comparison {
                SizeComparison::Larger => "larger",
                SizeComparison::Smaller => "smaller",
            },
            size.bytes
        ));
    }
    out
}

/// What the filter does to matching mail, in the words Gmail's own filter
/// form uses.
fn action_lines(index: &LabelIndex, account: AccountId, a: &FilterAction) -> Vec<String> {
    use system_labels::*;
    let mut out = Vec::new();
    for id in &a.add_label_ids {
        out.push(match id.as_str() {
            TRASH => "delete it (move to Trash)".to_owned(),
            STARRED => "star it".to_owned(),
            IMPORTANT => "always mark it as important".to_owned(),
            _ => format!("apply the label \"{}\"", index.display(account, id)),
        });
    }
    for id in &a.remove_label_ids {
        out.push(match id.as_str() {
            INBOX => "skip the Inbox (archive it)".to_owned(),
            UNREAD => "mark it as read".to_owned(),
            SPAM => "never send it to Spam".to_owned(),
            IMPORTANT => "never mark it as important".to_owned(),
            _ => format!("remove the label \"{}\"", index.display(account, id)),
        });
    }
    if let Some(to) = a.forward.as_deref() {
        out.push(format!("forward it to {to}"));
    }
    out
}

fn filter_json(index: &LabelIndex, account: &Account, id: &FilterId, spec: &FilterSpec) -> Value {
    let c = &spec.criteria;
    let mut criteria = Map::new();
    put(&mut criteria, "from", json!(c.from));
    put(&mut criteria, "to", json!(c.to));
    put(&mut criteria, "subject", json!(c.subject));
    put(&mut criteria, "query", json!(c.query));
    put(&mut criteria, "negated_query", json!(c.negated_query));
    put(&mut criteria, "has_attachment", json!(c.has_attachment));
    put(&mut criteria, "exclude_chats", json!(c.exclude_chats));
    if let Some(size) = c.size {
        let key = match size.comparison {
            SizeComparison::Larger => "larger_than_bytes",
            SizeComparison::Smaller => "smaller_than_bytes",
        };
        criteria.insert(key.into(), json!(size.bytes));
    }
    let names = |ids: &[LabelId]| -> Value {
        Value::Array(
            ids.iter()
                .map(|id| Value::String(index.display(account.id, id)))
                .collect(),
        )
    };
    let mut action = Map::new();
    put(&mut action, "add_labels", names(&spec.action.add_label_ids));
    put(
        &mut action,
        "remove_labels",
        names(&spec.action.remove_label_ids),
    );
    put(&mut action, "forward_to", json!(spec.action.forward));
    let mut m = Map::new();
    m.insert("filter_id".into(), json!(id));
    m.insert("account".into(), json!(account.email));
    m.insert("criteria".into(), Value::Object(criteria));
    m.insert("action".into(), Value::Object(action));
    m.insert(
        "does".into(),
        json!(action_lines(index, account.id, &spec.action)),
    );
    put(&mut m, "blocks_sender", json!(spec.blocked_sender()));
    put(&mut m, "pending", json!(id.as_str().starts_with("local:")));
    Value::Object(m)
}

fn filter_details(
    index: &LabelIndex,
    account: &Account,
    spec: &FilterSpec,
) -> Vec<rumomail_core::mcp::ConfirmationDetail> {
    vec![
        detail("Account", account.email.clone()),
        detail(
            "Mail that matches",
            criteria_lines(&spec.criteria).join("\n"),
        ),
        detail(
            "Will",
            action_lines(index, account.id, &spec.action).join("\n"),
        ),
        detail(
            "Applies to",
            "mail that arrives from now on; existing conversations are not touched",
        ),
    ]
}

// ---------------------------------------------------------------------------
// list_filters
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListFiltersArgs {
    account: Option<String>,
}

pub(super) fn list_filters(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: ListFiltersArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    require_feature(ctx, &account, Feature::ServerFilters)?;
    Ok(Plan {
        account: Some(account.id),
        audit: String::new(),
        confirm: None,
        run: Box::new(move |ctx| {
            let index = LabelIndex::load(ctx, std::slice::from_ref(&account))?;
            let filters: Vec<Value> = ctx
                .store
                .list_filters(account.id)?
                .iter()
                .map(|f| filter_json(&index, &account, &f.id, &f.spec))
                .collect();
            Ok(Output::trusted(json!({
                "account": account.email,
                "filters": filters,
                "note": "As last downloaded from Gmail by RumoMail. Filters act on new mail only.",
            })))
        }),
    })
}

// ---------------------------------------------------------------------------
// create_filter
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateFilterArgs {
    account: Option<String>,
    from: Option<String>,
    to: Option<String>,
    subject: Option<String>,
    query: Option<String>,
    negated_query: Option<String>,
    #[serde(default)]
    has_attachment: bool,
    #[serde(default)]
    exclude_chats: bool,
    larger_than_bytes: Option<u64>,
    smaller_than_bytes: Option<u64>,
    #[serde(default)]
    add_labels: OneOrMany,
    #[serde(default)]
    archive: bool,
    #[serde(default)]
    mark_read: bool,
    #[serde(default)]
    star: bool,
    #[serde(default)]
    trash: bool,
    #[serde(default)]
    never_spam: bool,
    mark_important: Option<bool>,
}

fn criterion(what: &str, value: Option<String>) -> ToolResult<Option<String>> {
    match value {
        None => Ok(None),
        Some(v) => {
            let v = single_line(what, &v, MAX_CRITERION_CHARS)?;
            Ok((!v.is_empty()).then_some(v))
        }
    }
}

fn push_unique(list: &mut Vec<LabelId>, id: &str) {
    if !list.iter().any(|l| l.as_str() == id) {
        list.push(LabelId::new(id));
    }
}

pub(super) fn create_filter(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    use system_labels::*;
    let a: CreateFilterArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    require_feature(ctx, &account, Feature::ServerFilters)?;
    let size = match (a.larger_than_bytes, a.smaller_than_bytes) {
        (Some(_), Some(_)) => {
            return Err(ToolError::invalid(
                "pass at most one of larger_than_bytes / smaller_than_bytes",
            ));
        }
        (Some(bytes), None) => Some(FilterSize {
            comparison: SizeComparison::Larger,
            bytes,
        }),
        (None, Some(bytes)) => Some(FilterSize {
            comparison: SizeComparison::Smaller,
            bytes,
        }),
        (None, None) => None,
    };
    let criteria = FilterCriteria {
        from: criterion("from", a.from)?,
        to: criterion("to", a.to)?,
        subject: criterion("subject", a.subject)?,
        query: criterion("query", a.query)?,
        negated_query: criterion("negated_query", a.negated_query)?,
        has_attachment: a.has_attachment,
        exclude_chats: a.exclude_chats,
        size,
    };

    let index = LabelIndex::load(ctx, std::slice::from_ref(&account))?;
    let labels = a.add_labels.into_vec();
    if labels.len() > MAX_FILTER_LABELS {
        return Err(ToolError::invalid(format!(
            "too many labels (max {MAX_FILTER_LABELS})"
        )));
    }
    let mut action = FilterAction::default();
    for spec in &labels {
        let unknown = || {
            ToolError::invalid(format!(
                "unknown label \"{}\" (see list_labels; create it with create_label)",
                truncate_chars(spec.trim(), 80)
            ))
        };
        let id: String = match index.find(account.id, spec) {
            Some(l) => l.id.as_str().to_owned(),
            None => system_label_id(spec).ok_or_else(unknown)?.to_owned(),
        };
        let is_user = index
            .find(account.id, spec)
            .is_some_and(|l| l.kind == LabelKind::User);
        let allowed = is_user
            || matches!(
                id.as_str(),
                CATEGORY_PERSONAL
                    | CATEGORY_SOCIAL
                    | CATEGORY_PROMOTIONS
                    | CATEGORY_UPDATES
                    | CATEGORY_FORUMS
            );
        if !allowed {
            return Err(ToolError::invalid(format!(
                "\"{}\" cannot be given in add_labels: use a user label or a category, and the archive / mark_read / star / trash / never_spam / mark_important switches for the rest",
                truncate_chars(spec.trim(), 80)
            )));
        }
        push_unique(&mut action.add_label_ids, &id);
    }
    if a.star {
        push_unique(&mut action.add_label_ids, STARRED);
    }
    if a.trash {
        push_unique(&mut action.add_label_ids, TRASH);
    }
    match a.mark_important {
        Some(true) => push_unique(&mut action.add_label_ids, IMPORTANT),
        Some(false) => push_unique(&mut action.remove_label_ids, IMPORTANT),
        None => {}
    }
    if a.archive {
        push_unique(&mut action.remove_label_ids, INBOX);
    }
    if a.mark_read {
        push_unique(&mut action.remove_label_ids, UNREAD);
    }
    if a.never_spam {
        push_unique(&mut action.remove_label_ids, SPAM);
    }
    let spec = FilterSpec { criteria, action };
    spec.validate()?;

    let matches = criteria_lines(&spec.criteria).join(", ");
    let confirm = Confirm {
        summary: format!(
            "Create a Gmail filter in {} for mail where {}",
            account.label(),
            truncate_chars(&matches, 120)
        ),
        details: filter_details(&index, &account, &spec),
        binding: serde_json::to_value(&spec).unwrap_or(Value::Null),
    };
    Ok(Plan {
        account: Some(account.id),
        audit: format!(
            "match=[{}] do=[{}]",
            truncate_chars(&matches, 120),
            truncate_chars(
                &action_lines(&index, account.id, &spec.action).join(", "),
                120
            )
        ),
        confirm: Some(confirm),
        run: Box::new(move |ctx| {
            let filter = ctx.service.create_filter(account.id, &spec)?;
            Ok(Output::trusted(json!({
                "status": "created",
                "filter": filter_json(&index, &account, &filter.id, &filter.spec),
                "note": "Queued in RumoMail's outbox; Gmail assigns the final filter_id once it is uploaded (see list_filters). It acts on new mail only.",
            })))
        }),
    })
}

// ---------------------------------------------------------------------------
// delete_filter
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteFilterArgs {
    account: Option<String>,
    filter_id: String,
}

pub(super) fn delete_filter(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: DeleteFilterArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    require_feature(ctx, &account, Feature::ServerFilters)?;
    let wanted = single_line("filter_id", &a.filter_id, 256)?;
    let filter: Filter = ctx
        .store
        .list_filters(account.id)?
        .into_iter()
        .find(|f| f.id.as_str() == wanted)
        .ok_or_else(|| {
            ToolError::invalid(format!(
                "unknown filter \"{}\" in this account (see list_filters)",
                truncate_chars(&wanted, 80)
            ))
        })?;
    let index = LabelIndex::load(ctx, std::slice::from_ref(&account))?;
    let matches = criteria_lines(&filter.spec.criteria).join(", ");
    let mut details = filter_details(&index, &account, &filter.spec);
    // The last row of the shared description is about creating one.
    details.pop();
    if let Some(sender) = filter.spec.blocked_sender() {
        details.push(detail(
            "Blocked sender",
            format!(
                "{sender} stays blocked in RumoMail on this Mac; only the Gmail filter is removed"
            ),
        ));
    }
    let confirm = Confirm {
        summary: format!(
            "Delete the Gmail filter in {} for mail where {}",
            account.label(),
            truncate_chars(&matches, 120)
        ),
        details,
        // The approval is for this filter as it is now.
        binding: json!({
            "filter_id": filter.id,
            "spec": serde_json::to_value(&filter.spec).unwrap_or(Value::Null),
        }),
    };
    Ok(Plan {
        account: Some(account.id),
        audit: format!(
            "filter={} match=[{}]",
            filter.id,
            truncate_chars(&matches, 120)
        ),
        confirm: Some(confirm),
        run: Box::new(move |ctx| {
            ctx.service.delete_filter(account.id, &filter.id)?;
            Ok(Output::trusted(json!({
                "status": "deleted",
                "account": account.email,
                "filter_id": filter.id,
            })))
        }),
    })
}

// ---------------------------------------------------------------------------
// unsubscribe
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnsubscribeArgs {
    account: Option<String>,
    message_id: String,
}

/// `"one_click"`, `"mail"` or `"page"`: how a message can be unsubscribed
/// from, for the read tools.
pub(super) fn method_name(method: &UnsubscribeMethod) -> &'static str {
    match method {
        UnsubscribeMethod::OneClick { .. } => "one_click",
        UnsubscribeMethod::Mail { .. } => "mail",
        UnsubscribeMethod::OpenPage { .. } => "page",
    }
}

pub(super) fn unsubscribe(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: UnsubscribeArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let id = single_line("message_id", &a.message_id, 256)?;
    let message = ctx
        .store
        .get_message(account.id, &MessageId::new(id.clone()))?
        .ok_or_else(|| ToolError::invalid(format!("unknown message \"{id}\" in this account")))?;
    let method = message
        .unsubscribe
        .as_ref()
        .and_then(|info| info.method())
        .ok_or_else(|| {
            ToolError::invalid(
                "this message offers no way to unsubscribe (it has no usable List-Unsubscribe header)",
            )
        })?;
    let destination = method.destination().to_owned();
    let how = match &method {
        UnsubscribeMethod::OneClick { .. } => format!(
            "one request to {destination} (the sender's one-click unsubscribe address; no cookies or account details are sent)"
        ),
        UnsubscribeMethod::Mail { .. } => format!(
            "an unsubscribe e-mail from {} to {destination}",
            account.email
        ),
        // Nothing can be done from here: the page has to be used by a
        // person, and the link is the sender's to choose. Do not ask the
        // user to approve a call that would do nothing.
        UnsubscribeMethod::OpenPage { .. } => {
            return Err(ToolError::Failed(format!(
                "This sender only offers an unsubscribe web page ({destination}), which RumoMail does not open on an agent's behalf. The user can use the Unsubscribe button on the message in RumoMail."
            )));
        }
    };
    let confirm = Confirm {
        summary: format!(
            "Unsubscribe {} from mail sent by {}",
            account.email,
            truncate_chars(&address(&message.from), 80)
        ),
        details: vec![
            detail("Account", account.email.clone()),
            detail("Sender", address(&message.from)),
            detail("Message", truncate_chars(message.subject.trim(), 200)),
            detail("Received", iso(message.date)),
            detail("This sends", how),
        ],
        // Bound to what the message offers: if a re-sync changes the stored
        // headers the approval no longer fits.
        binding: serde_json::to_value(&message.unsubscribe).unwrap_or(Value::Null),
    };
    let name = method_name(&method);
    Ok(Plan {
        account: Some(account.id),
        audit: format!(
            "message={} method={name} to={}",
            message.id,
            truncate_chars(&destination, 100)
        ),
        confirm: Some(confirm),
        run: Box::new(move |ctx| {
            let key = ThreadKey::new(account.id, message.thread_id.clone());
            let outcome = ctx
                .service
                .unsubscribe(&key, &message.id, &CancelToken::new())?;
            Ok(match outcome {
                UnsubscribeOutcome::Requested => Output::trusted(json!({
                    "status": "unsubscribed",
                    "method": "one_click",
                    "note": "The sender accepted the unsubscribe request.",
                })),
                UnsubscribeOutcome::MailQueued => Output::trusted(json!({
                    "status": "mail_queued",
                    "method": "mail",
                    "note": "An unsubscribe message is in RumoMail's outbox and leaves after the undo-send window.",
                })),
                // The service fell back to the page after all. The link is
                // text from the mail.
                UnsubscribeOutcome::OpenPage { url } => Output::untrusted(json!({
                    "status": "needs_browser",
                    "method": "page",
                    "url": url,
                    "note": "Nothing was sent. The sender only offers this web page; the user has to open it themselves.",
                })),
            })
        }),
    })
}

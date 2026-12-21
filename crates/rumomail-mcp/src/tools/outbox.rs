//! The outbox over MCP: what is waiting or has failed, retrying a failure,
//! and "send later".
//!
//! Reads come from `MailStore::list_mutations`; every change goes through
//! `MailService` (`retry_mutation`, `schedule_send`,
//! `cancel_scheduled_send`), exactly as the app's Outbox view does.

use super::write::{draft_audit, draft_codes, draft_confirmation, require_recipients};
use super::{
    Confirm, Ctx, Cursor, Output, Plan, ToolError, ToolResult, account_ref, addresses, clamp_limit,
    detail, find_draft, iso, parse, parse_time, put, resolve_account, resolve_scope,
    truncate_chars,
};
use crate::redact::hide;
use rumomail_core::ids::MutationId;
use rumomail_core::model::Account;
use rumomail_core::mutation::{Mutation, PendingMutation};
use rumomail_core::query::AccountScope;
use rumomail_core::service::validate_send_time;
use rumomail_core::time::Timestamp;
use serde::Deserialize;
use serde_json::{Map, Value, json};

const DEFAULT_ENTRIES: u32 = 50;
const MAX_ENTRIES: u32 = 100;
/// Server error text is kept short: it is for telling failures apart, not
/// for reading.
const MAX_ERROR_CHARS: usize = 300;

// ---------------------------------------------------------------------------
// list_outbox
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListOutboxArgs {
    account: Option<String>,
    #[serde(default)]
    failed_only: bool,
    limit: Option<u32>,
    cursor: Option<String>,
}

fn state_name(entry: &PendingMutation) -> &'static str {
    match (&entry.mutation, entry.is_failed()) {
        (_, true) => "failed",
        (Mutation::SendScheduled { .. }, false) => "scheduled",
        (_, false) => "pending",
    }
}

fn entry_json(ctx: &Ctx, accounts: &[Account], entry: &PendingMutation) -> Value {
    let mut m = Map::new();
    m.insert("mutation_id".into(), json!(entry.id.0));
    m.insert("account".into(), account_ref(accounts, entry.account_id));
    m.insert("kind".into(), json!(entry.mutation.kind()));
    m.insert("what".into(), json!(entry.mutation.title()));
    m.insert("state".into(), json!(state_name(entry)));
    m.insert("created_at".into(), json!(iso(entry.created_at)));
    put(&mut m, "attempts", json!(entry.attempts));
    match entry.mutation.sends_at() {
        // A send that has not failed leaves at its time (the end of the
        // undo window, or the scheduled time).
        Some(_) if !entry.is_failed() => {
            let at = match &entry.mutation {
                Mutation::SendScheduled { send_at, .. } => *send_at,
                _ => entry.next_attempt_at,
            };
            m.insert("sends_at".into(), json!(iso(at)));
        }
        Some(_) => {}
        None if !entry.is_failed() && entry.attempts > 0 => {
            m.insert("next_attempt_at".into(), json!(iso(entry.next_attempt_at)));
        }
        None => {}
    }
    put(
        &mut m,
        "error",
        json!(
            entry
                .last_error
                .as_deref()
                .map(|e| truncate_chars(e.trim(), MAX_ERROR_CHARS))
        ),
    );
    put(&mut m, "thread_ids", json!(entry.mutation.thread_ids()));
    if let Some(draft_id) = entry.mutation.draft_id() {
        m.insert("draft_id".into(), json!(draft_id));
        // For mail that is to leave: to whom and under which subject. Never
        // the body.
        if entry.mutation.is_send()
            && let Ok(Some(draft)) = ctx.store.get_draft(entry.account_id, draft_id)
        {
            let codes = draft_codes(ctx, &draft);
            put(&mut m, "to", addresses(&draft.to));
            put(&mut m, "cc", addresses(&draft.cc));
            put(&mut m, "bcc", addresses(&draft.bcc));
            m.insert("subject".into(), json!(hide(&draft.subject, &codes)));
            put(&mut m, "one_time_code_hidden", json!(!codes.is_empty()));
        }
    }
    put(&mut m, "can_retry", json!(entry.is_failed()));
    Value::Object(m)
}

pub(super) fn list_outbox(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: ListOutboxArgs = parse(args)?;
    let (scope, _) = resolve_scope(ctx, a.account.as_deref())?;
    let limit = clamp_limit(a.limit, DEFAULT_ENTRIES, MAX_ENTRIES) as usize;
    let offset = Cursor::offset(a.cursor.as_deref())? as usize;
    let failed_only = a.failed_only;
    Ok(Plan {
        account: match scope {
            AccountScope::One(id) => Some(id),
            AccountScope::All => None,
        },
        audit: format!(
            "limit={limit} offset={offset}{}",
            if failed_only { " failed_only" } else { "" }
        ),
        confirm: None,
        run: Box::new(move |ctx| {
            let accounts = ctx.store.list_accounts()?;
            let entries: Vec<PendingMutation> = ctx
                .store
                .list_mutations(scope)?
                .into_iter()
                .filter(|e| !failed_only || e.is_failed())
                .collect();
            let failed = entries.iter().filter(|e| e.is_failed()).count();
            let total = entries.len();
            let page: Vec<Value> = entries
                .iter()
                .skip(offset)
                .take(limit)
                .map(|e| entry_json(ctx, &accounts, e))
                .collect();
            let end = offset + page.len();
            let mut out = Map::new();
            out.insert("entries".into(), Value::Array(page));
            out.insert("total".into(), json!(total));
            out.insert("failed".into(), json!(failed));
            if end < total {
                out.insert(
                    "next_cursor".into(),
                    json!(Cursor::Offset(end as u64).encode()),
                );
            }
            // Subjects, recipients and server error text.
            Ok(Output::untrusted(Value::Object(out)))
        }),
    })
}

// ---------------------------------------------------------------------------
// retry_mutation
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetryArgs {
    mutation_id: i64,
}

pub(super) fn retry_mutation(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: RetryArgs = parse(args)?;
    let id = MutationId(a.mutation_id);
    let entry = ctx.store.get_mutation(id)?.ok_or_else(|| {
        ToolError::invalid(format!(
            "unknown outbox entry {id} (see list_outbox; it may have been sent, retried or dismissed)"
        ))
    })?;
    if !entry.is_failed() {
        return Err(ToolError::invalid(format!(
            "outbox entry {id} has not failed: RumoMail is still working on it, there is nothing to retry"
        )));
    }
    let what = entry.mutation.title();
    // Retrying a failed send makes mail leave, at once and without an undo
    // window: that is a send, and is confirmed like one.
    let confirm = if entry.mutation.is_send() {
        let account = ctx
            .store
            .get_account(entry.account_id)?
            .ok_or_else(|| ToolError::invalid("the entry's account no longer exists"))?;
        let draft = entry
            .mutation
            .draft_id()
            .map(|draft_id| ctx.store.get_draft(entry.account_id, draft_id))
            .transpose()?
            .flatten();
        Some(match draft {
            Some(draft) => {
                require_recipients(&draft.to, &draft.cc, &draft.bcc)?;
                let mut confirm = draft_confirmation(
                    &account,
                    &draft,
                    vec![(
                        "When",
                        "immediately: a retried message has no undo window".to_owned(),
                    )],
                    json!({ "mutation": id.0 }),
                );
                confirm.summary = format!("Retry: {}", confirm.summary);
                confirm
            }
            // The draft is gone; the service will say so. Still never send
            // unasked.
            None => Confirm {
                summary: format!("Retry a failed send in {}", account.label()),
                details: vec![
                    detail("Account", account.email.clone()),
                    detail("Outbox entry", format!("{id}: {what}")),
                ],
                binding: json!({ "mutation": id.0 }),
            },
        })
    } else {
        None
    };
    Ok(Plan {
        account: Some(entry.account_id),
        audit: format!("mutation={id} kind={}", kind_name(&entry.mutation)),
        confirm,
        run: Box::new(move |ctx| {
            if ctx.service.retry_mutation(id)? {
                Ok(Output::trusted(json!({
                    "status": "retried",
                    "what": what,
                    "note": "Queued again under a new mutation_id (see list_outbox). If the server refuses it again it reappears as failed.",
                })))
            } else {
                Err(ToolError::Failed(format!(
                    "outbox entry {id} is no longer a failed entry (already retried or dismissed)"
                )))
            }
        }),
    })
}

fn kind_name(mutation: &Mutation) -> String {
    serde_json::to_value(mutation.kind())
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// schedule_send / cancel_scheduled
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleSendArgs {
    account: Option<String>,
    draft_id: String,
    send_at: String,
}

pub(super) fn schedule_send(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: ScheduleSendArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let draft = find_draft(ctx, account.id, &a.draft_id)?;
    require_recipients(&draft.to, &draft.cc, &draft.bcc)?;
    let send_at = parse_time("send_at", &a.send_at)?;
    validate_send_time(send_at, Timestamp::now())?;
    let when = iso(send_at);
    let mut confirm = draft_confirmation(
        &account,
        &draft,
        vec![("Send at", when.clone())],
        json!({ "send_at": send_at.as_millis() }),
    );
    confirm.summary = format!("Schedule for {when}: {}", confirm.summary);
    Ok(Plan {
        account: Some(account.id),
        audit: format!("{} send_at={when}", draft_audit(ctx, &draft)),
        confirm: Some(confirm),
        // Schedules the draft as it was read above (the service saves what
        // it is given), not whatever the store holds by then.
        run: Box::new(move |ctx| {
            let receipt = ctx.service.schedule_send(&draft, send_at)?;
            let codes = draft_codes(ctx, &draft);
            let value = json!({
                "status": "scheduled",
                "account": account.email,
                "draft_id": draft.id,
                "mutation_id": receipt.mutation_id.0,
                "to": addresses(&draft.to),
                "subject": hide(&draft.subject, &codes),
                "send_at": iso(receipt.sends_at),
                "note": "Scheduled in RumoMail's outbox; the draft stays in Drafts until it leaves. It is sent when RumoMail is running at or after send_at. cancel_scheduled takes it back.",
            });
            Ok(if draft.thread_id.is_some() {
                Output::untrusted(value)
            } else {
                Output::trusted(value)
            })
        }),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelScheduledArgs {
    account: Option<String>,
    draft_id: String,
}

pub(super) fn cancel_scheduled(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: CancelScheduledArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let draft = find_draft(ctx, account.id, &a.draft_id)?;
    Ok(Plan {
        account: Some(account.id),
        audit: format!("draft={}", draft.id),
        confirm: None,
        run: Box::new(move |ctx| {
            let cancelled = ctx.service.cancel_scheduled_send(account.id, &draft.id)?;
            Ok(Output::trusted(if cancelled {
                json!({
                    "status": "cancelled",
                    "account": account.email,
                    "draft_id": draft.id,
                    "note": "The message will not be sent. The draft is kept.",
                })
            } else {
                json!({
                    "status": "not_scheduled",
                    "account": account.email,
                    "draft_id": draft.id,
                    "note": "This draft was not scheduled (or has already been sent). Nothing changed.",
                })
            }))
        }),
    })
}

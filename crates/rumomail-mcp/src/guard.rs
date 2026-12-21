//! The pipeline every `tools/call` goes through, after the HTTP layer has
//! authenticated the request:
//!
//! rate limit → `McpConfig::verdict` (config re-read for this call) →
//! validate and resolve the arguments → confirmation ("ask in app") → run →
//! audit.
//!
//! Two refinements of the verdict, both towards asking more (see
//! `tools::catalog`): a tool that always asks is confirmed in the app even
//! under an `Allow` policy, and a write tool whose plan carries confirmation
//! text (retrying a failed *send*) is treated as the guarded action it
//! amounts to.
//!
//! There is no other way to reach a tool: `resources/read` is routed through
//! [`call_tool`] as well.
//!
//! **(Round 4)** The canvas agent (a request whose bearer token resolved to
//! a [`CanvasPrincipal`]) takes [`call_canvas_tool`] instead: the caller
//! must hold a run's token ([`canvas_may_call`]; the session token is for
//! discovery only) → rate limit →
//! [`canvas_verdict`] (allow or refuse, never a confirmation) → validate →
//! run with one-time codes always withheld → audit as client
//! [`CANVAS_CLIENT`] → report to `CanvasToolHost::record_mail_action` with
//! the undo actions of what ran. `canvas_*` tools go to
//! `CanvasToolHost::call`. The user's MCP policies (read-only, ask/allow per
//! action) govern external clients only.

use crate::protocol::RpcError;
use crate::redact::Redactor;
use crate::tools::{self, Ctx, DraftAliases, Output, Plan, ToolError, catalog, iso};
use rumomail_core::canvas::{
    CANVAS_UNTRUSTED_RESULT_TOOLS, CanvasMailAction, CanvasPrincipal, canvas_may_call,
    canvas_verdict,
};
use rumomail_core::ids::AccountId;
use rumomail_core::mcp::{
    AuditOutcome, ConfirmationState, DenyReason, GuardedAction, McpAuditEntry, McpHost,
    NewConfirmation, PolicyVerdict, ToolAccess, UNTRUSTED_CONTENT_NOTICE,
};
use rumomail_core::time::Timestamp;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Most confirmations that may wait for the user at once. A looping agent
/// must not be able to bury the user in dialogs.
pub const MAX_PENDING_CONFIRMATIONS: usize = 10;

/// What goes back to the client for one `tools/call`.
pub(crate) enum CallReply {
    /// A `CallToolResult` (possibly with `isError: true`).
    Result(Value),
    /// A JSON-RPC error: the request itself was malformed or named a tool
    /// that does not exist.
    Protocol(RpcError),
}

fn text_block(text: impl Into<String>) -> Value {
    json!({ "type": "text", "text": text.into() })
}

fn error_result(message: &str) -> Value {
    json!({ "content": [text_block(message)], "isError": true })
}

fn ok_result(output: &Output) -> Value {
    let body = serde_json::to_string(&output.value).unwrap_or_else(|_| "{}".into());
    let content = if output.untrusted {
        // The notice is its own block, ahead of and separate from the data.
        vec![text_block(UNTRUSTED_CONTENT_NOTICE), text_block(body)]
    } else {
        vec![text_block(body)]
    };
    json!({ "content": content, "isError": false })
}

/// Serialise with object keys sorted, so the same arguments always hash the
/// same whatever order the client sent them in.
fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                canonical(&map[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// SHA-256 over the tool name, the canonical arguments (without
/// `confirmation_id`) and the resolved state the approval is bound to.
pub(crate) fn fingerprint(tool: &str, args: &Value, binding: &Value) -> String {
    let mut text = String::new();
    canonical(&json!([tool, args, binding]), &mut text);
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct Audit<'a> {
    host: &'a dyn McpHost,
    tool: String,
    client: Option<String>,
    started: Instant,
}

impl Audit<'_> {
    fn write(&self, outcome: AuditOutcome, account: Option<AccountId>, summary: &str) {
        let mut entry = McpAuditEntry::new(self.tool.clone(), outcome, summary);
        entry.client = self.client.clone();
        entry.account_id = account;
        entry.duration_ms = u32::try_from(self.started.elapsed().as_millis()).unwrap_or(u32::MAX);
        self.host.audit(entry);
    }
}

fn join_summary(base: &str, extra: &str) -> String {
    match (base.is_empty(), extra.is_empty()) {
        (_, true) => base.to_owned(),
        (true, false) => extra.to_owned(),
        (false, false) => format!("{base}; {extra}"),
    }
}

fn context(host: &dyn McpHost, drafts: &Arc<DraftAliases>) -> Ctx {
    let cfg = host.config();
    let service = host.service();
    Ctx {
        store: service.store(),
        service,
        redactor: Redactor::new(cfg.expose_one_time_codes, host.code_scanner()),
        cfg,
        drafts: drafts.clone(),
        journal: Default::default(),
        activity: host
            .activity_sink()
            .map(|sink| (sink, rumomail_core::learn::ActivitySource::Mcp)),
        share_crm: true,
    }
}

/// The audit trail's client name for every canvas agent call.
pub(crate) const CANVAS_CLIENT: &str = "RumoMail Canvas";

/// The canvas agent's context: one-time codes are withheld whatever
/// `expose_one_time_codes` says, and a scheduled run nobody asked for
/// gets no CRM data (`Ctx::share_crm`).
fn canvas_context(
    host: &dyn McpHost,
    drafts: &Arc<DraftAliases>,
    principal: &CanvasPrincipal,
) -> Ctx {
    let mut ctx = context(host, drafts);
    ctx.redactor = Redactor::new(false, host.code_scanner());
    if let Some((_, source)) = &mut ctx.activity {
        *source = rumomail_core::learn::ActivitySource::Canvas;
    }
    ctx.share_crm = !principal.unattended;
    ctx
}

/// Whether `name` is one of the canvas engine's own tools.
pub(crate) fn is_canvas_tool(host: &dyn McpHost, name: &str) -> bool {
    name.starts_with("canvas_")
        && host
            .canvas_tools()
            .is_some_and(|engine| engine.tools().iter().any(|t| t.name == name))
}

/// One `tools/call` from the canvas agent. See the module docs.
pub(crate) fn call_canvas_tool(
    host: &dyn McpHost,
    drafts: &Arc<DraftAliases>,
    principal: &CanvasPrincipal,
    rate_ok: impl FnOnce(u32) -> bool,
    params: &Value,
) -> CallReply {
    let started = Instant::now();
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return CallReply::Protocol(RpcError::invalid_params("tools/call needs a tool \"name\""));
    };
    let mut args: Map<String, Value> = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return CallReply::Protocol(RpcError::invalid_params(
                "\"arguments\" must be an object",
            ));
        }
    };
    let client = Some(CANVAS_CLIENT.to_owned());
    let canvas_tool = is_canvas_tool(host, name);
    if !canvas_tool && catalog::access(name).is_none() {
        let audit = Audit {
            host,
            tool: "tools/call".into(),
            client,
            started,
        };
        audit.write(AuditOutcome::InvalidArguments, None, "unknown tool");
        return CallReply::Protocol(RpcError::invalid_params(format!(
            "Unknown tool: {}",
            tools::truncate_chars(name, 64)
        )));
    }
    let audit = Audit {
        host,
        tool: name.to_owned(),
        client,
        started,
    };
    // The session (discovery) credential never runs a tool: only a run's
    // own token does, so every call lands in that run's "actions taken"
    // with its undo, under that run's rules.
    if let Err(why) = canvas_may_call(principal) {
        audit.write(
            AuditOutcome::PolicyDenied,
            None,
            "canvas session credential",
        );
        return CallReply::Result(error_result(&why));
    }
    let cfg = host.config();
    if !rate_ok(cfg.rate_limit_per_minute) {
        audit.write(AuditOutcome::RateLimited, None, "");
        return CallReply::Result(error_result(
            "Rate limit exceeded for RumoMail's MCP server. Wait a little before calling again.",
        ));
    }

    if canvas_tool {
        let Some(engine) = host.canvas_tools() else {
            audit.write(AuditOutcome::Error, None, "canvas unavailable");
            return CallReply::Result(error_result("The canvas is not available."));
        };
        return match engine.call(principal, name, Value::Object(args)) {
            Ok(value) => {
                audit.write(AuditOutcome::Ok, None, "");
                // The engine's results are its own block model, except
                // where they quote mail (the outline): those are fenced
                // like any mail tool result.
                let output = if CANVAS_UNTRUSTED_RESULT_TOOLS.contains(&name) {
                    Output::untrusted(value)
                } else {
                    Output::trusted(value)
                };
                CallReply::Result(ok_result(&output))
            }
            Err(e) => {
                let message = e.to_string();
                audit.write(
                    AuditOutcome::Error,
                    None,
                    &format!("error: {}", tools::truncate_chars(&message, 120)),
                );
                CallReply::Result(error_result(&message))
            }
        };
    }

    // A mail tool: allow or refuse, never ask.
    if let Err(why) = canvas_verdict(principal, name) {
        audit.write(AuditOutcome::PolicyDenied, None, "canvas profile");
        return CallReply::Result(error_result(&why));
    }
    // There is nothing to confirm: a confirmation id is meaningless here.
    args.remove("confirmation_id");
    let ctx = canvas_context(host, drafts, principal);
    let plan = match tools::plan(&ctx, name, Value::Object(args)) {
        Ok(plan) => plan,
        Err(e) => {
            report(host, principal, name, None, "", Err(&e), &ctx);
            return tool_failed(&audit, None, "", &e);
        }
    };
    let account = plan.account;
    let summary = plan.audit.clone();
    let result = (plan.run)(&ctx);
    report(
        host,
        principal,
        name,
        account,
        &summary,
        result.as_ref().map(|_| ()),
        &ctx,
    );
    match result {
        Ok(output) => {
            audit.write(AuditOutcome::Ok, account, &summary);
            CallReply::Result(ok_result(&output))
        }
        Err(e) => tool_failed(&audit, account, &summary, &e),
    }
}

/// Tell the canvas engine what a mail call did ("actions taken" block).
/// The summary holds counts, label names and receipts' descriptions, never
/// message content.
fn report(
    host: &dyn McpHost,
    principal: &CanvasPrincipal,
    tool: &str,
    account: Option<AccountId>,
    audit_summary: &str,
    result: Result<(), &ToolError>,
    ctx: &Ctx,
) {
    let Some(engine) = host.canvas_tools() else {
        return;
    };
    let recorded = ctx.journal.take();
    let summary = if !recorded.descriptions.is_empty() {
        let n = recorded.threads.len();
        format!(
            "{} ({n} {})",
            recorded.descriptions.join("; "),
            if n == 1 {
                "conversation"
            } else {
                "conversations"
            }
        )
    } else if recorded.draft.is_some() {
        "Draft saved".to_owned()
    } else if audit_summary.is_empty() {
        tool.to_owned()
    } else {
        format!("{tool}: {}", tools::truncate_chars(audit_summary, 200))
    };
    engine.record_mail_action(
        principal,
        CanvasMailAction {
            tool: tool.to_owned(),
            account,
            summary,
            threads: recorded
                .threads
                .into_iter()
                .map(|k| (k.account_id, k.thread_id))
                .collect(),
            undo: recorded.undo,
            draft: recorded.draft,
            ok: result.is_ok(),
            error: result.err().map(|e| e.message().to_owned()),
        },
    );
}

fn denied(reason: DenyReason) -> (AuditOutcome, String) {
    let outcome = match reason {
        DenyReason::ReadOnly => AuditOutcome::ReadOnly,
        DenyReason::ServerDisabled | DenyReason::Policy(_) => AuditOutcome::PolicyDenied,
    };
    (outcome, reason.message())
}

/// Handle one `tools/call`. `rate_ok` is asked once, with the configured
/// per-minute limit, whether this session may make another call.
pub(crate) fn call_tool(
    host: &dyn McpHost,
    drafts: &Arc<DraftAliases>,
    client: Option<String>,
    rate_ok: impl FnOnce(u32) -> bool,
    params: &Value,
) -> CallReply {
    let started = Instant::now();
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return CallReply::Protocol(RpcError::invalid_params("tools/call needs a tool \"name\""));
    };
    let mut args: Map<String, Value> = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return CallReply::Protocol(RpcError::invalid_params(
                "\"arguments\" must be an object",
            ));
        }
    };
    let Some(access) = catalog::access(name) else {
        // Do not echo an arbitrary string into the audit trail's tool column.
        let audit = Audit {
            host,
            tool: "tools/call".into(),
            client,
            started,
        };
        audit.write(AuditOutcome::InvalidArguments, None, "unknown tool");
        return CallReply::Protocol(RpcError::invalid_params(format!(
            "Unknown tool: {}",
            tools::truncate_chars(name, 64)
        )));
    };
    let audit = Audit {
        host,
        tool: name.to_owned(),
        client: client.clone(),
        started,
    };
    let fail = |outcome: AuditOutcome, account: Option<AccountId>, summary: &str, message: &str| {
        audit.write(outcome, account, summary);
        CallReply::Result(error_result(message))
    };

    let ctx = context(host, drafts);
    if !rate_ok(ctx.cfg.rate_limit_per_minute) {
        return fail(
            AuditOutcome::RateLimited,
            None,
            "",
            "Rate limit exceeded for RumoMail's MCP server. Wait a little before calling again.",
        );
    }

    let verdict = effective_verdict(&ctx, name, access);
    if let PolicyVerdict::Deny(reason) = verdict {
        let (outcome, message) = denied(reason);
        return fail(outcome, None, "", &message);
    }

    let confirmation_id = if catalog::takes_confirmation(name) {
        match args.remove("confirmation_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) if !id.trim().is_empty() && id.len() <= 128 => {
                Some(id.trim().to_owned())
            }
            Some(_) => {
                return fail(
                    AuditOutcome::InvalidArguments,
                    None,
                    "bad confirmation_id",
                    "invalid arguments: confirmation_id must be the string from a pending_confirmation result",
                );
            }
        }
    } else {
        None
    };
    let args = Value::Object(args);

    let plan = match tools::plan(&ctx, name, args.clone()) {
        Ok(plan) => plan,
        Err(e) => return tool_failed(&audit, None, "", &e),
    };

    // A write tool whose plan asks for confirmation is the guarded action
    // it amounts to for these arguments.
    let (access, verdict) = match (access, catalog::escalation(name), &plan.confirm) {
        (ToolAccess::Write, Some(action), Some(_)) => {
            let access = ToolAccess::Guarded(action);
            (access, effective_verdict(&ctx, name, access))
        }
        _ => (access, verdict),
    };
    if let PolicyVerdict::Deny(reason) = verdict {
        let (outcome, message) = denied(reason);
        return fail(outcome, plan.account, &plan.audit, &message);
    }

    match verdict {
        PolicyVerdict::Allow => run(&audit, &ctx, plan),
        PolicyVerdict::Ask(action) => confirm_then_run(
            &audit,
            host,
            drafts,
            ctx,
            Request {
                name,
                access,
                action,
                args,
                confirmation_id,
                client,
            },
            plan,
        ),
        PolicyVerdict::Deny(_) => unreachable!("handled above"),
    }
}

/// The policy verdict for this call, with "always ask" applied: such a tool
/// is confirmed in the app even when its action's policy is `Allow`.
fn effective_verdict(ctx: &Ctx, name: &str, access: ToolAccess) -> PolicyVerdict {
    match (ctx.cfg.verdict(access), access) {
        (PolicyVerdict::Allow, ToolAccess::Guarded(action)) if catalog::always_asks(name) => {
            PolicyVerdict::Ask(action)
        }
        (verdict, _) => verdict,
    }
}

fn tool_failed(
    audit: &Audit<'_>,
    account: Option<AccountId>,
    summary: &str,
    e: &ToolError,
) -> CallReply {
    let (outcome, kind) = match e {
        ToolError::Invalid(_) => (AuditOutcome::InvalidArguments, "invalid"),
        ToolError::Failed(_) => (AuditOutcome::Error, "error"),
    };
    let note = format!("{kind}: {}", tools::truncate_chars(e.message(), 120));
    audit.write(outcome, account, &join_summary(summary, &note));
    CallReply::Result(error_result(e.message()))
}

fn run(audit: &Audit<'_>, ctx: &Ctx, plan: Plan) -> CallReply {
    let Plan {
        account,
        audit: summary,
        run,
        ..
    } = plan;
    match run(ctx) {
        Ok(output) => {
            audit.write(AuditOutcome::Ok, account, &summary);
            CallReply::Result(ok_result(&output))
        }
        Err(e) => tool_failed(audit, account, &summary, &e),
    }
}

struct Request<'a> {
    name: &'a str,
    access: ToolAccess,
    action: GuardedAction,
    args: Value,
    confirmation_id: Option<String>,
    client: Option<String>,
}

fn confirm_then_run(
    audit: &Audit<'_>,
    host: &dyn McpHost,
    drafts: &Arc<DraftAliases>,
    ctx: Ctx,
    request: Request<'_>,
    plan: Plan,
) -> CallReply {
    let account = plan.account;
    let summary = plan.audit.clone();
    let fail = |outcome: AuditOutcome, note: &str, message: &str| {
        audit.write(outcome, account, &join_summary(&summary, note));
        CallReply::Result(error_result(message))
    };
    let Some(confirm) = plan.confirm else {
        // A guarded tool without confirmation text is a bug; never run it
        // unconfirmed.
        return fail(
            AuditOutcome::Error,
            "no confirmation text",
            "internal error: this action cannot be confirmed",
        );
    };
    let print = fingerprint(request.name, &request.args, &confirm.binding);
    let broker = host.confirmations();
    let now = Timestamp::now();

    let id = match request.confirmation_id {
        Some(id) => {
            if broker.state(&id, now) == ConfirmationState::Unknown {
                return fail(
                    AuditOutcome::InvalidArguments,
                    "unknown confirmation_id",
                    "Unknown or expired confirmation_id. Call the tool again without confirmation_id to ask the user again.",
                );
            }
            id
        }
        None => {
            let pending = broker.pending(now);
            // The same call asked again (a retry without the id): keep the
            // one dialog instead of opening another.
            match pending
                .iter()
                .find(|r| r.request.fingerprint == print && r.request.tool == request.name)
            {
                Some(existing) => existing.id.clone(),
                None => {
                    if pending.len() >= MAX_PENDING_CONFIRMATIONS {
                        return fail(
                            AuditOutcome::RateLimited,
                            "too many pending confirmations",
                            "Too many requests are already waiting for the user's approval in RumoMail. Wait for the user to answer them.",
                        );
                    }
                    let id = format!("cnf_{}", uuid::Uuid::new_v4().simple());
                    broker.request(
                        id.clone(),
                        NewConfirmation {
                            action: request.action,
                            tool: request.name.to_owned(),
                            summary: confirm.summary,
                            details: confirm.details,
                            account_id: account,
                            client: request.client,
                            fingerprint: print,
                        },
                        now,
                        Duration::from_secs(ctx.cfg.confirmation_ttl_secs.max(1)),
                    );
                    id
                }
            }
        }
    };

    let state = broker.wait(&id, Duration::from_secs(ctx.cfg.confirmation_wait_secs));
    match state {
        ConfirmationState::Pending => {
            let expires_at = broker
                .pending(Timestamp::now())
                .into_iter()
                .find(|r| r.id == id)
                .map(|r| iso(r.expires_at));
            audit.write(AuditOutcome::ConfirmationPending, account, &summary);
            let mut body = Map::new();
            body.insert("status".into(), json!("pending_confirmation"));
            body.insert("confirmation_id".into(), json!(id));
            if let Some(expires_at) = expires_at {
                body.insert("expires_at".into(), json!(expires_at));
            }
            body.insert(
                "message".into(),
                json!("Nothing has been done yet: the user has to approve this in the RumoMail app. Call this tool again with the same arguments plus this confirmation_id to wait for the answer."),
            );
            CallReply::Result(ok_result(&Output::trusted(Value::Object(body))))
        }
        ConfirmationState::Approved => {
            // Settings and data may have changed while the user was
            // deciding: check the policy again and resolve the call afresh.
            // What runs is the fresh plan, and the approval only fits it if
            // it is for the very same request.
            drop(ctx);
            let ctx = context(host, drafts);
            if let PolicyVerdict::Deny(reason) = ctx.cfg.verdict(request.access) {
                let (outcome, message) = denied(reason);
                return fail(outcome, "", &message);
            }
            let plan = match tools::plan(&ctx, request.name, request.args.clone()) {
                Ok(plan) => plan,
                Err(e) => return tool_failed(audit, account, &summary, &e),
            };
            let binding = plan
                .confirm
                .as_ref()
                .map_or(Value::Null, |c| c.binding.clone());
            let print = fingerprint(request.name, &request.args, &binding);
            match broker.consume(&id, &print, Timestamp::now()) {
                Ok(_) => run(audit, &ctx, plan),
                Err(ConfirmationState::Approved) => fail(
                    AuditOutcome::ConfirmationDenied,
                    "approval does not match this request",
                    "This confirmation was given for a different request (the arguments, or the draft's content, changed after the user approved). Nothing was done. Call the tool again without confirmation_id to ask the user again.",
                ),
                Err(other) => unusable(&fail, other),
            }
        }
        other => unusable(&fail, other),
    }
}

fn unusable(
    fail: &impl Fn(AuditOutcome, &str, &str) -> CallReply,
    state: ConfirmationState,
) -> CallReply {
    match state {
        ConfirmationState::Denied => fail(
            AuditOutcome::ConfirmationDenied,
            "denied by the user",
            "The user denied this request in RumoMail. Nothing was done. Do not retry it.",
        ),
        ConfirmationState::Expired => fail(
            AuditOutcome::ConfirmationDenied,
            "confirmation expired",
            "The confirmation expired before the user approved it. Nothing was done. Call the tool again without confirmation_id if it is still wanted.",
        ),
        ConfirmationState::Consumed => fail(
            AuditOutcome::ConfirmationDenied,
            "confirmation already used",
            "This confirmation has already been used. Each approval allows one call.",
        ),
        ConfirmationState::Unknown | ConfirmationState::Pending | ConfirmationState::Approved => {
            fail(
                AuditOutcome::ConfirmationDenied,
                "confirmation unavailable",
                "The confirmation is no longer available. Nothing was done.",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_ignores_key_order_and_binds_everything() {
        let a = json!({"to": ["a@b.c"], "subject": "Hi", "body": "x"});
        let b = json!({"body": "x", "subject": "Hi", "to": ["a@b.c"]});
        let base = fingerprint("send_message", &a, &Value::Null);
        assert_eq!(base, fingerprint("send_message", &b, &Value::Null));
        assert_eq!(base.len(), 64);
        // Any difference in tool, arguments or bound state changes it.
        assert_ne!(base, fingerprint("reply", &a, &Value::Null));
        assert_ne!(
            base,
            fingerprint(
                "send_message",
                &json!({"to": ["a@b.c"], "subject": "Hi", "body": "y"}),
                &Value::Null
            )
        );
        assert_ne!(base, fingerprint("send_message", &a, &json!({"body": "z"})));
        // Array order is significant.
        assert_ne!(
            fingerprint("t", &json!({"x": [1, 2]}), &Value::Null),
            fingerprint("t", &json!({"x": [2, 1]}), &Value::Null)
        );
        // No ambiguity between structure and string content.
        assert_ne!(
            fingerprint("t", &json!({"a": "b\",\"c\":\"d"}), &Value::Null),
            fingerprint("t", &json!({"a": "b", "c": "d"}), &Value::Null)
        );
    }

    #[test]
    fn untrusted_results_lead_with_the_notice_in_its_own_block() {
        let r = ok_result(&Output::untrusted(json!({"subject": "hello"})));
        assert_eq!(r["isError"], false);
        assert_eq!(r["content"][0]["text"], UNTRUSTED_CONTENT_NOTICE);
        assert_eq!(r["content"][1]["text"], "{\"subject\":\"hello\"}");
        let r = ok_result(&Output::trusted(json!({"status": "ok"})));
        assert_eq!(r["content"].as_array().unwrap().len(), 1);
        let e = error_result("nope");
        assert_eq!(e["isError"], true);
    }
}

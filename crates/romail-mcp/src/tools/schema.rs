//! `tools/list`: names, descriptions, JSON Schemas and annotations.
//!
//! The set of tools and their access class come from
//! [`romail_core::mcp::tools::ALL`]; this module adds what a client needs to
//! call them. Schemas are strict (`additionalProperties: false`) and match
//! the `deny_unknown_fields` argument structs in the sibling modules (a test
//! checks every schema against the real parser).

use romail_core::mcp::{GuardedAction, ToolAccess, tools as names};
use serde_json::{Map, Value, json};

fn account() -> Value {
    json!({
        "type": "string",
        "description": "Account e-mail address, alias or id from list_accounts. May be omitted only when exactly one account exists."
    })
}

fn scope_account() -> Value {
    json!({
        "type": "string",
        "description": "Account e-mail address, alias or id from list_accounts. Omit for all accounts."
    })
}

fn thread_ids() -> Value {
    json!({
        "type": "array",
        "items": { "type": "string" },
        "minItems": 1,
        "maxItems": super::MAX_THREADS_PER_CALL,
        "description": "Thread ids from list_threads / search_threads (all in the given account)."
    })
}

fn recipients(what: &str) -> Value {
    json!({
        "type": "array",
        "items": { "type": "string" },
        "description": format!("{what} recipients: \"user@example.com\" or \"Name <user@example.com>\".")
    })
}

fn limit(default: u32, max: u32) -> Value {
    json!({
        "type": "integer",
        "minimum": 1,
        "maximum": max,
        "description": format!("Page size (default {default}, max {max}).")
    })
}

fn cursor() -> Value {
    json!({
        "type": "string",
        "description": "next_cursor from the previous page of the same call."
    })
}

fn confirmation_id() -> Value {
    json!({
        "type": "string",
        "description": "Only when retrying after a \"pending_confirmation\" result: the confirmation_id it returned, with otherwise identical arguments."
    })
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

const GUARDED_NOTE: &str = " Depending on the user's settings this needs the user's approval in the Romail app: the call waits for the answer and, if none comes in time, returns {\"status\":\"pending_confirmation\",\"confirmation_id\":...}; call the tool again with the same arguments plus that confirmation_id. Do not ask for approval again in other ways and do not retry after a denial.";

struct Def {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    schema: Value,
}

fn defs() -> Vec<Def> {
    vec![
        Def {
            name: names::LIST_ACCOUNTS,
            title: "List accounts",
            description: "The mail accounts signed in to Romail: e-mail address, alias, colour, unread inbox count and sync state.",
            schema: object(json!({}), &[]),
        },
        Def {
            name: names::LIST_LABELS,
            title: "List labels",
            description: "Labels of one account or of all accounts (system and user labels, nested names use \"/\"), with thread and unread counts and colours, plus the user's shared labels (one name spanning several accounts).",
            schema: object(
                json!({
                    "account": scope_account(),
                    "limit": limit(200, 500),
                    "cursor": cursor(),
                }),
                &[],
            ),
        },
        Def {
            name: names::LIST_THREADS,
            title: "List threads",
            description: "Conversations under a label, newest first (default: Inbox). Rows carry subject, snippet, participants, date, flags and labels; read a conversation with get_thread.",
            schema: object(
                json!({
                    "account": scope_account(),
                    "label": {
                        "type": "string",
                        "description": "Label id or name (e.g. \"INBOX\", \"STARRED\", \"SENT\", \"Work/Invoices\"), or a shared label name. Default \"INBOX\"."
                    },
                    "shared_label": {
                        "type": "string",
                        "description": "A shared label by name or id: one merged list across its accounts. Not together with \"label\"."
                    },
                    "limit": limit(20, 50),
                    "cursor": cursor(),
                }),
                &[],
            ),
        },
        Def {
            name: names::SEARCH_THREADS,
            title: "Search mail",
            description: "Search conversations with Gmail-style syntax (words, \"phrases\", from:, to:, subject:, label:, in:, is:unread, is:starred, has:attachment, before:/after:YYYY-MM-DD, -negation), newest first. Searches Romail's local cache; set remote to search on Gmail's servers when the cache may be incomplete.",
            schema: object(
                json!({
                    "query": { "type": "string", "minLength": 1, "maxLength": 1000 },
                    "account": scope_account(),
                    "limit": limit(20, 50),
                    "cursor": cursor(),
                    "remote": {
                        "type": "boolean",
                        "description": "Run the query on Gmail's servers (needs \"account\" and a network connection). Default false."
                    },
                }),
                &["query"],
            ),
        },
        Def {
            name: names::GET_THREAD,
            title: "Read a conversation",
            description: "One conversation with its messages (oldest first): headers, labels, attachment list and the body as plain text. Long bodies are truncated (truncated: true); read the rest with get_message and body_offset.",
            schema: object(
                json!({
                    "account": account(),
                    "thread_id": { "type": "string" },
                    "limit": limit(10, 25),
                    "cursor": cursor(),
                    "max_body_chars": {
                        "type": "integer", "minimum": 1, "maximum": 100_000,
                        "description": "Per-message body limit in characters (default 4000)."
                    },
                    "include_bodies": {
                        "type": "boolean",
                        "description": "False returns headers and snippets only. Default true."
                    },
                }),
                &["thread_id"],
            ),
        },
        Def {
            name: names::GET_MESSAGE,
            title: "Read a message",
            description: "One message: headers, labels, attachment list and the body as plain text, optionally starting at body_offset.",
            schema: object(
                json!({
                    "account": account(),
                    "message_id": { "type": "string" },
                    "max_body_chars": {
                        "type": "integer", "minimum": 1, "maximum": 100_000,
                        "description": "Body limit in characters (default 4000)."
                    },
                    "body_offset": {
                        "type": "integer", "minimum": 0,
                        "description": "Skip this many characters of the body (next_body_offset of a truncated result)."
                    },
                }),
                &["message_id"],
            ),
        },
        Def {
            name: names::GET_ATTACHMENT,
            title: "Get an attachment",
            description: "Metadata of one attachment and, with include_content, its content up to a size limit set by the user: text types as text, everything else base64.",
            schema: object(
                json!({
                    "account": account(),
                    "message_id": { "type": "string" },
                    "part_id": {
                        "type": "string",
                        "description": "part_id from the message's attachments list."
                    },
                    "include_content": { "type": "boolean", "description": "Default false (metadata only)." },
                    "max_bytes": {
                        "type": "integer", "minimum": 1,
                        "description": "Return at most this many bytes (never more than the user's limit)."
                    },
                }),
                &["message_id", "part_id"],
            ),
        },
        Def {
            name: names::SYNC_NOW,
            title: "Sync now",
            description: "Ask Romail to sync with Gmail now (one account or all) and report the sync state. Returns immediately; new mail appears in later list/search calls.",
            schema: object(json!({ "account": scope_account() }), &[]),
        },
        Def {
            name: names::CREATE_DRAFT,
            title: "Create a draft",
            description: "Save a new draft (it is not sent). With reply_to_message_id the draft is a reply in that conversation: recipients, subject and the quoted original are filled in unless given. The account's signature is appended.",
            schema: object(
                json!({
                    "account": account(),
                    "to": recipients("To"),
                    "cc": recipients("Cc"),
                    "bcc": recipients("Bcc"),
                    "subject": { "type": "string", "maxLength": super::MAX_SUBJECT_CHARS },
                    "body": { "type": "string", "description": "Plain text." },
                    "reply_to_message_id": { "type": "string" },
                    "reply_all": { "type": "boolean", "description": "With reply_to_message_id: reply to all. Default false." },
                }),
                &["body"],
            ),
        },
        Def {
            name: names::UPDATE_DRAFT,
            title: "Update a draft",
            description: "Change a draft's recipients, subject and/or body. Fields that are given replace the old value; omitted fields are kept.",
            schema: object(
                json!({
                    "account": account(),
                    "draft_id": { "type": "string" },
                    "to": recipients("To"),
                    "cc": recipients("Cc"),
                    "bcc": recipients("Bcc"),
                    "subject": { "type": "string", "maxLength": super::MAX_SUBJECT_CHARS },
                    "body": { "type": "string", "description": "Plain text; replaces the whole body." },
                }),
                &["draft_id"],
            ),
        },
        Def {
            name: names::MODIFY_LABELS,
            title: "Add or remove labels",
            description: "Add and/or remove labels on conversations. Labels are given by name or id; a shared label name (or \"shared:<name>\") applies the linked label of the conversation's account. Trash and Spam are not available here.",
            schema: object(
                json!({
                    "account": account(),
                    "thread_ids": thread_ids(),
                    "add": { "type": "array", "items": { "type": "string" }, "maxItems": 50 },
                    "remove": { "type": "array", "items": { "type": "string" }, "maxItems": 50 },
                }),
                &["thread_ids"],
            ),
        },
        Def {
            name: names::ARCHIVE,
            title: "Archive",
            description: "Archive conversations (remove them from the Inbox; they stay in All Mail).",
            schema: object(
                json!({ "account": account(), "thread_ids": thread_ids() }),
                &["thread_ids"],
            ),
        },
        Def {
            name: names::MARK_READ,
            title: "Mark as read",
            description: "Mark conversations as read.",
            schema: object(
                json!({ "account": account(), "thread_ids": thread_ids() }),
                &["thread_ids"],
            ),
        },
        Def {
            name: names::MARK_UNREAD,
            title: "Mark as unread",
            description: "Mark conversations as unread.",
            schema: object(
                json!({ "account": account(), "thread_ids": thread_ids() }),
                &["thread_ids"],
            ),
        },
        Def {
            name: names::STAR,
            title: "Star or unstar",
            description: "Star conversations, or unstar them with starred: false.",
            schema: object(
                json!({
                    "account": account(),
                    "thread_ids": thread_ids(),
                    "starred": { "type": "boolean", "description": "Default true." },
                }),
                &["thread_ids"],
            ),
        },
        Def {
            name: names::CREATE_LABEL,
            title: "Create a label",
            description: "Create a user label in an account. Use \"/\" for nesting (\"Work/Invoices\").",
            schema: object(
                json!({
                    "account": account(),
                    "name": { "type": "string", "minLength": 1, "maxLength": 225 },
                    "color": { "type": "string", "description": "Optional colour \"#rrggbb\" (shown in Romail)." },
                    "show_in_sidebar": { "type": "boolean", "description": "Default true." },
                }),
                &["name"],
            ),
        },
        Def {
            name: names::SET_LABEL_COLOR,
            title: "Set a label's colour",
            description: "Set or clear the colour of a label or of a shared label. By default the colour is local to Romail; target \"gmail\" changes it in Gmail too, which only accepts colours from Gmail's palette.",
            schema: object(
                json!({
                    "account": account(),
                    "label": { "type": "string", "description": "Label name or id. Exactly one of label / shared_label." },
                    "shared_label": { "type": "string", "description": "Shared label name or id." },
                    "color": { "type": ["string", "null"], "description": "\"#rrggbb\"; null or omitted clears the colour." },
                    "target": { "type": "string", "enum": ["local", "gmail"], "description": "Default \"local\"." },
                }),
                &[],
            ),
        },
        Def {
            name: names::SEND_DRAFT,
            title: "Send a draft",
            description: "Send an existing draft as it is.",
            schema: object(
                json!({
                    "account": account(),
                    "draft_id": { "type": "string" },
                    "confirmation_id": confirmation_id(),
                }),
                &["draft_id"],
            ),
        },
        Def {
            name: names::SEND_MESSAGE,
            title: "Send a new message",
            description: "Compose and send a new plain-text message. The account's signature is appended. Attachments are not supported.",
            schema: object(
                json!({
                    "account": account(),
                    "to": recipients("To"),
                    "cc": recipients("Cc"),
                    "bcc": recipients("Bcc"),
                    "subject": { "type": "string", "maxLength": super::MAX_SUBJECT_CHARS },
                    "body": { "type": "string", "description": "Plain text." },
                    "confirmation_id": confirmation_id(),
                }),
                &["to", "subject", "body"],
            ),
        },
        Def {
            name: names::REPLY,
            title: "Reply and send",
            description: "Reply to a message and send it: recipients and subject are derived from the original, which is quoted below the reply. To prepare a reply without sending, use create_draft with reply_to_message_id.",
            schema: object(
                json!({
                    "account": account(),
                    "message_id": { "type": "string", "description": "The message being replied to." },
                    "body": { "type": "string", "minLength": 1, "description": "Plain text of the reply (without the quote)." },
                    "reply_all": { "type": "boolean", "description": "Default false." },
                    "confirmation_id": confirmation_id(),
                }),
                &["message_id", "body"],
            ),
        },
        Def {
            name: names::TRASH,
            title: "Move to Trash",
            description: "Move conversations to Trash (Gmail deletes them after 30 days).",
            schema: object(
                json!({
                    "account": account(),
                    "thread_ids": thread_ids(),
                    "confirmation_id": confirmation_id(),
                }),
                &["thread_ids"],
            ),
        },
        Def {
            name: names::DELETE_LABEL,
            title: "Delete a label",
            description: "Delete a user label from an account. Conversations keep their mail and only lose the label; sub-labels are kept.",
            schema: object(
                json!({
                    "account": account(),
                    "label": { "type": "string", "description": "Label name or id." },
                    "confirmation_id": confirmation_id(),
                }),
                &["label"],
            ),
        },
    ]
}

fn annotations(name: &str, access: ToolAccess) -> Value {
    let read_only = access == ToolAccess::Read;
    let destructive = matches!(
        access,
        ToolAccess::Guarded(GuardedAction::Trash | GuardedAction::DeleteLabel)
    );
    let outbound = matches!(access, ToolAccess::Guarded(GuardedAction::Send));
    let idempotent = read_only
        || matches!(
            name,
            names::ARCHIVE
                | names::MARK_READ
                | names::MARK_UNREAD
                | names::STAR
                | names::MODIFY_LABELS
                | names::SET_LABEL_COLOR
                | names::UPDATE_DRAFT
                | names::TRASH
        );
    json!({
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        // Sending reaches people outside; everything else stays within the
        // user's own mailbox.
        "openWorldHint": outbound,
    })
}

/// The `tools` array of a `tools/list` result, in the order of
/// [`romail_core::mcp::tools::ALL`].
pub fn definitions() -> Vec<Value> {
    let defs = defs();
    names::ALL
        .iter()
        .filter_map(|(name, access)| {
            let def = defs.iter().find(|d| d.name == *name)?;
            let mut description = def.description.to_owned();
            if matches!(access, ToolAccess::Guarded(_)) {
                description.push_str(GUARDED_NOTE);
            }
            let mut tool = Map::new();
            tool.insert("name".into(), json!(def.name));
            tool.insert("title".into(), json!(def.title));
            tool.insert("description".into(), json!(description));
            tool.insert("inputSchema".into(), def.schema.clone());
            tool.insert("annotations".into(), annotations(name, *access));
            Some(Value::Object(tool))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_core_tool_is_defined_exactly_once() {
        let tools = definitions();
        assert_eq!(tools.len(), names::ALL.len());
        assert_eq!(
            defs().len(),
            names::ALL.len(),
            "a definition has no core entry"
        );
        for ((name, access), tool) in names::ALL.iter().zip(&tools) {
            assert_eq!(tool["name"], *name);
            let schema = &tool["inputSchema"];
            assert_eq!(schema["type"], "object", "{name}");
            assert_eq!(schema["additionalProperties"], false, "{name}");
            let props = schema["properties"].as_object().unwrap();
            for required in schema["required"].as_array().unwrap() {
                assert!(
                    props.contains_key(required.as_str().unwrap()),
                    "{name}: {required}"
                );
            }
            // Exactly the guarded tools take a confirmation id and explain
            // the pending flow.
            let guarded = matches!(access, ToolAccess::Guarded(_));
            assert_eq!(props.contains_key("confirmation_id"), guarded, "{name}");
            assert_eq!(
                tool["description"]
                    .as_str()
                    .unwrap()
                    .contains("pending_confirmation"),
                guarded,
                "{name}"
            );
            assert_eq!(
                tool["annotations"]["readOnlyHint"],
                *access == ToolAccess::Read,
                "{name}"
            );
            let n = name.len();
            assert!((1..=128).contains(&n));
        }
        assert_eq!(
            tools
                .iter()
                .filter(|t| t["annotations"]["destructiveHint"] == true)
                .count(),
            2
        );
        assert_eq!(
            tools
                .iter()
                .filter(|t| t["annotations"]["openWorldHint"] == true)
                .count(),
            3
        );
    }
}

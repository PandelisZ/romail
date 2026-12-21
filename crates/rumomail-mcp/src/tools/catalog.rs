//! The complete tool table: the tools of [`rumomail_core::mcp::tools::ALL`]
//! followed by the ones added for snooze, mute, send later, the outbox,
//! filters, contacts, unsubscribe, (round 4) the Waiting list and the
//! contacts CRM (`get_contact`).
//!
//! The second group lives here, and not in core's table, only because of
//! who owned which file when it was written; the two are one list to
//! everything in this crate ([`all`], [`access`]). Every tool, old or new,
//! goes through the same pipeline in `guard`.
//!
//! The new guarded tools are mapped onto the three existing policies so the
//! user's settings govern them without a new switch:
//!
//! | Tool | Policy | Why |
//! |---|---|---|
//! | `schedule_send` | Send | mail leaves (later) |
//! | `unsubscribe` | Send, and **always asks** | contacts a third party; the service contract requires an explicit user action, so `Allow` does not skip the question |
//! | `create_filter` | Trash | a standing rule that can delete or hide future mail |
//! | `delete_filter` | Delete label | removes a piece of the account's configuration |
//! | `retry_mutation` | Send, **only when the failed entry is a send** | the retried message leaves at once, with no undo window |

use rumomail_core::mcp::{GuardedAction, ToolAccess, tools as core};

pub const LIST_CONTACTS: &str = "list_contacts";
/// One person: the mail facts, the user's CRM notes and the statistics.
pub const GET_CONTACT: &str = "get_contact";
pub const LIST_OUTBOX: &str = "list_outbox";
pub const LIST_FILTERS: &str = "list_filters";
pub const SNOOZE: &str = "snooze";
pub const UNSNOOZE: &str = "unsnooze";
pub const MUTE: &str = "mute";
pub const CANCEL_SCHEDULED: &str = "cancel_scheduled";
pub const RETRY_MUTATION: &str = "retry_mutation";
pub const SCHEDULE_SEND: &str = "schedule_send";
pub const UNSUBSCRIBE: &str = "unsubscribe";
pub const CREATE_FILTER: &str = "create_filter";
pub const DELETE_FILTER: &str = "delete_filter";
/// **(A16)** The Waiting-for-reply list.
pub const LIST_WAITING: &str = rumomail_core::canvas::LIST_WAITING_TOOL;

/// The tools that are not in core's table, with the access each needs.
pub const EXTRA: [(&str, ToolAccess); 14] = [
    (LIST_CONTACTS, ToolAccess::Read),
    (GET_CONTACT, ToolAccess::Read),
    (LIST_OUTBOX, ToolAccess::Read),
    (LIST_FILTERS, ToolAccess::Read),
    (SNOOZE, ToolAccess::Write),
    (UNSNOOZE, ToolAccess::Write),
    (MUTE, ToolAccess::Write),
    (CANCEL_SCHEDULED, ToolAccess::Write),
    (RETRY_MUTATION, ToolAccess::Write),
    (SCHEDULE_SEND, ToolAccess::Guarded(GuardedAction::Send)),
    (UNSUBSCRIBE, ToolAccess::Guarded(GuardedAction::Send)),
    (CREATE_FILTER, ToolAccess::Guarded(GuardedAction::Trash)),
    (
        DELETE_FILTER,
        ToolAccess::Guarded(GuardedAction::DeleteLabel),
    ),
    (LIST_WAITING, ToolAccess::Read),
];

/// Every tool the server offers, in `tools/list` order.
pub fn all() -> impl Iterator<Item = (&'static str, ToolAccess)> {
    core::ALL.into_iter().chain(EXTRA)
}

/// The access a tool needs; `None` for an unknown tool name.
pub fn access(name: &str) -> Option<ToolAccess> {
    all().find(|(n, _)| *n == name).map(|(_, a)| a)
}

/// Tools whose guarded action is confirmed in the app even when its policy
/// is `Allow` (`Deny` and read-only mode still refuse them outright).
pub fn always_asks(name: &str) -> bool {
    name == UNSUBSCRIBE
}

/// A write tool that turns into a guarded one for some arguments: when its
/// plan carries confirmation text, the call is subject to this action's
/// policy. Such tools accept `confirmation_id`.
pub fn escalation(name: &str) -> Option<GuardedAction> {
    (name == RETRY_MUTATION).then_some(GuardedAction::Send)
}

/// Whether the tool takes `confirmation_id`.
pub fn takes_confirmation(name: &str) -> bool {
    matches!(access(name), Some(ToolAccess::Guarded(_))) || escalation(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_consistent() {
        let mut names: Vec<&str> = all().map(|(n, _)| n).collect();
        let count = names.len();
        assert_eq!(count, core::ALL.len() + EXTRA.len());
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "duplicate tool name");
        // Core's tools keep their access.
        for (name, wanted) in core::ALL {
            assert_eq!(access(name), Some(wanted), "{name}");
        }
        assert_eq!(access("get_oauth_token"), None);
        assert_eq!(access("get_app_password"), None);
        assert_eq!(access("get_one_time_code"), None);
    }

    #[test]
    fn outbound_and_destructive_additions_are_guarded() {
        for (name, action) in [
            (SCHEDULE_SEND, GuardedAction::Send),
            (UNSUBSCRIBE, GuardedAction::Send),
            (CREATE_FILTER, GuardedAction::Trash),
            (DELETE_FILTER, GuardedAction::DeleteLabel),
        ] {
            assert_eq!(access(name), Some(ToolAccess::Guarded(action)), "{name}");
            assert!(takes_confirmation(name));
        }
        // With the default settings every one of them asks in the app.
        let cfg = rumomail_core::mcp::McpConfig {
            enabled: true,
            ..Default::default()
        };
        for (name, tool_access) in EXTRA {
            let verdict = cfg.verdict(tool_access);
            let guarded = matches!(tool_access, ToolAccess::Guarded(_));
            assert_eq!(
                matches!(verdict, rumomail_core::mcp::PolicyVerdict::Ask(_)),
                guarded,
                "{name}"
            );
        }
        assert!(always_asks(UNSUBSCRIBE));
        assert!(!always_asks(SCHEDULE_SEND));
        assert_eq!(escalation(RETRY_MUTATION), Some(GuardedAction::Send));
        assert!(takes_confirmation(RETRY_MUTATION));
        assert!(!takes_confirmation(SNOOZE));
        assert!(!takes_confirmation(core::ARCHIVE));
        for (name, tool_access) in EXTRA {
            if name.starts_with("list_") {
                assert_eq!(tool_access, ToolAccess::Read, "{name}");
            }
        }
    }
}

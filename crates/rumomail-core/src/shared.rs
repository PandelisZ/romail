//! Shared labels: one app-level label spanning several accounts.
//!
//! A [`SharedLabel`] has a name and a colour of its own and is **linked** to
//! one ordinary Gmail user label in each participating account. It is purely
//! local metadata (Gmail knows nothing about it); the linked Gmail labels are
//! what actually sits on messages, so everything keeps working in Gmail's
//! own clients and survives a reinstall (links are re-offered by name, see
//! [`suggest_shared_labels`]).
//!
//! Rules every crate follows:
//!
//! * **Matching is by name**, case-insensitively
//!   ([`crate::labels::label_names_match`]), against the account's user
//!   labels. Linking an account that has no label of that name creates one
//!   there (queued through the outbox as `Mutation::CreateLabel`, so it works
//!   offline; the link holds the `local:` label id until Gmail assigns one
//!   and `MailStore::rebind_label` rewrites it).
//! * **One link per account** per shared label, and a Gmail label belongs to
//!   at most one shared label.
//! * **Listing**: `MailboxView::SharedLabel(id)` is the union of the linked
//!   labels' threads, restricted to the query's `AccountScope`, in the usual
//!   total order. Counts are the sums over the links.
//! * **Applying** to a thread adds/removes the label linked in *that
//!   thread's* account (`MailAction::ModifySharedLabels`); if the account is
//!   not linked yet, the service links it first ("created on first use").
//! * **Search**: `label:<name>` with `AccountScope::All` resolves the name in
//!   every account independently, so it spans accounts whether or not a
//!   shared label exists; a shared label's name always resolves to its links
//!   (even if a linked Gmail label has since been renamed in Gmail).
//! * **Renaming** a shared label renames the linked Gmail labels; **colour**
//!   is local by default and can optionally be pushed to the linked labels
//!   where Gmail's palette allows.
//! * Deleting a shared label removes only the app-level object unless the
//!   user asks for the Gmail labels to be deleted too. Deleting a linked
//!   Gmail label (here or in Gmail) removes that link; removing an account
//!   removes its links. A shared label may end up with one link or none; it
//!   stays until the user deletes it.

use crate::ids::{AccountId, LabelId, SharedLabelId};
use crate::labels::label_names_match;
use crate::model::{Label, LabelColor};
use crate::mutation::LabelDelta;
use serde::{Deserialize, Serialize};

/// The Gmail label standing in for a shared label in one account.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SharedLabelLink {
    pub account_id: AccountId,
    /// May be a `local:` id while the label's creation is still queued.
    pub label_id: LabelId,
}

/// An app-level label spanning accounts. See the module docs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedLabel {
    pub id: SharedLabelId,
    pub name: String,
    /// The colour shown for this label and, in merged views, for its linked
    /// labels (it takes precedence over their own colours there).
    pub color: Option<LabelColor>,
    /// Order in the sidebar's "Shared labels" section (0-based, dense).
    pub position: u32,
    pub show_in_sidebar: bool,
    /// Ordered by account position.
    pub links: Vec<SharedLabelLink>,
    /// Sum of the linked labels' thread counts; computed by the store.
    pub threads_total: u32,
    /// Sum of the linked labels' unread counts; computed by the store.
    pub threads_unread: u32,
}

impl SharedLabel {
    /// The Gmail label linked in `account`, if that account participates.
    pub fn label_in(&self, account: AccountId) -> Option<&LabelId> {
        self.links
            .iter()
            .find(|l| l.account_id == account)
            .map(|l| &l.label_id)
    }

    pub fn includes_account(&self, account: AccountId) -> bool {
        self.label_in(account).is_some()
    }

    pub fn accounts(&self) -> impl Iterator<Item = AccountId> + '_ {
        self.links.iter().map(|l| l.account_id)
    }

    /// Whether `label` (of any account) is one of this shared label's links.
    pub fn links_label(&self, account: AccountId, label: &LabelId) -> bool {
        self.label_in(account) == Some(label)
    }
}

/// Input for creating a shared label or editing its name/colour.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedLabelSpec {
    pub name: String,
    pub color: Option<LabelColor>,
}

/// Same-named labels in several accounts that could be merged into a shared
/// label, or an existing shared label that could take in another account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedLabelSuggestion {
    /// The name, in the casing of the existing shared label or else of the
    /// first member.
    pub name: String,
    /// `Some` when a shared label of this name already exists and `members`
    /// are the not-yet-linked labels it could absorb.
    pub existing: Option<SharedLabelId>,
    /// The unlinked labels, ordered by account id. For a new shared label
    /// there are at least two, from different accounts.
    pub members: Vec<SharedLabelLink>,
}

/// The shared label a Gmail label is linked to, if any.
pub fn shared_label_of<'a>(
    shared: &'a [SharedLabel],
    account: AccountId,
    label: &LabelId,
) -> Option<&'a SharedLabel> {
    shared.iter().find(|s| s.links_label(account, label))
}

/// Offer merges: `labels` is every account's label list concatenated (system
/// labels are ignored), `shared` the existing shared labels.
///
/// * User labels with the same name in two or more accounts, none of them
///   linked to anything, become a suggestion for a new shared label.
/// * An unlinked user label named like an existing shared label, in an
///   account that shared label does not cover yet, becomes a suggestion to
///   extend it.
///
/// Output is sorted by name (case-insensitive) and is deterministic.
pub fn suggest_shared_labels(
    labels: &[Label],
    shared: &[SharedLabel],
) -> Vec<SharedLabelSuggestion> {
    let mut unlinked: Vec<&Label> = labels
        .iter()
        .filter(|l| !l.is_system() && shared_label_of(shared, l.account_id, &l.id).is_none())
        .collect();
    unlinked.sort_by(|a, b| {
        (a.name.to_lowercase(), a.account_id, &a.id).cmp(&(
            b.name.to_lowercase(),
            b.account_id,
            &b.id,
        ))
    });

    let mut out: Vec<SharedLabelSuggestion> = Vec::new();
    let mut i = 0;
    while i < unlinked.len() {
        let mut j = i + 1;
        while j < unlinked.len() && label_names_match(&unlinked[j].name, &unlinked[i].name) {
            j += 1;
        }
        let group = &unlinked[i..j];
        let existing = shared
            .iter()
            .find(|s| label_names_match(&s.name, &group[0].name));
        // One label per account (Gmail does not allow two labels of the same
        // name in an account, but be robust to a stale cache).
        let mut members: Vec<SharedLabelLink> = Vec::new();
        for label in group {
            let covered = existing.is_some_and(|s| s.includes_account(label.account_id));
            if !covered && !members.iter().any(|m| m.account_id == label.account_id) {
                members.push(SharedLabelLink {
                    account_id: label.account_id,
                    label_id: label.id.clone(),
                });
            }
        }
        match existing {
            Some(s) if !members.is_empty() => out.push(SharedLabelSuggestion {
                name: s.name.clone(),
                existing: Some(s.id),
                members,
            }),
            None if members.len() >= 2 => out.push(SharedLabelSuggestion {
                name: group[0].name.clone(),
                existing: None,
                members,
            }),
            _ => {}
        }
        i = j;
    }
    out
}

/// Result of translating shared-label changes into one account's labels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedSharedDelta {
    /// The Gmail-label delta for threads of the account.
    pub delta: LabelDelta,
    /// Shared labels to **add** that have no link in the account yet: the
    /// service must link (find-or-create by name) and resolve again.
    /// Removals of unlinked shared labels are simply no-ops.
    pub unlinked: Vec<SharedLabelId>,
}

/// Translate "add these shared labels, remove those" into the label delta
/// for threads of `account`. Unknown shared-label ids are ignored.
pub fn resolve_shared_delta(
    shared: &[SharedLabel],
    account: AccountId,
    add: &[SharedLabelId],
    remove: &[SharedLabelId],
) -> ResolvedSharedDelta {
    let mut out = ResolvedSharedDelta::default();
    let find = |id: &SharedLabelId| shared.iter().find(|s| &s.id == id);
    for id in add {
        match find(id).map(|s| s.label_in(account)) {
            Some(Some(label)) if !out.delta.add.contains(label) => {
                out.delta.add.push(label.clone())
            }
            Some(None) if !out.unlinked.contains(id) => out.unlinked.push(*id),
            _ => {}
        }
    }
    for id in remove {
        if let Some(Some(label)) = find(id).map(|s| s.label_in(account))
            && !out.delta.remove.contains(label)
            && !out.delta.add.contains(label)
        {
            out.delta.remove.push(label.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LabelKind, LabelPrefs};

    fn label(account: i64, id: &str, name: &str) -> Label {
        Label {
            account_id: AccountId(account),
            id: LabelId::new(id),
            name: name.into(),
            kind: if id.starts_with("Label_") || id.starts_with("local:") {
                LabelKind::User
            } else {
                LabelKind::System
            },
            color: None,
            show_in_sidebar: true,
            threads_total: 0,
            threads_unread: 0,
            local: LabelPrefs::default(),
        }
    }

    fn shared(id: i64, name: &str, links: &[(i64, &str)]) -> SharedLabel {
        SharedLabel {
            id: SharedLabelId(id),
            name: name.into(),
            color: None,
            position: 0,
            show_in_sidebar: true,
            links: links
                .iter()
                .map(|(a, l)| SharedLabelLink {
                    account_id: AccountId(*a),
                    label_id: LabelId::new(*l),
                })
                .collect(),
            threads_total: 0,
            threads_unread: 0,
        }
    }

    #[test]
    fn lookup_helpers() {
        let s = shared(1, "Receipts", &[(1, "Label_1"), (2, "Label_7")]);
        assert_eq!(s.label_in(AccountId(2)), Some(&LabelId::new("Label_7")));
        assert_eq!(s.label_in(AccountId(3)), None);
        assert!(s.includes_account(AccountId(1)));
        assert_eq!(
            s.accounts().collect::<Vec<_>>(),
            vec![AccountId(1), AccountId(2)]
        );
        let all = [s];
        assert_eq!(
            shared_label_of(&all, AccountId(2), &LabelId::new("Label_7")).map(|s| s.id),
            Some(SharedLabelId(1))
        );
        // The same label id in another account is a different label.
        assert!(shared_label_of(&all, AccountId(1), &LabelId::new("Label_7")).is_none());
    }

    #[test]
    fn suggestions_for_new_and_existing_shared_labels() {
        let labels = vec![
            label(1, "INBOX", "INBOX"),
            label(2, "INBOX", "INBOX"),
            label(1, "Label_1", "Receipts"),
            label(2, "Label_7", "receipts"),
            label(3, "Label_2", "RECEIPTS"),
            label(1, "Label_2", "Travel"),
            label(2, "Label_8", "Travel"),
            label(1, "Label_3", "Only here"),
            label(1, "Label_4", "Clients"),
            label(2, "Label_9", "Clients"),
            label(3, "Label_5", "clients"),
        ];
        // "Clients" is already shared across accounts 1 and 2.
        let existing = vec![shared(5, "Clients", &[(1, "Label_4"), (2, "Label_9")])];
        let got = suggest_shared_labels(&labels, &existing);
        assert_eq!(
            got,
            vec![
                SharedLabelSuggestion {
                    name: "Clients".into(),
                    existing: Some(SharedLabelId(5)),
                    members: vec![SharedLabelLink {
                        account_id: AccountId(3),
                        label_id: LabelId::new("Label_5"),
                    }],
                },
                SharedLabelSuggestion {
                    name: "Receipts".into(),
                    existing: None,
                    members: vec![
                        SharedLabelLink {
                            account_id: AccountId(1),
                            label_id: LabelId::new("Label_1"),
                        },
                        SharedLabelLink {
                            account_id: AccountId(2),
                            label_id: LabelId::new("Label_7"),
                        },
                        SharedLabelLink {
                            account_id: AccountId(3),
                            label_id: LabelId::new("Label_2"),
                        },
                    ],
                },
                SharedLabelSuggestion {
                    name: "Travel".into(),
                    existing: None,
                    members: vec![
                        SharedLabelLink {
                            account_id: AccountId(1),
                            label_id: LabelId::new("Label_2"),
                        },
                        SharedLabelLink {
                            account_id: AccountId(2),
                            label_id: LabelId::new("Label_8"),
                        },
                    ],
                },
            ]
        );
        // System labels never produce suggestions, and nothing is offered
        // once everything is linked.
        let all_linked = vec![
            shared(
                5,
                "Clients",
                &[(1, "Label_4"), (2, "Label_9"), (3, "Label_5")],
            ),
            shared(
                6,
                "Receipts",
                &[(1, "Label_1"), (2, "Label_7"), (3, "Label_2")],
            ),
            shared(7, "Travel", &[(1, "Label_2"), (2, "Label_8")]),
        ];
        assert!(suggest_shared_labels(&labels, &all_linked).is_empty());
    }

    #[test]
    fn shared_delta_resolution() {
        let all = vec![
            shared(1, "Receipts", &[(1, "Label_1"), (2, "Label_7")]),
            shared(2, "Travel", &[(1, "Label_2")]),
        ];
        let r = resolve_shared_delta(
            &all,
            AccountId(1),
            &[SharedLabelId(1), SharedLabelId(1), SharedLabelId(99)],
            &[SharedLabelId(2)],
        );
        assert_eq!(r.delta, LabelDelta::new(&["Label_1"], &["Label_2"]));
        assert!(r.unlinked.is_empty());

        // Account 2 has no "Travel" link: adding needs a link first, removing
        // is a no-op.
        let r = resolve_shared_delta(&all, AccountId(2), &[SharedLabelId(2)], &[SharedLabelId(2)]);
        assert!(r.delta.is_empty());
        assert_eq!(r.unlinked, vec![SharedLabelId(2)]);

        // Add wins over remove of the same label.
        let r = resolve_shared_delta(&all, AccountId(2), &[SharedLabelId(1)], &[SharedLabelId(1)]);
        assert_eq!(r.delta, LabelDelta::new(&["Label_7"], &[]));
    }
}

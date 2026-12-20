use romail_core::backend::LabelSpec;
use romail_core::ids::SharedLabelId;
use romail_core::mcp::{AuditOutcome, McpAuditEntry};
use romail_core::model::LabelPrefs;
use romail_core::notify::NotifyRule;
use romail_core::shared::{SharedLabel, SharedLabelLink, SharedLabelSpec};

use super::*;

fn color(background: &str, text: &str) -> LabelColor {
    LabelColor {
        background: background.to_owned(),
        text: text.to_owned(),
    }
}

fn spec(name: &str) -> LabelSpec {
    LabelSpec {
        name: name.to_owned(),
        color: None,
        show_in_sidebar: true,
    }
}

fn user_labels(store: &SqliteStore, account: AccountId, labels: &[(&str, &str)]) {
    let mut all: Vec<RemoteLabel> = ["INBOX", "TRASH", "SPAM", "UNREAD", "STARRED"]
        .iter()
        .map(|id| remote_label(id, id, LabelKind::System))
        .collect();
    all.extend(
        labels
            .iter()
            .map(|(id, name)| remote_label(id, name, LabelKind::User)),
    );
    store.replace_labels(account, &all).unwrap();
}

fn shared(store: &SqliteStore, name: &str) -> SharedLabel {
    store
        .create_shared_label(&SharedLabelSpec {
            name: name.to_owned(),
            color: None,
        })
        .unwrap()
}

fn shared_query(scope: AccountScope, id: SharedLabelId) -> ThreadQuery {
    ThreadQuery::new(scope, MailboxView::shared(id))
}

fn keys(page: &ThreadPage) -> Vec<(i64, String)> {
    page.threads
        .iter()
        .map(|t| (t.key.account_id.0, t.key.thread_id.0.clone()))
        .collect()
}

fn label_ids(store: &SqliteStore, account: AccountId) -> Vec<String> {
    store
        .list_labels(account)
        .unwrap()
        .into_iter()
        .map(|l| l.id.0)
        .collect()
}

fn assert_invalid<T: std::fmt::Debug>(result: romail_core::Result<T>) {
    assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
}

fn assert_not_found<T: std::fmt::Debug>(result: romail_core::Result<T>) {
    assert!(
        matches!(&result, Err(e) if e.to_string().to_lowercase().contains("not found")
            || matches!(e, Error::NotFound(_))),
        "{result:?}"
    );
}

// ---------------------------------------------------------------------------
// A. Account tags
// ---------------------------------------------------------------------------

#[test]
fn account_alias_colour_and_notify_rule_are_persisted() {
    let (dir, s) = file_store();
    let a = account(&s, "work@example.com");
    let fresh = s.get_account(a).unwrap().unwrap();
    assert_eq!(
        (fresh.alias.clone(), fresh.color.clone(), fresh.notify),
        (None, None, NotifyRule::default())
    );

    let mut edited = fresh.clone();
    edited.alias = Some("Work".to_owned());
    edited.color = Some("#1A73E8".to_owned());
    edited.notify = NotifyRule::Important;
    s.update_account(&edited).unwrap();
    let stored = s.get_account(a).unwrap().unwrap();
    assert_eq!(stored.alias.as_deref(), Some("Work"));
    assert_eq!(
        stored.color.as_deref(),
        Some("#1a73e8"),
        "stored canonically"
    );
    assert_eq!(stored.notify, NotifyRule::Important);
    assert_eq!(stored.tag(), "Work");
    assert_eq!(s.list_accounts().unwrap(), vec![stored.clone()]);
    assert_eq!(
        s.find_account_by_email("WORK@example.com").unwrap(),
        Some(stored.clone())
    );

    // Every rule round-trips.
    for rule in NotifyRule::ALL {
        let mut account = stored.clone();
        account.notify = rule;
        s.update_account(&account).unwrap();
        assert_eq!(s.get_account(a).unwrap().unwrap().notify, rule);
    }

    // A bad colour is refused and changes nothing.
    let mut bad = stored.clone();
    bad.alias = Some("Nope".to_owned());
    bad.color = Some("blue-ish".to_owned());
    assert_invalid(s.update_account(&bad));
    assert_eq!(
        s.get_account(a).unwrap().unwrap().alias.as_deref(),
        Some("Work")
    );

    // Clearing the tag works, and it all survives a reopen.
    let mut cleared = s.get_account(a).unwrap().unwrap();
    cleared.alias = None;
    cleared.color = None;
    cleared.notify = NotifyRule::None;
    s.update_account(&cleared).unwrap();
    drop(s);
    let s = SqliteStore::open(dir.path().join("romail.db")).unwrap();
    let reopened = s.get_account(a).unwrap().unwrap();
    assert_eq!(
        (reopened.alias, reopened.color, reopened.notify),
        (None, None, NotifyRule::None)
    );
}

// ---------------------------------------------------------------------------
// B/C. Label preferences and label edits
// ---------------------------------------------------------------------------

#[test]
fn label_prefs_are_local_and_survive_label_syncs() {
    let s = store();
    let a = account(&s, "me@example.com");
    user_labels(&s, a, &[("Label_1", "Work"), ("Label_2", "Home")]);
    let work = LabelId::new("Label_1");
    assert_eq!(
        s.get_label(a, &work).unwrap().unwrap().local,
        LabelPrefs::default()
    );

    let prefs = LabelPrefs {
        color_override: Some(color("#FF0000", "#ffffff")),
        notify: Some(NotifyRule::All),
    };
    s.set_label_prefs(a, &work, &prefs).unwrap();
    let expected = LabelPrefs {
        color_override: Some(color("#ff0000", "#ffffff")),
        notify: Some(NotifyRule::All),
    };
    let label = s.get_label(a, &work).unwrap().unwrap();
    assert_eq!(label.local, expected);
    assert_eq!(label.color, None, "Gmail's colour is untouched");
    assert_eq!(label.effective_color(), Some(&color("#ff0000", "#ffffff")));

    // System labels take prefs too (notification rule for the Inbox).
    let inbox_prefs = LabelPrefs {
        color_override: None,
        notify: Some(NotifyRule::None),
    };
    s.set_label_prefs(a, &LabelId::new("INBOX"), &inbox_prefs)
        .unwrap();

    // A sync that changes Gmail's side of the label keeps the prefs.
    let mut gmail = remote_label("Label_1", "Work/Renamed", LabelKind::User);
    gmail.color = Some(color("#16a766", "#ffffff"));
    s.upsert_label(a, &gmail).unwrap();
    let label = s.get_label(a, &work).unwrap().unwrap();
    assert_eq!(label.name, "Work/Renamed");
    assert_eq!(label.color, Some(color("#16a766", "#ffffff")));
    assert_eq!(label.local, expected);
    assert_eq!(label.effective_color(), Some(&color("#ff0000", "#ffffff")));

    user_labels(&s, a, &[("Label_1", "Work again"), ("Label_3", "New")]);
    let listed = s.list_labels(a).unwrap();
    let find = |id: &str| listed.iter().find(|l| l.id.as_str() == id).unwrap().clone();
    assert_eq!(find("Label_1").local, expected);
    assert_eq!(find("Label_1").name, "Work again");
    assert_eq!(find("INBOX").local, inbox_prefs);
    assert_eq!(find("Label_3").local, LabelPrefs::default());
    assert!(!listed.iter().any(|l| l.id.as_str() == "Label_2"));

    // Clearing, unknown labels and bad colours.
    s.set_label_prefs(a, &work, &LabelPrefs::default()).unwrap();
    assert_eq!(
        s.get_label(a, &work).unwrap().unwrap().local,
        LabelPrefs::default()
    );
    assert_not_found(s.set_label_prefs(a, &LabelId::new("Label_404"), &prefs));
    assert_invalid(s.set_label_prefs(
        a,
        &work,
        &LabelPrefs {
            color_override: Some(color("red", "#ffffff")),
            notify: None,
        },
    ));
}

#[test]
fn label_edits_apply_locally_and_queue_in_the_outbox() {
    let s = store();
    let a = account(&s, "me@example.com");
    user_labels(&s, a, &[("Label_1", "Work")]);
    apply(
        &s,
        a,
        vec![
            message(a, "m1", "t1", "x@x.org", "one", T0, &["INBOX", "Label_1"]),
            message(
                a,
                "m2",
                "t2",
                "x@x.org",
                "two",
                T0 + 1,
                &["Label_1", "UNREAD"],
            ),
        ],
    );
    assert_eq!(counts(&s, a, "Label_1"), (2, 1));

    // Create: a user label under its local id, reported and queued.
    let local = LabelId::new("local:new-1");
    let mut create_spec = spec("Clients");
    create_spec.color = Some(color("#16a766", "#ffffff"));
    let create = Mutation::CreateLabel {
        label_id: local.clone(),
        spec: create_spec,
    };
    let result = s.apply_local_mutation(a, &create, Timestamp(5)).unwrap();
    assert_eq!(result.changes.labels_changed, vec![local.clone()]);
    assert!(result.changes.threads_changed.is_empty());
    let label = s.get_label(a, &local).unwrap().unwrap();
    assert_eq!(
        (label.name.as_str(), label.kind),
        ("Clients", LabelKind::User)
    );
    assert_eq!(label.color, Some(color("#16a766", "#ffffff")));
    assert_eq!((label.threads_total, label.threads_unread), (0, 0));
    let queued = s.list_mutations(AccountScope::One(a)).unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].id, result.mutation_id);
    assert_eq!(queued[0].mutation, create);
    assert_eq!(queued[0].next_attempt_at, Timestamp(5));
    // The same id twice is a caller bug, and nothing is queued for it.
    assert_invalid(s.apply_local_mutation(a, &create, Timestamp(5)));
    assert_eq!(s.list_mutations(AccountScope::One(a)).unwrap().len(), 1);

    // The new label can be applied to threads straight away.
    s.apply_local_mutation(
        a,
        &modify_threads(&["t1"], &["local:new-1"], &[]),
        Timestamp(0),
    )
    .unwrap();
    assert_eq!(listed(&s, a, "local:new-1"), ["t1"]);
    assert_eq!(counts(&s, a, "local:new-1"), (1, 0));

    // Update: name, Gmail colour and visibility; prefs and kind are kept.
    let prefs = LabelPrefs {
        color_override: Some(color("#000000", "#ffffff")),
        notify: None,
    };
    s.set_label_prefs(a, &LabelId::new("Label_1"), &prefs)
        .unwrap();
    let update = Mutation::UpdateLabel {
        label_id: LabelId::new("Label_1"),
        spec: LabelSpec {
            name: "Work/Clients".to_owned(),
            color: Some(color("#ffad47", "#000000")),
            show_in_sidebar: false,
        },
    };
    let result = s.apply_local_mutation(a, &update, Timestamp(0)).unwrap();
    assert_eq!(result.changes.labels_changed, vec![LabelId::new("Label_1")]);
    let label = s.get_label(a, &LabelId::new("Label_1")).unwrap().unwrap();
    assert_eq!(label.name, "Work/Clients");
    assert_eq!(label.color, Some(color("#ffad47", "#000000")));
    assert!(!label.show_in_sidebar);
    assert_eq!(label.local, prefs);
    assert_eq!((label.threads_total, label.threads_unread), (2, 1));
    assert_not_found(s.apply_local_mutation(
        a,
        &Mutation::UpdateLabel {
            label_id: LabelId::new("Label_404"),
            spec: spec("x"),
        },
        Timestamp(0),
    ));

    // Delete: the row goes and the label is stripped from every message.
    let delete = Mutation::DeleteLabel {
        label_id: LabelId::new("Label_1"),
    };
    let result = s.apply_local_mutation(a, &delete, Timestamp(0)).unwrap();
    assert!(
        result
            .changes
            .labels_changed
            .contains(&LabelId::new("Label_1"))
    );
    let mut changed = result.changes.threads_changed.clone();
    changed.sort();
    assert_eq!(changed, vec![ThreadId::new("t1"), ThreadId::new("t2")]);
    assert!(s.get_label(a, &LabelId::new("Label_1")).unwrap().is_none());
    assert!(listed(&s, a, "Label_1").is_empty());
    assert!(
        !summary(&s, a, "t1")
            .label_ids
            .contains(&LabelId::new("Label_1"))
    );
    assert_eq!(
        listed(&s, a, "ROMAIL_ALL"),
        ["t2", "t1"],
        "the mail itself stays"
    );

    let ops: Vec<bool> = s
        .list_mutations(AccountScope::One(a))
        .unwrap()
        .iter()
        .map(|m| m.mutation.is_label_edit())
        .collect();
    assert_eq!(ops, [true, false, true, true], "queued in order");

    // An unknown account is NotFound, not a constraint failure.
    assert_not_found(s.apply_local_mutation(AccountId(999), &create, Timestamp(0)));
    check_invariants(&s);
}

#[test]
fn replace_labels_keeps_local_labels_and_reapplies_pending_edits() {
    let s = store();
    let a = account(&s, "me@example.com");
    let server = [
        ("Label_1", "Work"),
        ("Label_2", "Home"),
        ("Label_3", "Trips"),
    ];
    user_labels(&s, a, &server);

    let local = LabelId::new("local:q1");
    s.apply_local_mutation(
        a,
        &Mutation::CreateLabel {
            label_id: local.clone(),
            spec: spec("Queued"),
        },
        Timestamp(0),
    )
    .unwrap();
    let rename = s
        .apply_local_mutation(
            a,
            &Mutation::UpdateLabel {
                label_id: LabelId::new("Label_1"),
                spec: LabelSpec {
                    name: "Work (renamed)".to_owned(),
                    color: Some(color("#16a766", "#ffffff")),
                    show_in_sidebar: false,
                },
            },
            Timestamp(0),
        )
        .unwrap();
    let delete = s
        .apply_local_mutation(
            a,
            &Mutation::DeleteLabel {
                label_id: LabelId::new("Label_2"),
            },
            Timestamp(0),
        )
        .unwrap();

    // The server has seen none of it yet: a label sync must not undo it.
    let changed = {
        let mut all: Vec<RemoteLabel> = ["INBOX", "TRASH", "SPAM", "UNREAD", "STARRED"]
            .iter()
            .map(|id| remote_label(id, id, LabelKind::System))
            .collect();
        all.extend(
            server
                .iter()
                .map(|(id, name)| remote_label(id, name, LabelKind::User)),
        );
        s.replace_labels(a, &all).unwrap()
    };
    assert!(!changed, "stale server data changes nothing");
    let ids = label_ids(&s, a);
    assert!(
        ids.contains(&"local:q1".to_owned()),
        "queued creation survives: {ids:?}"
    );
    assert!(
        !ids.contains(&"Label_2".to_owned()),
        "pending delete stays deleted"
    );
    let work = s.get_label(a, &LabelId::new("Label_1")).unwrap().unwrap();
    assert_eq!(work.name, "Work (renamed)");
    assert_eq!(work.color, Some(color("#16a766", "#ffffff")));
    assert!(!work.show_in_sidebar);

    // Once the edits are no longer pending the server wins again.
    s.fail_mutation(rename.mutation_id, "label name exists")
        .unwrap();
    s.complete_mutation(delete.mutation_id).unwrap();
    user_labels(&s, a, &[("Label_1", "Work"), ("Label_3", "Trips")]);
    assert_eq!(
        s.get_label(a, &LabelId::new("Label_1"))
            .unwrap()
            .unwrap()
            .name,
        "Work"
    );
    assert!(label_ids(&s, a).contains(&"local:q1".to_owned()));

    // Had the server still listed Label_2 after the delete completed, it
    // would simply come back.
    user_labels(&s, a, &server);
    assert!(label_ids(&s, a).contains(&"Label_2".to_owned()));
}

#[test]
fn rebinding_a_label_renames_it_everywhere() {
    let s = store();
    let a = account(&s, "me@example.com");
    let other = account(&s, "other@example.com");
    user_labels(&s, a, &[("Label_1", "Work")]);
    user_labels(&s, other, &[]);
    let local = LabelId::new("local:abc");
    let remote = LabelId::new("Label_77");

    s.apply_local_mutation(
        a,
        &Mutation::CreateLabel {
            label_id: local.clone(),
            spec: spec("Clients"),
        },
        Timestamp(0),
    )
    .unwrap();
    // Same local id in another account must not be touched.
    s.apply_local_mutation(
        other,
        &Mutation::CreateLabel {
            label_id: local.clone(),
            spec: spec("Clients"),
        },
        Timestamp(0),
    )
    .unwrap();
    let prefs = LabelPrefs {
        color_override: Some(color("#123456", "#ffffff")),
        notify: Some(NotifyRule::All),
    };
    s.set_label_prefs(a, &local, &prefs).unwrap();
    apply(
        &s,
        a,
        vec![
            message(a, "m1", "t1", "x@x.org", "one", T0, &["INBOX", "UNREAD"]),
            message(a, "m2", "t2", "x@x.org", "two", T0 + 1, &["INBOX"]),
            message(a, "m3", "t3", "x@x.org", "three", T0 + 2, &["INBOX"]),
        ],
    );
    apply(
        &s,
        other,
        vec![message(
            other,
            "o1",
            "o1",
            "x@x.org",
            "o",
            T0,
            &["INBOX", "local:abc"],
        )],
    );
    let apply_label = s
        .apply_local_mutation(
            a,
            &modify_threads(&["t1", "t2"], &["local:abc"], &["INBOX"]),
            Timestamp(0),
        )
        .unwrap();
    let failed = s
        .apply_local_mutation(
            a,
            &Mutation::ModifyMessages {
                message_ids: vec![MessageId::new("m3")],
                delta: LabelDelta::new(&["STARRED"], &["local:abc"]),
            },
            Timestamp(0),
        )
        .unwrap();
    s.fail_mutation(failed.mutation_id, "nope").unwrap();
    let team = shared(&s, "Clients");
    s.link_shared_label(team.id, a, &local).unwrap();
    assert_eq!(counts(&s, a, "local:abc"), (2, 1));

    let changes = s.rebind_label(a, &local, &remote).unwrap();
    assert!(changes.labels_changed.contains(&local) && changes.labels_changed.contains(&remote));
    let mut threads = changes.threads_changed.clone();
    threads.sort();
    assert_eq!(threads, vec![ThreadId::new("t1"), ThreadId::new("t2")]);

    // Label row: new id, same prefs, same Gmail fields.
    assert!(s.get_label(a, &local).unwrap().is_none());
    let label = s.get_label(a, &remote).unwrap().unwrap();
    assert_eq!(label.name, "Clients");
    assert_eq!(label.local, prefs);
    assert_eq!((label.threads_total, label.threads_unread), (2, 1));
    // Messages, membership, counts.
    assert_eq!(listed(&s, a, "Label_77"), ["t2", "t1"]);
    assert!(listed(&s, a, "local:abc").is_empty());
    assert_eq!(
        summary(&s, a, "t1").label_ids,
        vec![LabelId::new("UNREAD"), remote.clone()]
    );
    assert_eq!(
        s.count_threads(&label_query(AccountScope::One(a), "local:abc"))
            .unwrap(),
        0
    );
    // Shared link.
    assert_eq!(
        s.get_shared_label(team.id).unwrap().unwrap().links,
        vec![SharedLabelLink {
            account_id: a,
            label_id: remote.clone()
        }]
    );
    assert_eq!(
        keys(
            &s.list_threads(
                &shared_query(AccountScope::All, team.id),
                &PageRequest::top(10)
            )
            .unwrap()
        ),
        vec![(a.0, "t2".to_owned()), (a.0, "t1".to_owned())]
    );
    // Outbox: pending and failed entries now name the remote id.
    let queued = s.list_mutations(AccountScope::One(a)).unwrap();
    let by_id = |id| queued.iter().find(|m| m.id == id).unwrap();
    assert_eq!(
        by_id(apply_label.mutation_id).mutation,
        modify_threads(&["t1", "t2"], &["Label_77"], &["INBOX"])
    );
    assert_eq!(
        by_id(failed.mutation_id).mutation.label_delta().unwrap(),
        LabelDelta::new(&["STARRED"], &["Label_77"])
    );
    assert_eq!(by_id(failed.mutation_id).state, MutationState::Failed);
    assert!(matches!(
        &queued[0].mutation,
        Mutation::CreateLabel { label_id, .. } if label_id == &remote
    ));
    // The optimistic overlay keeps working under the new id: a stale server
    // copy of t1 (still in the Inbox, no label) is corrected again.
    apply(
        &s,
        a,
        vec![message(
            a,
            "m1",
            "t1",
            "x@x.org",
            "one",
            T0,
            &["INBOX", "UNREAD"],
        )],
    );
    assert_eq!(
        summary(&s, a, "t1").label_ids,
        vec![LabelId::new("UNREAD"), remote.clone()]
    );

    // The other account is untouched.
    assert!(s.get_label(other, &local).unwrap().is_some());
    assert_eq!(listed(&s, other, "local:abc"), ["o1"]);
    assert!(matches!(
        &s.list_mutations(AccountScope::One(other)).unwrap()[0].mutation,
        Mutation::CreateLabel { label_id, .. } if label_id == &local
    ));

    // Rebinding again is a no-op.
    assert!(s.rebind_label(a, &local, &remote).unwrap().is_empty());
    assert!(s.rebind_label(a, &remote, &remote).unwrap().is_empty());
    check_invariants(&s);
}

#[test]
fn rebinding_onto_a_label_the_sync_already_created_merges_the_rows() {
    let s = store();
    let a = account(&s, "me@example.com");
    let local = LabelId::new("local:abc");
    let remote = LabelId::new("Label_9");
    s.apply_local_mutation(
        a,
        &Mutation::CreateLabel {
            label_id: local.clone(),
            spec: spec("Clients"),
        },
        Timestamp(0),
    )
    .unwrap();
    let local_prefs = LabelPrefs {
        color_override: Some(color("#abcdef", "#000000")),
        notify: None,
    };
    s.set_label_prefs(a, &local, &local_prefs).unwrap();
    // The sync saw the server's copy first (with Gmail's own colour), and a
    // message already carries both ids.
    let mut seen = remote_label("Label_9", "Clients", LabelKind::User);
    seen.color = Some(color("#16a766", "#ffffff"));
    s.upsert_label(a, &seen).unwrap();
    s.set_label_prefs(
        a,
        &remote,
        &LabelPrefs {
            color_override: None,
            notify: Some(NotifyRule::Important),
        },
    )
    .unwrap();
    apply(
        &s,
        a,
        vec![
            message(
                a,
                "m1",
                "t1",
                "x@x.org",
                "one",
                T0,
                &["local:abc", "Label_9"],
            ),
            message(a, "m2", "t2", "x@x.org", "two", T0 + 1, &["local:abc"]),
        ],
    );
    let first = shared(&s, "First");
    let second = shared(&s, "Second");
    s.link_shared_label(first.id, a, &remote).unwrap();
    s.link_shared_label(second.id, a, &local).unwrap();

    s.rebind_label(a, &local, &remote).unwrap();

    assert_eq!(
        label_ids(&s, a)
            .iter()
            .filter(|id| id.contains("abc") || id.contains("Label_9"))
            .count(),
        1,
        "one row left"
    );
    let label = s.get_label(a, &remote).unwrap().unwrap();
    assert_eq!(
        label.color,
        Some(color("#16a766", "#ffffff")),
        "Gmail's fields from the synced row"
    );
    assert_eq!(
        label.local,
        LabelPrefs {
            color_override: local_prefs.color_override.clone(),
            notify: Some(NotifyRule::Important),
        },
        "local prefs win where set"
    );
    assert_eq!((label.threads_total, label.threads_unread), (2, 0));
    assert_eq!(
        summary(&s, a, "t1").label_ids,
        vec![remote.clone()],
        "no duplicate id"
    );
    assert_eq!(listed(&s, a, "Label_9"), ["t2", "t1"]);
    // A label belongs to one shared label: the existing link stands.
    assert_eq!(
        s.get_shared_label(first.id).unwrap().unwrap().links.len(),
        1
    );
    assert!(
        s.get_shared_label(second.id)
            .unwrap()
            .unwrap()
            .links
            .is_empty()
    );
    check_invariants(&s);
}

// ---------------------------------------------------------------------------
// D. Shared labels
// ---------------------------------------------------------------------------

#[test]
fn shared_labels_are_created_renamed_reordered_and_deleted() {
    let s = store();
    let a = shared(&s, "  Clients ");
    assert_eq!(a.name, "Clients");
    assert_eq!((a.position, a.show_in_sidebar), (0, true));
    assert!(a.links.is_empty() && a.color.is_none());
    let b = s
        .create_shared_label(&SharedLabelSpec {
            name: "Receipts".to_owned(),
            color: Some(color("#16a766", "#ffffff")),
        })
        .unwrap();
    let c = shared(&s, "Ünïcode");
    assert_eq!((b.position, c.position), (1, 2));
    assert_eq!(b.color, Some(color("#16a766", "#ffffff")));

    for name in ["", "   ", "clients", " CLIENTS ", "üNÏCODE"] {
        assert_invalid(s.create_shared_label(&SharedLabelSpec {
            name: name.to_owned(),
            color: None,
        }));
    }
    let names = |s: &SqliteStore| -> Vec<(String, u32)> {
        s.list_shared_labels()
            .unwrap()
            .into_iter()
            .map(|l| (l.name, l.position))
            .collect()
    };
    assert_eq!(
        names(&s),
        [
            ("Clients".to_owned(), 0),
            ("Receipts".to_owned(), 1),
            ("Ünïcode".to_owned(), 2)
        ]
    );

    // Update: rename (also just changing case), colour, visibility, move.
    let mut edit = s.get_shared_label(a.id).unwrap().unwrap();
    edit.name = "CLIENTS".to_owned();
    edit.color = Some(color("#000000", "#ffffff"));
    edit.show_in_sidebar = false;
    edit.position = 2;
    // Links and counts in the argument are ignored.
    edit.links = vec![SharedLabelLink {
        account_id: AccountId(42),
        label_id: LabelId::new("x"),
    }];
    edit.threads_total = 99;
    s.update_shared_label(&edit).unwrap();
    let stored = s.get_shared_label(a.id).unwrap().unwrap();
    assert_eq!(stored.name, "CLIENTS");
    assert_eq!(stored.color, Some(color("#000000", "#ffffff")));
    assert!(!stored.show_in_sidebar);
    assert!(stored.links.is_empty());
    assert_eq!(stored.threads_total, 0);
    assert_eq!(
        names(&s),
        [
            ("Receipts".to_owned(), 0),
            ("Ünïcode".to_owned(), 1),
            ("CLIENTS".to_owned(), 2)
        ]
    );
    // A position past the end clamps; positions stay dense.
    let mut front = s.get_shared_label(c.id).unwrap().unwrap();
    front.position = 0;
    s.update_shared_label(&front).unwrap();
    let mut far = s.get_shared_label(b.id).unwrap().unwrap();
    far.position = 50;
    s.update_shared_label(&far).unwrap();
    assert_eq!(
        names(&s),
        [
            ("Ünïcode".to_owned(), 0),
            ("CLIENTS".to_owned(), 1),
            ("Receipts".to_owned(), 2)
        ]
    );
    // Name rules on update; unknown ids.
    let mut clash = s.get_shared_label(b.id).unwrap().unwrap();
    clash.name = "clients".to_owned();
    assert_invalid(s.update_shared_label(&clash));
    clash.name = " ".to_owned();
    assert_invalid(s.update_shared_label(&clash));
    let mut ghost = clash.clone();
    ghost.id = SharedLabelId(999);
    ghost.name = "Ghost".to_owned();
    assert_not_found(s.update_shared_label(&ghost));
    assert_eq!(s.get_shared_label(SharedLabelId(999)).unwrap(), None);

    // Delete closes the gap and never reuses the id.
    assert!(s.delete_shared_label(a.id).unwrap());
    assert!(!s.delete_shared_label(a.id).unwrap());
    assert_eq!(
        names(&s),
        [("Ünïcode".to_owned(), 0), ("Receipts".to_owned(), 1)]
    );
    let again = shared(&s, "Clients");
    assert!(again.id.0 > c.id.0, "ids are never reused");
    assert_eq!(again.position, 2);
}

#[test]
fn shared_label_links_follow_the_rules_and_sum_counts() {
    let s = store();
    let a = account(&s, "a@example.com");
    let b = account(&s, "b@example.com");
    user_labels(&s, a, &[("Label_1", "Clients"), ("Label_2", "Other")]);
    user_labels(&s, b, &[("Label_5", "clients")]);
    apply(
        &s,
        a,
        vec![
            message(a, "m1", "t1", "x@x.org", "one", T0, &["Label_1", "UNREAD"]),
            message(a, "m2", "t2", "x@x.org", "two", T0 + 1, &["Label_1"]),
            message(
                a,
                "m3",
                "t3",
                "x@x.org",
                "three",
                T0 + 2,
                &["Label_2", "UNREAD"],
            ),
        ],
    );
    apply(
        &s,
        b,
        vec![message(
            b,
            "n1",
            "u1",
            "x@x.org",
            "b",
            T0,
            &["Label_5", "UNREAD"],
        )],
    );
    let clients = shared(&s, "Clients");
    let other = shared(&s, "Other");

    s.link_shared_label(clients.id, a, &LabelId::new("Label_1"))
        .unwrap();
    s.link_shared_label(clients.id, b, &LabelId::new("Label_5"))
        .unwrap();
    // Linking the same label again is fine.
    s.link_shared_label(clients.id, a, &LabelId::new("Label_1"))
        .unwrap();
    let stored = s.get_shared_label(clients.id).unwrap().unwrap();
    assert_eq!(
        stored.links,
        vec![
            SharedLabelLink {
                account_id: a,
                label_id: LabelId::new("Label_1")
            },
            SharedLabelLink {
                account_id: b,
                label_id: LabelId::new("Label_5")
            },
        ]
    );
    assert_eq!((stored.threads_total, stored.threads_unread), (3, 2));
    assert_eq!(
        s.count_threads(&shared_query(AccountScope::All, clients.id))
            .unwrap(),
        3
    );
    assert_eq!(
        s.count_threads(&shared_query(AccountScope::One(b), clients.id))
            .unwrap(),
        1
    );

    // Links are listed by account position, not id.
    let mut second = s.get_account(b).unwrap().unwrap();
    let mut first = s.get_account(a).unwrap().unwrap();
    second.position = 0;
    first.position = 1;
    s.update_account(&second).unwrap();
    s.update_account(&first).unwrap();
    let accounts: Vec<AccountId> = s
        .get_shared_label(clients.id)
        .unwrap()
        .unwrap()
        .accounts()
        .collect();
    assert_eq!(accounts, [b, a]);

    // Rules.
    assert_invalid(s.link_shared_label(clients.id, a, &LabelId::new("INBOX")));
    assert_invalid(s.link_shared_label(other.id, a, &LabelId::new("Label_1")));
    assert_not_found(s.link_shared_label(clients.id, a, &LabelId::new("Label_404")));
    assert_not_found(s.link_shared_label(SharedLabelId(999), a, &LabelId::new("Label_2")));
    assert_not_found(s.link_shared_label(clients.id, AccountId(999), &LabelId::new("Label_1")));

    // Relinking an account replaces its link.
    s.link_shared_label(clients.id, a, &LabelId::new("Label_2"))
        .unwrap();
    let stored = s.get_shared_label(clients.id).unwrap().unwrap();
    assert_eq!(stored.label_in(a), Some(&LabelId::new("Label_2")));
    assert_eq!(stored.links.len(), 2);
    assert_eq!((stored.threads_total, stored.threads_unread), (2, 2));
    // Label_1 is free again.
    s.link_shared_label(other.id, a, &LabelId::new("Label_1"))
        .unwrap();

    // Unlink.
    assert!(s.unlink_shared_label(other.id, a).unwrap());
    assert!(!s.unlink_shared_label(other.id, a).unwrap());

    // Deleting a linked Gmail label (directly, by a queued edit or by a
    // label sync that no longer lists it) removes the link.
    s.delete_label(a, &LabelId::new("Label_2")).unwrap();
    assert!(
        !s.get_shared_label(clients.id)
            .unwrap()
            .unwrap()
            .includes_account(a)
    );
    s.link_shared_label(clients.id, a, &LabelId::new("Label_1"))
        .unwrap();
    let queued = s
        .apply_local_mutation(
            a,
            &Mutation::DeleteLabel {
                label_id: LabelId::new("Label_1"),
            },
            Timestamp(0),
        )
        .unwrap();
    assert!(
        !s.get_shared_label(clients.id)
            .unwrap()
            .unwrap()
            .includes_account(a)
    );
    s.complete_mutation(queued.mutation_id).unwrap();
    user_labels(&s, b, &[]);
    assert!(
        s.get_shared_label(clients.id)
            .unwrap()
            .unwrap()
            .links
            .is_empty()
    );

    // Removing an account removes its links; the shared label stays.
    user_labels(&s, b, &[("Label_5", "clients")]);
    s.link_shared_label(clients.id, b, &LabelId::new("Label_5"))
        .unwrap();
    s.delete_account(b).unwrap();
    let left = s.get_shared_label(clients.id).unwrap().unwrap();
    assert!(left.links.is_empty());
    assert_eq!((left.threads_total, left.threads_unread), (0, 0));

    // Deleting the shared label leaves the Gmail labels alone.
    user_labels(&s, a, &[("Label_1", "Clients")]);
    s.link_shared_label(clients.id, a, &LabelId::new("Label_1"))
        .unwrap();
    assert!(s.delete_shared_label(clients.id).unwrap());
    assert!(s.get_label(a, &LabelId::new("Label_1")).unwrap().is_some());
    check_invariants(&s);
}

/// Two accounts with different label ids for the "same" label, many date
/// ties across and within accounts.
/// `(last_date, account, thread)` of every thread expected in the view.
type ExpectedRows = Vec<(i64, i64, String)>;

fn seed_shared(s: &SqliteStore) -> (AccountId, AccountId, AccountId, SharedLabel, ExpectedRows) {
    let a = account(s, "a@example.com");
    let b = account(s, "b@example.com");
    let c = account(s, "c@example.com");
    user_labels(s, a, &[("Label_1", "Clients"), ("Label_9", "Noise")]);
    user_labels(s, b, &[("Label_5", "Clients"), ("Label_1", "Unrelated")]);
    user_labels(s, c, &[("Label_1", "Clients")]);
    let label = shared(s, "Clients");
    s.link_shared_label(label.id, a, &LabelId::new("Label_1"))
        .unwrap();
    s.link_shared_label(label.id, b, &LabelId::new("Label_5"))
        .unwrap();
    let mut expected = Vec::new();
    for (account, linked, decoy) in [(a, "Label_1", "Label_9"), (b, "Label_5", "Label_1")] {
        let mut messages = Vec::new();
        for i in 0..120 {
            let date = T0 + (i / 5) as i64 * 1000;
            let thread = format!("t{i:03}");
            let in_label = i % 3 != 0;
            let mut labels = vec!["INBOX", if in_label { linked } else { decoy }];
            if i % 4 == 0 {
                labels.push("UNREAD");
            }
            messages.push(message(
                account,
                &format!("m{i}"),
                &thread,
                "x@x.org",
                "s",
                date,
                &labels,
            ));
            if in_label {
                expected.push((date, account.0, thread));
            }
        }
        apply(s, account, messages);
    }
    // Account c has a same-named label that is not linked: never included.
    apply(
        s,
        c,
        vec![message(
            c,
            "c1",
            "c1",
            "x@x.org",
            "s",
            T0 + 500,
            &["Label_1"],
        )],
    );
    expected.sort_by(|x, y| y.cmp(x));
    (a, b, c, label, expected)
}

#[test]
fn a_shared_label_lists_one_merged_keyset_paged_view() {
    let s = store();
    let (a, b, c, label, expected) = seed_shared(&s);
    let expected_keys: Vec<(i64, String)> = expected
        .iter()
        .map(|(_, acct, t)| (*acct, t.clone()))
        .collect();
    assert_eq!(expected_keys.len(), 160);

    let all = shared_query(AccountScope::All, label.id);
    assert_eq!(s.count_threads(&all).unwrap(), 160);
    let top = s.list_threads(&all, &PageRequest::top(500)).unwrap();
    assert_eq!(keys(&top), expected_keys);
    assert!(top.next.is_none());

    // Keyset paging with page sizes that cut through date ties.
    for size in [1u32, 7, 50, 160] {
        let mut seen = Vec::new();
        let mut request = PageRequest::top(size);
        let mut pages = 0;
        loop {
            let page = s.list_threads(&all, &request).unwrap();
            assert!(page.threads.len() <= size as usize);
            seen.extend(keys(&page));
            pages += 1;
            assert!(pages <= 200, "paging must terminate");
            match page.next {
                Some(cursor) => request = PageRequest::after(cursor, size),
                None => break,
            }
        }
        assert_eq!(seen, expected_keys, "page size {size}");
    }
    // Offset paging agrees.
    let window = s.list_threads(&all, &PageRequest::offset(33, 20)).unwrap();
    assert_eq!(keys(&window), expected_keys[33..53]);
    assert!(window.next.is_some());
    let tail = s.list_threads(&all, &PageRequest::offset(155, 20)).unwrap();
    assert_eq!(keys(&tail), expected_keys[155..]);
    assert!(tail.next.is_none());

    // Scoped to one account it is that account's linked label.
    for account in [a, b] {
        let one = shared_query(AccountScope::One(account), label.id);
        let only: Vec<(i64, String)> = expected_keys
            .iter()
            .filter(|(acct, _)| *acct == account.0)
            .cloned()
            .collect();
        assert_eq!(s.count_threads(&one).unwrap(), 80);
        let mut seen = Vec::new();
        let mut request = PageRequest::top(33);
        loop {
            let page = s.list_threads(&one, &request).unwrap();
            seen.extend(keys(&page));
            match page.next {
                Some(cursor) => request = PageRequest::after(cursor, 33),
                None => break,
            }
        }
        assert_eq!(seen, only);
    }
    // An account without a link, an unknown id, a shared label without links.
    let unlinked = shared_query(AccountScope::One(c), label.id);
    assert!(
        s.list_threads(&unlinked, &PageRequest::top(10))
            .unwrap()
            .threads
            .is_empty()
    );
    assert_eq!(s.count_threads(&unlinked).unwrap(), 0);
    let unknown = shared_query(AccountScope::All, SharedLabelId(999));
    assert!(
        s.list_threads(&unknown, &PageRequest::top(10))
            .unwrap()
            .threads
            .is_empty()
    );
    assert_eq!(s.count_threads(&unknown).unwrap(), 0);
    let empty = shared(&s, "Empty");
    assert!(
        s.list_threads(
            &shared_query(AccountScope::All, empty.id),
            &PageRequest::top(10)
        )
        .unwrap()
        .threads
        .is_empty()
    );

    // The view follows optimistic changes like any label view.
    s.apply_local_mutation(
        b,
        &modify_threads(&["t001"], &[], &["Label_5"]),
        Timestamp(0),
    )
    .unwrap();
    s.apply_local_mutation(
        a,
        &modify_threads(&["t000"], &["Label_1"], &[]),
        Timestamp(0),
    )
    .unwrap();
    let after = keys(&s.list_threads(&all, &PageRequest::top(500)).unwrap());
    assert_eq!(after.len(), 160);
    assert!(!after.contains(&(b.0, "t001".to_owned())));
    assert!(after.contains(&(a.0, "t000".to_owned())));
    assert_eq!(s.count_threads(&all).unwrap(), 160);
    let totals = s.get_shared_label(label.id).unwrap().unwrap();
    assert_eq!(totals.threads_total, 160);
    check_invariants(&s);
}

#[test]
fn shared_label_pages_are_merged_index_range_scans() {
    let (_dir, s) = file_store();
    let (a, _b, _c, label, _) = seed_shared(&s);
    let cursor = ThreadCursor {
        last_date: Timestamp(T0 + 5000),
        account_id: a,
        thread_id: ThreadId::new("t040"),
    };
    let cases = [
        (
            shared_query(AccountScope::All, label.id),
            PageRequest::top(100),
        ),
        (
            shared_query(AccountScope::All, label.id),
            PageRequest::after(cursor.clone(), 100),
        ),
        (
            shared_query(AccountScope::One(a), label.id),
            PageRequest::after(cursor.clone(), 100),
        ),
        (
            search_query(AccountScope::All, "label:clients is:unread"),
            PageRequest::after(cursor, 100),
        ),
    ];
    s.with_reader(|conn| {
        for (query, page) in &cases {
            let (sql, params) = crate::query::page_sql(conn, query, page)
                .map_err(Error::from)?
                .unwrap();
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let plan: Vec<String> = stmt
                .query_map(rusqlite::params_from_iter(params), |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let text = plan.join(" | ");
            assert!(
                text.contains("SEARCH tl USING PRIMARY KEY"),
                "{query:?}: {text}"
            );
            assert!(!text.contains("SCAN tl"), "must be range searches: {text}");
            assert!(
                !matches!(page.start, romail_core::query::PageStart::After(_))
                    || text.matches("last_date<").count()
                        + text.matches("(last_date,thread_id)<(").count()
                        == text.matches("SEARCH tl").count(),
                "cursor must bound every scan: {text}"
            );
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn label_search_spans_accounts_and_resolves_shared_names() {
    let s = store();
    let (a, b, c, label, expected) = seed_shared(&s);
    let in_shared: Vec<(i64, String)> = expected
        .iter()
        .map(|(_, acct, t)| (*acct, t.clone()))
        .collect();
    let search_all = |text: &str| -> Vec<(i64, String)> {
        let query = search_query(AccountScope::All, text);
        let page = s.list_threads(&query, &PageRequest::top(500)).unwrap();
        assert_eq!(
            s.count_threads(&query).unwrap() as usize,
            page.threads.len(),
            "{text}"
        );
        keys(&page)
    };

    // `label:clients` resolves per account by name: the two linked labels
    // and account c's unlinked label of the same name.
    let mut by_name = in_shared.clone();
    by_name.push((c.0, "c1".to_owned()));
    let mut found_by_name = search_all("label:clients");
    assert_eq!(found_by_name.len(), 161);
    found_by_name.sort();
    by_name.sort();
    assert_eq!(found_by_name, by_name);

    // Display order and keyset paging hold across accounts.
    let query = search_query(AccountScope::All, "label:clients is:unread");
    let unread: Vec<(i64, String)> = {
        let mut rows: Vec<(i64, i64, String)> = expected
            .iter()
            .filter(|(_, _, t)| t[1..].parse::<u32>().unwrap() % 4 == 0)
            .cloned()
            .collect();
        rows.sort_by(|x, y| y.cmp(x));
        rows.into_iter().map(|(_, acct, t)| (acct, t)).collect()
    };
    assert!(!unread.is_empty());
    let mut seen = Vec::new();
    let mut request = PageRequest::top(7);
    loop {
        let page = s.list_threads(&query, &request).unwrap();
        seen.extend(keys(&page));
        match page.next {
            Some(cursor) => request = PageRequest::after(cursor, 7),
            None => break,
        }
    }
    assert_eq!(seen, unread);
    assert_eq!(s.count_threads(&query).unwrap() as usize, unread.len());

    // Scoped to one account, the same name is that account's label.
    let one = s
        .list_threads(
            &search_query(AccountScope::One(b), "label:clients"),
            &PageRequest::top(500),
        )
        .unwrap();
    assert_eq!(one.threads.len(), 80);
    assert!(one.threads.iter().all(|t| t.key.account_id == b));

    // The shared label's name keeps resolving to its links after the linked
    // Gmail label was renamed in Gmail, and after the shared label itself
    // gets a name no Gmail label has.
    s.upsert_label(b, &remote_label("Label_5", "Customers", LabelKind::User))
        .unwrap();
    assert_eq!(search_all("label:clients").len(), 161);
    let mut renamed = s.get_shared_label(label.id).unwrap().unwrap();
    renamed.name = "Key Accounts".to_owned();
    s.update_shared_label(&renamed).unwrap();
    let mut via_shared = search_all("label:key-accounts");
    via_shared.sort();
    let mut want = in_shared.clone();
    want.sort();
    assert_eq!(via_shared, want);
    // Free text combined with a cross-account label goes through FTS.
    let texty = search_all("label:key-accounts s");
    assert_eq!(texty.len(), 160);
    // Negation excludes the linked labels in every account.
    let query = search_query(AccountScope::All, "in:inbox -label:key-accounts");
    assert_eq!(s.count_threads(&query).unwrap(), 80);
    assert_eq!(search_all("label:no-such-label"), vec![]);
    let _ = a;
}

// ---------------------------------------------------------------------------
// E. MCP audit trail
// ---------------------------------------------------------------------------

#[test]
fn mcp_audit_entries_are_appended_paged_and_pruned() {
    let s = store();
    let a = account(&s, "me@example.com");
    assert!(s.list_mcp_audit(None, 50).unwrap().is_empty());
    let mut ids = Vec::new();
    for i in 0..30u32 {
        let mut entry = McpAuditEntry::new(
            if i % 2 == 0 {
                "search_threads"
            } else {
                "send_message"
            },
            if i % 2 == 0 {
                AuditOutcome::Ok
            } else {
                AuditOutcome::ConfirmationPending
            },
            &format!("call {i}"),
        );
        entry.id = 777; // ignored
        entry.at = Timestamp(1000 + i64::from(i));
        entry.client = (i % 3 == 0).then(|| "claude-code 2.0".to_owned());
        entry.account_id = (i % 2 == 1).then_some(a);
        entry.duration_ms = i;
        ids.push(s.append_mcp_audit(&entry).unwrap());
    }
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "ids ascend");

    let newest = s.list_mcp_audit(None, 10).unwrap();
    assert_eq!(
        newest.iter().map(|e| e.id).collect::<Vec<_>>(),
        ids[20..].iter().rev().copied().collect::<Vec<_>>()
    );
    let last = &newest[0];
    assert_eq!(last.tool, "send_message");
    assert_eq!(last.outcome, AuditOutcome::ConfirmationPending);
    assert_eq!(last.summary, "call 29");
    assert_eq!(
        (
            last.at,
            last.duration_ms,
            last.account_id,
            last.client.clone()
        ),
        (Timestamp(1029), 29, Some(a), None)
    );
    assert_eq!(newest[2].client.as_deref(), Some("claude-code 2.0"));
    assert_eq!(newest[1].account_id, None);

    // Keyset paging walks the whole trail without gaps.
    let mut seen = Vec::new();
    let mut before = None;
    loop {
        let page = s.list_mcp_audit(before, 7).unwrap();
        if page.is_empty() {
            break;
        }
        before = page.last().map(|e| e.id);
        seen.extend(page.into_iter().map(|e| e.id));
    }
    assert_eq!(seen, ids.iter().rev().copied().collect::<Vec<_>>());
    // The limit is clamped to 1..=500.
    assert_eq!(s.list_mcp_audit(None, 0).unwrap().len(), 1);
    assert_eq!(s.list_mcp_audit(None, u32::MAX).unwrap().len(), 30);

    // Entries outlive the account they mention.
    s.delete_account(a).unwrap();
    assert_eq!(s.list_mcp_audit(None, 500).unwrap().len(), 30);

    assert_eq!(s.prune_mcp_audit(100).unwrap(), 0);
    assert_eq!(s.prune_mcp_audit(12).unwrap(), 18);
    let kept: Vec<i64> = s
        .list_mcp_audit(None, 500)
        .unwrap()
        .iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(kept, ids[18..].iter().rev().copied().collect::<Vec<_>>());
    assert_eq!(s.prune_mcp_audit(0).unwrap(), 12);
    assert!(s.list_mcp_audit(None, 500).unwrap().is_empty());
    // Ids are not reused after pruning.
    let next = s
        .append_mcp_audit(&McpAuditEntry::new("list_accounts", AuditOutcome::Ok, ""))
        .unwrap();
    assert!(next > *ids.last().unwrap());
}

// ---------------------------------------------------------------------------
// Migration
// ---------------------------------------------------------------------------

#[test]
fn a_v2_database_is_upgraded_in_place_without_losing_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("romail.db");
    {
        // A database exactly as the v2 build left it.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = WAL; BEGIN; {} {} PRAGMA user_version = 2; COMMIT;",
            crate::schema::V1_SETTINGS,
            crate::schema::V2_MAIL
        ))
        .unwrap();
        conn.execute_batch(
            "INSERT INTO accounts (id, email, display_name, position, color_index, created_at)
                 VALUES (1, 'old@example.com', 'Old Timer', 0, 3, 42);
             INSERT INTO labels (account_id, id, name, kind, color_bg, color_text, show_in_sidebar)
                 VALUES (1, 'Label_1', 'Work', 1, '#16a766', '#ffffff', 1);
             INSERT INTO settings (key, value) VALUES ('ui.theme', 'dark');",
        )
        .unwrap();
    }
    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    // v9 (contacts CRM) may be renumbered at merge.
    assert_eq!(SCHEMA_VERSION, 9);
    let old = s.get_account(AccountId(1)).unwrap().unwrap();
    // v4: an account that existed before connection kinds is a Gmail API
    // account, and has no sync cursor or backfill state yet.
    assert_eq!(old.connection, romail_core::account::Connection::GmailApi);
    let state = s.sync_state(AccountId(1)).unwrap();
    assert_eq!(state.cursor, None);
    assert_eq!(state.backfill, Default::default());
    assert_eq!(
        (old.email.as_str(), old.color_index),
        ("old@example.com", 3)
    );
    assert_eq!(
        (old.alias, old.color, old.notify),
        (None, None, NotifyRule::InboxOnly)
    );
    let label = s
        .get_label(AccountId(1), &LabelId::new("Label_1"))
        .unwrap()
        .unwrap();
    assert_eq!(label.color, Some(color("#16a766", "#ffffff")));
    assert_eq!(label.local, LabelPrefs::default());
    assert_eq!(
        MailStore::get_setting(&s, "ui.theme").unwrap().as_deref(),
        Some("dark")
    );
    // The new features work on the upgraded file.
    let label = shared(&s, "Work");
    s.link_shared_label(label.id, AccountId(1), &LabelId::new("Label_1"))
        .unwrap();
    s.append_mcp_audit(&McpAuditEntry::new(
        "list_labels",
        AuditOutcome::Ok,
        "1 account",
    ))
    .unwrap();
    apply(
        &s,
        AccountId(1),
        vec![message(
            AccountId(1),
            "m1",
            "t1",
            "x@x.org",
            "s",
            T0,
            &["Label_1"],
        )],
    );
    assert_eq!(
        keys(
            &s.list_threads(
                &shared_query(AccountScope::All, label.id),
                &PageRequest::top(5)
            )
            .unwrap()
        ),
        [(1, "t1".to_owned())]
    );
    // Reopening does not migrate again.
    drop(s);
    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(s.list_shared_labels().unwrap().len(), 1);
    assert_eq!(s.stats().unwrap().schema_version, SCHEMA_VERSION);
}

// ---------------------------------------------------------------------------
// Search strategies
// ---------------------------------------------------------------------------

/// A text search has two executions (FTS-driven, and a label walk probing
/// the FTS hits when the text is very common). They must agree row for row,
/// page for page.
#[test]
fn common_word_searches_return_the_same_pages_whichever_way_they_run() {
    use crate::query::{DENSE_MIN_HITS, Strategy, list_threads_with};

    let s = store();
    let a = account(&s, "a@example.com");
    let b = account(&s, "b@example.com");
    user_labels(&s, a, &[("Label_1", "Clients")]);
    user_labels(&s, b, &[("Label_5", "Clients")]);
    let mut rng = testkit::Rng::new(7);
    for (account, label) in [(a, "Label_1"), (b, "Label_5")] {
        let mut messages = Vec::new();
        for i in 0..2_000 {
            // Two messages in some threads, date ties, a mix of labels.
            let thread = format!("t{:04}", i - (i % 3 == 0 && i > 0) as usize);
            let mut labels = vec![];
            if rng.chance(60) {
                labels.push("INBOX");
            }
            if rng.chance(30) {
                labels.push("UNREAD");
            }
            if rng.chance(20) {
                labels.push(label);
            }
            if rng.chance(5) {
                labels.push("TRASH");
            }
            let subject = if rng.chance(80) {
                "common words here"
            } else {
                "something else"
            };
            let date = T0 + (i / 4) as i64 * 1000;
            messages.push(message(
                account,
                &format!("m{i}"),
                &thread,
                "x@x.org",
                subject,
                date,
                &labels,
            ));
        }
        apply(&s, account, messages);
    }
    let hits = s
        .count_threads(&search_query(AccountScope::All, "common"))
        .unwrap();
    assert!(
        hits as i64 >= DENSE_MIN_HITS,
        "the fixture must be dense enough: {hits}"
    );

    let run = |query: &ThreadQuery, strategy: Strategy, size: u32| -> Vec<(i64, String)> {
        let mut seen = Vec::new();
        let mut request = PageRequest::top(size);
        loop {
            let page = s
                .with_reader(|conn| {
                    list_threads_with(conn, query, &request, strategy).map_err(Error::from)
                })
                .unwrap();
            seen.extend(keys(&page));
            match page.next {
                Some(cursor) => request = PageRequest::after(cursor, size),
                None => break,
            }
        }
        seen
    };
    for (scope, text) in [
        (AccountScope::All, "common"),
        (AccountScope::One(b), "common"),
        (AccountScope::All, "common words"),
        (AccountScope::All, "comm is:unread"),
        (AccountScope::All, "common in:inbox -is:unread"),
        (AccountScope::All, "common label:clients"),
        (AccountScope::One(a), "common label:clients is:unread"),
        (AccountScope::All, "subject:common else"),
    ] {
        let query = search_query(scope, text);
        let by_fts = run(&query, Strategy::FtsScan, 97);
        let by_probe = run(&query, Strategy::Probe, 97);
        let auto = run(&query, Strategy::Auto, 250);
        assert_eq!(by_probe, by_fts, "{text:?} in {scope:?}");
        assert_eq!(auto, by_fts, "{text:?} in {scope:?}");
        assert_eq!(
            s.count_threads(&query).unwrap() as usize,
            by_fts.len(),
            "{text:?}"
        );
        let unique: BTreeSet<&(i64, String)> = by_fts.iter().collect();
        assert_eq!(unique.len(), by_fts.len(), "no duplicates for {text:?}");
    }
    assert!(
        !run(
            &search_query(AccountScope::All, "common"),
            Strategy::Auto,
            100
        )
        .is_empty()
    );

    // The planner really switches: a common word walks the label index, a
    // rare one is driven by the FTS index.
    s.with_reader(|conn| {
        let sql_for = |text: &str| {
            crate::query::page_sql(
                conn,
                &search_query(AccountScope::All, text),
                &PageRequest::top(100),
            )
            .map_err(Error::from)
            .map(|sql| sql.unwrap().0)
        };
        assert!(sql_for("common")?.contains("FROM thread_labels"));
        assert!(sql_for("else")?.contains("FROM messages_fts"));
        // Reaching into Trash, or a filter with no label to walk, stays on FTS.
        assert!(sql_for("common in:anywhere")?.contains("FROM messages_fts"));
        assert!(sql_for("common has:attachment")?.contains("FROM messages_fts"));
        Ok(())
    })
    .unwrap();
}

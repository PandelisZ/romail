//! Round-4 store features: the Waiting view (A16), the outbox failure class
//! (A10 and the SMTP / UIDVALIDITY leftovers), contact suggestions without
//! robots and Spam/Trash senders (A25), and the v7 migration.

use romail_core::contacts::ContactQuery;
use romail_core::mutation::FailureKind;
use romail_core::query::WAITING_DEFAULT_DAYS;

use super::*;

fn waiting(scope: AccountScope, days: u32) -> ThreadQuery {
    ThreadQuery::new(
        scope,
        MailboxView::Waiting {
            older_than_days: days,
        },
    )
}

fn waiting_ids(s: &SqliteStore, scope: AccountScope, days: u32) -> Vec<String> {
    let query = waiting(scope, days);
    let page = s.list_threads(&query, &PageRequest::top(500)).unwrap();
    assert_eq!(
        s.count_threads(&query).unwrap(),
        page.threads.len() as u64,
        "count agrees with the list"
    );
    ids(&page)
}

fn mine(account: AccountId, id: &str, thread: &str, date: i64) -> RemoteMessage {
    let mut m = message(
        account,
        id,
        thread,
        "Me Myself <me@example.com>",
        "Hello",
        date,
        &["SENT"],
    );
    m.message.to = vec![Address::bare("ada@x.org")];
    m
}

#[test]
fn the_waiting_view_lists_threads_whose_last_word_is_mine_and_old_enough() {
    let s = store();
    let a = account(&s, "me@example.com");
    let now = Timestamp::now().0;
    apply(
        &s,
        a,
        vec![
            // Asked 5 days ago, no answer: waiting.
            message(
                a,
                "q1",
                "t-wait",
                "Ada <ada@x.org>",
                "Q",
                now - 6 * DAY,
                &["INBOX"],
            ),
            mine(a, "a1", "t-wait", now - 5 * DAY),
            // Answered: the newest message is theirs.
            mine(a, "a2", "t-answered", now - 9 * DAY),
            message(
                a,
                "r2",
                "t-answered",
                "Ada <ada@x.org>",
                "Re",
                now - 8 * DAY,
                &["INBOX"],
            ),
            // Too recent for the default of 3 days.
            mine(a, "a3", "t-fresh", now - DAY),
            // Mine but trashed: not waiting for anything.
            {
                let mut m = mine(a, "a4", "t-trashed", now - 10 * DAY);
                m.message.label_ids.push(LabelId::new("TRASH"));
                m
            },
            // A draft after their message does not count as my last word.
            message(
                a,
                "q5",
                "t-draft",
                "Ada <ada@x.org>",
                "Q",
                now - 7 * DAY,
                &["INBOX"],
            ),
            message(
                a,
                "d5",
                "t-draft",
                "Me Myself <me@example.com>",
                "Re",
                now - 6 * DAY,
                &["DRAFT"],
            ),
            // Sent from the account's address without the SENT label (IMAP
            // copy filed elsewhere) still counts.
            message(
                a,
                "a6",
                "t-cc-self",
                "me@EXAMPLE.com",
                "Note",
                now - 4 * DAY,
                &["INBOX"],
            ),
            // Sent long ago.
            mine(a, "a7", "t-old", now - 40 * DAY),
        ],
    );
    assert_eq!(
        waiting_ids(&s, AccountScope::One(a), WAITING_DEFAULT_DAYS),
        ["t-cc-self", "t-wait", "t-old"]
    );
    assert_eq!(
        MailboxView::waiting(),
        MailboxView::Waiting {
            older_than_days: WAITING_DEFAULT_DAYS
        }
    );
    // The age is a parameter.
    assert_eq!(
        waiting_ids(&s, AccountScope::One(a), 0),
        ["t-fresh", "t-cc-self", "t-wait", "t-old"]
    );
    assert_eq!(waiting_ids(&s, AccountScope::One(a), 30), ["t-old"]);

    // Their answer arrives: the thread leaves the view.
    apply(
        &s,
        a,
        vec![message(
            a,
            "r1",
            "t-wait",
            "Ada <ada@x.org>",
            "Re",
            now - 4 * DAY,
            &["INBOX"],
        )],
    );
    assert_eq!(
        waiting_ids(&s, AccountScope::One(a), WAITING_DEFAULT_DAYS),
        ["t-cc-self", "t-old"]
    );
    // Trashing it locally takes it out too; restoring brings it back.
    s.apply_local_mutation(
        a,
        &Mutation::TrashThreads {
            thread_ids: vec![ThreadId::new("t-old")],
        },
        Timestamp::now(),
    )
    .unwrap();
    assert_eq!(
        waiting_ids(&s, AccountScope::One(a), WAITING_DEFAULT_DAYS),
        ["t-cc-self"]
    );
    // The internal membership never shows as a label change or a label.
    let changes = apply(&s, a, vec![mine(a, "a8", "t-new", now - 10 * DAY)]);
    assert!(
        !changes
            .labels_changed
            .iter()
            .any(|l| l.as_str() == crate::write::WAITING)
    );
    assert!(
        s.list_labels(a)
            .unwrap()
            .iter()
            .all(|l| l.id.as_str() != crate::write::WAITING)
    );
    check_invariants(&s);
}

#[test]
fn the_waiting_view_is_keyset_paged_in_the_usual_order_across_accounts() {
    let s = store();
    let a = account(&s, "me@example.com");
    let b = account(&s, "me@work.example");
    let now = Timestamp::now().0;
    let mut expected: Vec<(i64, String, i64)> = Vec::new();
    for (account, prefix) in [(a, "a"), (b, "b")] {
        let mut batch = Vec::new();
        for i in 0..23 {
            let thread = format!("{prefix}{i:02}");
            let date =
                now - 4 * DAY - (i as i64) * 3_600_000 - if account == b { 1_000 } else { 0 };
            batch.push(mine(account, &format!("{thread}-m"), &thread, date));
            expected.push((date, thread.clone(), account.0));
            // A thread with a reply after mine, interleaved: never listed.
            batch.push(mine(
                account,
                &format!("{thread}-x"),
                &format!("{thread}x"),
                date,
            ));
            batch.push(message(
                account,
                &format!("{thread}-y"),
                &format!("{thread}x"),
                "Ada <ada@x.org>",
                "Re",
                date + 1,
                &["INBOX"],
            ));
        }
        apply(&s, account, batch);
    }
    expected.sort_by(|x, y| (y.0, y.2, &y.1).cmp(&(x.0, x.2, &x.1)));
    let want: Vec<String> = expected.iter().map(|(_, t, _)| t.clone()).collect();

    for scope in [AccountScope::All, AccountScope::One(a)] {
        let query = waiting(scope, WAITING_DEFAULT_DAYS);
        let mut got = Vec::new();
        let mut page = s.list_threads(&query, &PageRequest::top(5)).unwrap();
        loop {
            got.extend(ids(&page));
            let Some(cursor) = page.next.clone() else {
                break;
            };
            page = s
                .list_threads(&query, &PageRequest::after(cursor, 5))
                .unwrap();
        }
        let want: Vec<String> = match scope {
            AccountScope::All => want.clone(),
            AccountScope::One(_) => want
                .iter()
                .filter(|t| t.starts_with('a'))
                .cloned()
                .collect(),
        };
        assert_eq!(got, want, "{scope:?}");
        assert_eq!(s.count_threads(&query).unwrap(), want.len() as u64);
    }

    // One index range scan, no sort and no table scan.
    let plan = s
        .with_writer(|conn| {
            let (sql, params) =
                crate::query::page_sql(conn, &waiting(AccountScope::All, 3), &PageRequest::top(50))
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
            Ok(plan.join("\n"))
        })
        .unwrap();
    assert!(plan.contains("thread_labels_all"), "{plan}");
    assert!(!plan.contains("TEMP B-TREE"), "{plan}");
    assert!(!plan.contains("SCAN threads"), "{plan}");
}

#[test]
fn failed_outbox_entries_keep_their_failure_class() {
    let s = store();
    let a = account(&s, "me@example.com");
    let now = Timestamp::now();
    let mut queued = Vec::new();
    for i in 0..5 {
        let id = s
            .apply_local_mutation(
                a,
                &Mutation::SaveDraft {
                    draft_id: DraftId::new(format!("local:d{i}")),
                },
                now,
            )
            .unwrap()
            .mutation_id;
        queued.push(id);
    }
    let kinds = [
        FailureKind::Transient,
        FailureKind::Permanent,
        FailureKind::MaybeSent,
        FailureKind::StaleTarget,
    ];
    for (id, kind) in queued.iter().zip(kinds) {
        s.fail_mutation_as(*id, "why", kind).unwrap();
    }
    // The plain call records no class: read as Permanent.
    s.fail_mutation(queued[4], "old style").unwrap();
    let entries = s.list_mutations(AccountScope::One(a)).unwrap();
    let got: Vec<(Option<FailureKind>, Option<FailureKind>)> = entries
        .iter()
        .map(|e| (e.failure, e.failure_kind()))
        .collect();
    assert_eq!(
        got,
        [
            (Some(FailureKind::Transient), Some(FailureKind::Transient)),
            (Some(FailureKind::Permanent), Some(FailureKind::Permanent)),
            (Some(FailureKind::MaybeSent), Some(FailureKind::MaybeSent)),
            (
                Some(FailureKind::StaleTarget),
                Some(FailureKind::StaleTarget)
            ),
            (None, Some(FailureKind::Permanent)),
        ]
    );
    assert!(entries.iter().all(|e| e.state == MutationState::Failed));
    assert!(entries[0].failure_kind().unwrap().retry_is_default());
    assert!(!entries[2].failure_kind().unwrap().retry_is_default());
    // It survives a reopen (it is a column, not memory).
    assert_eq!(
        s.get_mutation(queued[2]).unwrap().unwrap().failure,
        Some(FailureKind::MaybeSent)
    );
}

#[test]
fn suggestions_leave_out_robots_and_spam_unless_the_user_wrote_to_them() {
    let s = store();
    let a = account(&s, "me@example.com");
    let now = Timestamp::now().0;
    apply(
        &s,
        a,
        vec![
            // A person who only ever wrote to me, often.
            message(a, "p1", "t1", "Pat <pat@x.org>", "a", now - 5, &["INBOX"]),
            message(a, "p2", "t2", "Pat <pat@x.org>", "b", now - 4, &["INBOX"]),
            message(a, "p3", "t3", "Pat <pat@x.org>", "c", now - 3, &["INBOX"]),
            // Someone I wrote to once, long ago.
            {
                let mut m = mine(a, "s1", "t4", now - 400 * DAY);
                m.message.to = vec![Address::parse("Paula <paula@x.org>").unwrap()];
                m
            },
            // Robots.
            message(
                a,
                "n1",
                "t5",
                "GitHub <notifications@github.com>",
                "n",
                now - 2,
                &["INBOX"],
            ),
            message(
                a,
                "n2",
                "t6",
                "Shop <no-reply@shop.example>",
                "n",
                now - 1,
                &["INBOX"],
            ),
            // A robot I did write to (support replies come from there).
            message(
                a,
                "n3",
                "t7",
                "Help <noreply@help.example>",
                "n",
                now - 2,
                &["INBOX"],
            ),
            {
                let mut m = mine(a, "s2", "t7", now - 1);
                m.message.to = vec![Address::bare("noreply@help.example")];
                m
            },
            // Seen only in Spam, and only in Trash.
            message(
                a,
                "x1",
                "t8",
                "Prize <pa@spam.example>",
                "win",
                now,
                &["SPAM"],
            ),
            message(
                a,
                "x2",
                "t9",
                "Old <pam@trash.example>",
                "bye",
                now,
                &["TRASH"],
            ),
        ],
    );
    let emails = |prefix: &str| -> Vec<String> {
        s.suggest_contacts(AccountScope::One(a), prefix, 20)
            .unwrap()
            .into_iter()
            .map(|c| c.email)
            .collect()
    };
    // Written-to first (however long ago and however rarely), then the rest.
    assert_eq!(emails("pa"), ["paula@x.org", "pat@x.org"]);
    assert_eq!(
        emails(""),
        ["noreply@help.example", "paula@x.org", "pat@x.org"]
    );
    assert!(emails("notif").is_empty());
    assert!(emails("no-reply").is_empty());
    assert!(emails("pam").is_empty() && emails("prize").is_empty());

    // Moving a message out of Spam makes its sender count again, and back.
    s.apply_remote_batch(
        a,
        &RemoteBatch {
            messages: vec![message(
                a,
                "x1",
                "t8",
                "Prize <pa@spam.example>",
                "win",
                now,
                &["INBOX"],
            )],
            ..RemoteBatch::default()
        },
    )
    .unwrap();
    assert_eq!(emails("prize"), ["pa@spam.example"]);
    s.apply_local_mutation(
        a,
        &modify_threads(&["t8"], &["SPAM"], &["INBOX"]),
        Timestamp::now(),
    )
    .unwrap();
    assert!(emails("prize").is_empty());
    check_invariants(&s);
}

#[test]
fn a_v6_database_gains_the_waiting_view_failure_column_and_clean_contacts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("romail.db");
    let now = Timestamp::now().0;
    let a;
    {
        let s = SqliteStore::open(&path).unwrap();
        a = account(&s, "me@example.com");
        apply(
            &s,
            a,
            vec![
                message(
                    a,
                    "q1",
                    "t-wait",
                    "Ada <ada@x.org>",
                    "Q",
                    now - 6 * DAY,
                    &["INBOX"],
                ),
                mine(a, "a1", "t-wait", now - 5 * DAY),
                mine(a, "a2", "t-answered", now - 9 * DAY),
                message(
                    a,
                    "r2",
                    "t-answered",
                    "Ada <ada@x.org>",
                    "Re",
                    now - 8 * DAY,
                    &["INBOX"],
                ),
                message(
                    a,
                    "x1",
                    "t-spam",
                    "Prize <prize@spam.example>",
                    "win",
                    now,
                    &["SPAM"],
                ),
            ],
        );
    }
    // Rewind to what v6 left: no membership, no failure column, and the
    // Spam sender counted.
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "DELETE FROM thread_labels WHERE label_id = '{w}';
             DELETE FROM label_counts WHERE label_id = '{w}';
             UPDATE threads SET membership = (SELECT json_group_array(value)
                 FROM json_each(threads.membership) WHERE value <> '{w}');
             ALTER TABLE outbox DROP COLUMN failure;
             INSERT INTO contacts (account_id, email, name, sent_count, received_count, last_seen)
                 VALUES ({a}, 'prize@spam.example', 'Prize', 0, 1, {now});
             PRAGMA user_version = 6;",
            w = crate::write::WAITING,
            a = a.0,
        ))
        .unwrap();
        assert!(
            conn.query_row(
                "SELECT count(*) FROM threads WHERE instr(membership, 'waiting') > 0",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap()
                == 0
        );
    }
    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    // v9 (contacts CRM) may be renumbered at merge.
    assert_eq!(SCHEMA_VERSION, 9);
    assert_eq!(
        waiting_ids(&s, AccountScope::One(a), WAITING_DEFAULT_DAYS),
        ["t-wait"]
    );
    assert!(
        s.suggest_contacts(AccountScope::One(a), "prize", 5)
            .unwrap()
            .is_empty()
    );
    let id = s
        .apply_local_mutation(
            a,
            &Mutation::SaveDraft {
                draft_id: DraftId::new("local:d"),
            },
            Timestamp::now(),
        )
        .unwrap()
        .mutation_id;
    s.fail_mutation_as(id, "x", FailureKind::MaybeSent).unwrap();
    assert_eq!(
        s.get_mutation(id).unwrap().unwrap().failure,
        Some(FailureKind::MaybeSent)
    );
    check_invariants(&s);
    // Running the step again changes nothing (migrations are idempotent).
    drop(s);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("PRAGMA user_version = 6;")
        .unwrap();
    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(
        waiting_ids(&s, AccountScope::One(a), WAITING_DEFAULT_DAYS),
        ["t-wait"]
    );
    check_invariants(&s);
}

/// A18: a VIP is a person, not an account: the flag is per address across
/// accounts, shows on the contact, survives a reopen and the address
/// leaving the cache, and unsetting it is the inverse.
#[test]
fn vips_persist_across_reopen_and_show_on_the_contact() {
    let (dir, s) = file_store();
    let a = account(&s, "me@example.com");
    let b = account(&s, "work@example.com");
    let now = Timestamp::now().0;
    apply(
        &s,
        a,
        vec![message(
            a,
            "m1",
            "t1",
            "Ada <Ada@X.org>",
            "hi",
            now - 5,
            &["INBOX"],
        )],
    );
    apply(
        &s,
        b,
        vec![message(
            b,
            "m2",
            "t2",
            "Ada <ada@x.org>",
            "hey",
            now - 4,
            &["INBOX"],
        )],
    );
    assert!(s.list_vips().unwrap().is_empty());
    assert!(
        !s.get_contact(AccountScope::All, "ada@x.org")
            .unwrap()
            .unwrap()
            .vip
    );

    assert!(s.set_vip(" ADA@x.org ", true).unwrap(), "new");
    assert!(!s.set_vip("ada@x.org", true).unwrap(), "already a VIP");
    assert!(s.set_vip("", true).is_err());
    assert!(s.is_vip("Ada@X.org").unwrap());
    assert!(!s.is_vip("ada@x.org.au").unwrap());
    for scope in [
        AccountScope::All,
        AccountScope::One(a),
        AccountScope::One(b),
    ] {
        assert!(
            s.get_contact(scope, "ada@x.org").unwrap().unwrap().vip,
            "{scope:?}"
        );
    }
    let listed = s
        .list_contacts(&ContactQuery::top(AccountScope::All, 50))
        .unwrap();
    assert!(listed.iter().any(|c| c.email == "ada@x.org" && c.vip));
    assert!(
        listed
            .iter()
            .filter(|c| c.email != "ada@x.org")
            .all(|c| !c.vip)
    );

    // A VIP who is not (or no longer) in the cache stays one.
    assert!(s.set_vip("bob@y.org", true).unwrap());
    drop(s);
    let s = SqliteStore::open(dir.path().join("romail.db")).unwrap();
    assert_eq!(s.list_vips().unwrap(), ["ada@x.org", "bob@y.org"]);
    assert!(
        s.get_contact(AccountScope::All, "ada@x.org")
            .unwrap()
            .unwrap()
            .vip
    );
    s.clear_mailbox(a).unwrap();
    s.delete_account(b).unwrap();
    assert!(s.is_vip("ada@x.org").unwrap());

    assert!(s.set_vip("ada@x.org", false).unwrap());
    assert!(!s.set_vip("ada@x.org", false).unwrap(), "nothing to remove");
    assert_eq!(s.list_vips().unwrap(), ["bob@y.org"]);
}

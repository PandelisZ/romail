//! Behavioural tests of the `MailStore` contract against a real SQLite
//! database (in-memory unless the test is about files or concurrency).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rumomail_core::Error;
use rumomail_core::backend::{RemoteLabel, RemoteMessage, RemoteThread};
use rumomail_core::ids::{
    AccountId, ChannelId, DraftId, HistoryId, LabelId, MessageId, MutationId, ThreadId, ThreadKey,
};
use rumomail_core::model::{
    Address, Draft, LabelColor, LabelKind, MessageBody, NewAccount, SyncState, ThreadSummary,
};
use rumomail_core::mutation::{LabelDelta, Mutation, MutationState};
use rumomail_core::query::{
    AccountScope, MailboxView, PageRequest, ThreadCursor, ThreadPage, ThreadQuery,
};
use rumomail_core::store::{ChangeSet, MailStore, RemoteBatch};
use rumomail_core::time::Timestamp;

use crate::testkit::{self, MailboxSpec, attachment, message};
use crate::{SCHEMA_VERSION, SqliteStore, StoreOptions};

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

const DAY: i64 = 86_400_000;
/// 2024-06-01T00:00:00Z.
const T0: i64 = 1_717_200_000_000;

fn store() -> SqliteStore {
    SqliteStore::open_in_memory().unwrap()
}

fn file_store() -> (tempfile::TempDir, SqliteStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("romail.db")).unwrap();
    (dir, store)
}

fn account(store: &SqliteStore, email: &str) -> AccountId {
    store
        .insert_account(&NewAccount {
            connection: Default::default(),
            email: email.to_owned(),
            display_name: "Me Myself".to_owned(),
        })
        .unwrap()
        .id
}

fn apply(store: &SqliteStore, account: AccountId, messages: Vec<RemoteMessage>) -> ChangeSet {
    store
        .apply_remote_batch(
            account,
            &RemoteBatch {
                messages,
                ..RemoteBatch::default()
            },
        )
        .unwrap()
}

fn label_query(scope: AccountScope, label: &str) -> ThreadQuery {
    ThreadQuery::new(scope, MailboxView::label(label))
}

fn search_query(scope: AccountScope, text: &str) -> ThreadQuery {
    ThreadQuery::new(scope, MailboxView::Search(text.to_owned()))
}

fn ids(page: &ThreadPage) -> Vec<String> {
    page.threads
        .iter()
        .map(|t| t.key.thread_id.0.clone())
        .collect()
}

/// Thread ids listed under `label` for one account, in display order.
fn listed(store: &SqliteStore, account: AccountId, label: &str) -> Vec<String> {
    let page = store
        .list_threads(
            &label_query(AccountScope::One(account), label),
            &PageRequest::top(500),
        )
        .unwrap();
    ids(&page)
}

/// Thread ids a search returns (all accounts), sorted for set comparison.
fn found(store: &SqliteStore, text: &str) -> Vec<String> {
    let query = search_query(AccountScope::All, text);
    let page = store.list_threads(&query, &PageRequest::top(500)).unwrap();
    assert_eq!(
        store.count_threads(&query).unwrap(),
        page.threads.len() as u64,
        "count_threads must agree with list_threads for {text:?}"
    );
    let mut out = ids(&page);
    out.sort();
    out
}

fn summary(store: &SqliteStore, account: AccountId, thread: &str) -> ThreadSummary {
    store
        .get_thread_summaries(&[ThreadKey::new(account, thread)])
        .unwrap()
        .pop()
        .unwrap_or_else(|| panic!("thread {thread} should exist"))
}

fn counts(store: &SqliteStore, account: AccountId, label: &str) -> (u32, u32) {
    let label = store
        .get_label(account, &LabelId::new(label))
        .unwrap()
        .unwrap_or_else(|| panic!("label {label} should exist"));
    (label.threads_total, label.threads_unread)
}

fn remote_label(id: &str, name: &str, kind: LabelKind) -> RemoteLabel {
    RemoteLabel {
        id: LabelId::new(id),
        name: name.to_owned(),
        kind,
        color: None,
        show_in_sidebar: true,
    }
}

fn system_labels(store: &SqliteStore, account: AccountId) {
    let labels: Vec<RemoteLabel> = [
        "INBOX",
        "SENT",
        "DRAFT",
        "TRASH",
        "SPAM",
        "STARRED",
        "UNREAD",
        "IMPORTANT",
    ]
    .iter()
    .map(|id| remote_label(id, id, LabelKind::System))
    .collect();
    store.replace_labels(account, &labels).unwrap();
}

fn modify_threads(threads: &[&str], add: &[&str], remove: &[&str]) -> Mutation {
    Mutation::ModifyThreads {
        thread_ids: threads.iter().map(|t| ThreadId::new(*t)).collect(),
        delta: LabelDelta::new(add, remove),
    }
}

/// Cross-checks every piece of derived data against the messages table with
/// an independent (slow, obvious) implementation of the membership rule.
fn check_invariants(store: &SqliteStore) {
    store
        .with_writer(|conn| {
            // Independent model: thread -> (labels it is listed under, unread, last_date).
            struct Model {
                membership: BTreeSet<String>,
                unread: bool,
                last_date: i64,
                visible: i64,
                any_visible: bool,
            }
            /// `(date, labels)` of each message of a thread, in `(date,
            /// rowid)` order, and whether it is from the account's address.
            type Messages = Vec<(i64, Vec<String>)>;
            let mut model: BTreeMap<(i64, String), Messages> = BTreeMap::new();
            let mut from_me: BTreeMap<(i64, String), Vec<bool>> = BTreeMap::new();
            let mut stmt = conn
                .prepare(
                    "SELECT m.account_id, m.thread_id, m.date, m.label_ids,
                            lower(trim(m.from_email)) = lower(trim(a.email))
                     FROM messages m JOIN accounts a ON a.id = m.account_id
                     ORDER BY m.date, m.rowid",
                )
                .unwrap();
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, bool>(4)?,
                    ))
                })
                .unwrap();
            for row in rows {
                let (account, thread, date, labels, mine) = row.unwrap();
                let labels: Vec<String> = serde_json::from_str(&labels).unwrap();
                from_me.entry((account, thread.clone())).or_default().push(mine);
                model.entry((account, thread)).or_default().push((date, labels));
            }
            let models: BTreeMap<(i64, String), Model> = model
                .into_iter()
                .map(|(key, messages)| {
                    let hidden = |l: &Vec<String>| l.iter().any(|x| x == "TRASH" || x == "SPAM");
                    let any_visible = messages.iter().any(|(_, l)| !hidden(l));
                    let mut membership = BTreeSet::new();
                    for (_, labels) in &messages {
                        if labels.iter().any(|l| l == "TRASH") {
                            membership.insert("TRASH".to_owned());
                        } else if labels.iter().any(|l| l == "SPAM") {
                            membership.insert("SPAM".to_owned());
                        } else {
                            membership.extend(labels.iter().cloned());
                            membership.insert("ROMAIL_ALL".to_owned());
                        }
                    }
                    // A16: the newest visible non-draft message is the user's.
                    let newest_real = messages
                        .iter()
                        .zip(&from_me[&key])
                        .filter(|((_, l), _)| !hidden(l) && !l.iter().any(|x| x == "DRAFT"))
                        .max_by_key(|((d, _), _)| *d);
                    if newest_real.is_some_and(|((_, l), mine)| *mine || l.iter().any(|x| x == "SENT")) {
                        membership.insert(crate::write::WAITING.to_owned());
                    }
                    let channel: Option<i64> = conn
                        .query_row(
                            "SELECT channel_id FROM channel_threads WHERE account_id = ?1 AND thread_id = ?2",
                            rusqlite::params![key.0, key.1],
                            |r| r.get(0),
                        )
                        .ok();
                    if let Some(channel) = channel
                        && membership.contains("INBOX")
                    {
                        membership.insert(crate::write::channel_label(ChannelId(channel)));
                    }
                    let considered: Vec<&(i64, Vec<String>)> = messages
                        .iter()
                        .filter(|(_, l)| !any_visible || !hidden(l))
                        .collect();
                    let m = Model {
                        membership,
                        unread: considered.iter().any(|(_, l)| l.iter().any(|x| x == "UNREAD")),
                        last_date: considered.iter().map(|(d, _)| *d).max().unwrap(),
                        visible: considered.len() as i64,
                        any_visible,
                    };
                    (key, m)
                })
                .collect();

            // threads == model
            let mut stmt = conn
                .prepare("SELECT account_id, id, last_date, unread, message_count, membership FROM threads")
                .unwrap();
            let threads: Vec<(i64, String, i64, bool, i64, String)> = stmt
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(threads.len(), models.len(), "one threads row per thread with messages");
            for (account, id, last_date, unread, message_count, membership) in &threads {
                let m = models
                    .get(&(*account, id.clone()))
                    .unwrap_or_else(|| panic!("thread {id} has a row but no messages"));
                let membership: BTreeSet<String> = serde_json::from_str(membership).unwrap();
                assert_eq!(membership, m.membership, "membership of {id}");
                assert_eq!((*last_date, *unread, *message_count), (m.last_date, m.unread, m.visible), "{id}");
                assert_eq!(m.any_visible, m.membership.contains("ROMAIL_ALL"));
            }

            // Local state: the list's copy equals `thread_local`, a boost
            // never outlives a newer message, and the sort key is the later
            // of the two dates.
            let mut stmt = conn
                .prepare(
                    "SELECT t.account_id, t.id, t.last_date, t.sort_date, t.snoozed_until,
                            t.resurfaced_at, l.snoozed_until, l.resurfaced_at
                     FROM threads t LEFT JOIN thread_local l
                       ON l.account_id = t.account_id AND l.thread_id = t.id",
                )
                .unwrap();
            type LocalCheck = (i64, String, i64, i64, Option<i64>, Option<i64>, Option<i64>, Option<i64>);
            let local: Vec<LocalCheck> = stmt
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let mut sort_dates: BTreeMap<(i64, String), i64> = BTreeMap::new();
            for (account, id, last_date, sort_date, snoozed, resurfaced, l_snoozed, l_resurfaced) in local {
                assert_eq!((snoozed, resurfaced), (l_snoozed, l_resurfaced), "thread_local of {id}");
                assert!(resurfaced.is_none_or(|at| at > last_date), "stale boost on {id}");
                assert_eq!(sort_date, resurfaced.map_or(last_date, |at| at.max(last_date)), "sort_date of {id}");
                sort_dates.insert((account, id), sort_date);
            }

            // thread_labels == expansion of the model, keyed by the sort date
            let expected_rows: BTreeSet<(i64, String, i64, String)> = models
                .iter()
                .flat_map(|((account, thread), m)| {
                    let sort_date = sort_dates[&(*account, thread.clone())];
                    m.membership
                        .iter()
                        .map(move |l| (*account, l.clone(), sort_date, thread.clone()))
                })
                .collect();
            let mut stmt = conn
                .prepare("SELECT account_id, label_id, last_date, thread_id FROM thread_labels")
                .unwrap();
            let actual_rows: BTreeSet<(i64, String, i64, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(actual_rows, expected_rows, "thread_labels");

            // label_counts == recount
            let mut expected_counts: BTreeMap<(i64, String), (i64, i64)> = BTreeMap::new();
            for ((account, _), m) in &models {
                for label in &m.membership {
                    let entry = expected_counts.entry((*account, label.clone())).or_default();
                    entry.0 += 1;
                    entry.1 += m.unread as i64;
                }
            }
            let mut stmt = conn
                .prepare("SELECT account_id, label_id, total, unread FROM label_counts")
                .unwrap();
            let actual_counts: BTreeMap<(i64, String), (i64, i64)> = stmt
                .query_map([], |r| Ok(((r.get(0)?, r.get(1)?), (r.get(2)?, r.get(3)?))))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(actual_counts, expected_counts, "label_counts");

            // messages.thread_date mirrors the thread; one FTS row per message.
            let stale: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM messages m JOIN threads t
                       ON t.account_id = m.account_id AND t.id = m.thread_id
                     WHERE m.thread_date <> t.sort_date",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(stale, 0, "messages.thread_date");
            let messages: i64 = conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)).unwrap();
            let indexed: i64 = conn
                .query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0))
                .unwrap();
            assert_eq!(indexed, messages, "one FTS row per message");
            let orphans: i64 = conn
                .query_row(
                    "SELECT (SELECT COUNT(*) FROM bodies WHERE message_rowid NOT IN (SELECT rowid FROM messages))
                          + (SELECT COUNT(*) FROM attachments WHERE message_rowid NOT IN (SELECT rowid FROM messages))",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(orphans, 0, "bodies/attachments without a message");

            // contacts == an independent recount over the cached messages:
            // sent mail counts for each recipient, other mail for its
            // sender; drafts and the account's own address for nobody.
            // Every address of the user, across accounts and identities.
            let own = crate::identities::me(conn).unwrap();
            let mut expected_contacts: BTreeMap<(i64, String), (i64, i64)> = BTreeMap::new();
            let mut stmt = conn
                .prepare(
                    "SELECT account_id, from_email, to_json, cc_json, bcc_json, label_ids FROM messages",
                )
                .unwrap();
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })
                .unwrap();
            for row in rows {
                let (account, from, to, cc, bcc, labels) = row.unwrap();
                let labels: Vec<String> = serde_json::from_str(&labels).unwrap();
                // Drafts, Spam and Trash count for nobody (A25).
                if labels.iter().any(|l| l == "DRAFT" || l == "SPAM" || l == "TRASH") {
                    continue;
                }
                let sent = labels.iter().any(|l| l == "SENT");
                let mut who: Vec<String> = Vec::new();
                if sent {
                    for list in [&to, &cc, &bcc] {
                        let list: Vec<Address> = serde_json::from_str(list).unwrap();
                        who.extend(list.into_iter().map(|a| a.email));
                    }
                } else {
                    who.push(from);
                }
                for email in who {
                    let email = email.trim().to_lowercase();
                    if email.is_empty() || !email.contains('@') || own.is_me(&email) {
                        continue;
                    }
                    let entry = expected_contacts.entry((account, email)).or_default();
                    if sent {
                        entry.0 += 1;
                    } else {
                        entry.1 += 1;
                    }
                }
            }
            let actual_contacts: BTreeMap<(i64, String), (i64, i64)> = conn
                .prepare("SELECT account_id, email, sent_count, received_count FROM contacts")
                .unwrap()
                .query_map([], |r| Ok(((r.get(0)?, r.get(1)?), (r.get(2)?, r.get(3)?))))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(actual_contacts, expected_contacts, "contacts");
            Ok(())
        })
        .unwrap();
}

// ---------------------------------------------------------------------------
// Accounts and sync state
// ---------------------------------------------------------------------------

#[test]
fn accounts_are_created_ordered_updated_and_deleted() {
    let s = store();
    let a = s
        .insert_account(&NewAccount {
            connection: Default::default(),
            email: "  Ada@Example.COM ".into(),
            display_name: "Ada".into(),
        })
        .unwrap();
    assert_eq!(
        (a.email.as_str(), a.position, a.color_index, a.authenticated),
        ("ada@example.com", 0, 0, true)
    );
    let b = account(&s, "bob@example.com");
    let c = account(&s, "cy@example.com");
    let listed: Vec<_> = s
        .list_accounts()
        .unwrap()
        .iter()
        .map(|a| (a.id, a.position, a.color_index))
        .collect();
    assert_eq!(listed, vec![(a.id, 0, 0), (b, 1, 1), (c, 2, 2)]);

    // Duplicate (any case) and empty e-mails are rejected.
    for email in ["ADA@example.com", "  "] {
        let err = s
            .insert_account(&NewAccount {
                connection: Default::default(),
                email: email.into(),
                display_name: String::new(),
            })
            .unwrap_err();
        assert!(matches!(err, Error::Invalid(_)), "{err}");
    }
    assert_eq!(
        s.find_account_by_email("BOB@EXAMPLE.com")
            .unwrap()
            .unwrap()
            .id,
        b
    );
    assert!(
        s.find_account_by_email("nobody@example.com")
            .unwrap()
            .is_none()
    );

    let mut bob = s.get_account(b).unwrap().unwrap();
    bob.display_name = "Bob B".into();
    bob.signature = "-- \nBob".into();
    bob.authenticated = false;
    s.update_account(&bob).unwrap();
    assert_eq!(s.get_account(b).unwrap().unwrap(), bob);
    let mut ghost = bob.clone();
    ghost.id = AccountId(999);
    assert!(matches!(
        s.update_account(&ghost).unwrap_err(),
        Error::NotFound(_)
    ));

    // Deleting re-densifies positions; the freed colour is reused; ids are not.
    s.delete_account(a.id).unwrap();
    s.delete_account(a.id).unwrap();
    let positions: Vec<_> = s
        .list_accounts()
        .unwrap()
        .iter()
        .map(|a| (a.id, a.position))
        .collect();
    assert_eq!(positions, vec![(b, 0), (c, 1)]);
    let d = s
        .insert_account(&NewAccount {
            connection: Default::default(),
            email: "dee@example.com".into(),
            display_name: "Dee".into(),
        })
        .unwrap();
    assert_eq!((d.position, d.color_index), (2, 0));
    assert!(d.id.0 > c.0, "account ids are never reused");
}

#[test]
fn sync_state_round_trips_and_history_id_only_moves_forward() {
    let s = store();
    let a = account(&s, "a@example.com");
    assert_eq!(s.sync_state(a).unwrap(), SyncState::default());
    let state = SyncState {
        backfill: Default::default(),
        cursor: None,
        history_id: Some(HistoryId(500)),
        initial_sync_done: false,
        initial_page_token: Some("page-3".into()),
        initial_threads_synced: 300,
        last_synced_at: Some(Timestamp(T0)),
        last_error: Some("offline".into()),
    };
    s.set_sync_state(a, &state).unwrap();
    assert_eq!(s.sync_state(a).unwrap(), state);

    let batch = |h| RemoteBatch {
        history_id: Some(HistoryId(h)),
        ..RemoteBatch::default()
    };
    s.apply_remote_batch(a, &batch(900)).unwrap();
    assert_eq!(s.sync_state(a).unwrap().history_id, Some(HistoryId(900)));
    s.apply_remote_batch(a, &batch(700)).unwrap();
    let after = s.sync_state(a).unwrap();
    assert_eq!(
        after.history_id,
        Some(HistoryId(900)),
        "never moves backwards"
    );
    assert_eq!(
        after.initial_page_token.as_deref(),
        Some("page-3"),
        "other fields untouched"
    );

    // A batch can also create the row.
    let b = account(&s, "b@example.com");
    s.apply_remote_batch(b, &batch(7)).unwrap();
    assert_eq!(s.sync_state(b).unwrap().history_id, Some(HistoryId(7)));
}

#[test]
fn deleting_an_account_removes_everything_it_owns_and_nothing_else() {
    let s = store();
    let a = account(&s, "a@example.com");
    let b = account(&s, "b@example.com");
    for acct in [a, b] {
        system_labels(&s, acct);
        let mut m = message(
            acct,
            "m1",
            "t1",
            "Zed <zed@x.org>",
            "Quarterly numbers",
            T0,
            &["INBOX", "UNREAD"],
        );
        m.body = Some(MessageBody {
            plain: Some("pineapple".into()),
            html: None,
        });
        m.message.attachments = vec![attachment("2", "numbers.pdf", 10)];
        m.attachments_known = true;
        apply(&s, acct, vec![m]);
        s.save_draft(&Draft::new(DraftId::new("local:d1"), acct))
            .unwrap();
        s.apply_local_mutation(
            acct,
            &modify_threads(&["t1"], &["STARRED"], &[]),
            Timestamp(0),
        )
        .unwrap();
        s.set_sync_state(
            acct,
            &SyncState {
                history_id: Some(HistoryId(1)),
                ..SyncState::default()
            },
        )
        .unwrap();
    }
    assert_eq!(found(&s, "pineapple").len(), 2);

    s.delete_account(a).unwrap();
    check_invariants(&s);
    let stats = s.stats().unwrap();
    assert_eq!(
        (
            stats.accounts,
            stats.threads,
            stats.messages,
            stats.bodies,
            stats.pending_mutations
        ),
        (1, 1, 1, 1, 1)
    );
    assert!(s.list_labels(a).unwrap().is_empty());
    assert!(s.list_drafts(AccountScope::One(a)).unwrap().is_empty());
    assert!(s.list_mutations(AccountScope::One(a)).unwrap().is_empty());
    assert_eq!(s.sync_state(a).unwrap(), SyncState::default());
    assert!(
        s.suggest_contacts(AccountScope::One(a), "", 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        s.count_threads(&label_query(AccountScope::One(a), "INBOX"))
            .unwrap(),
        0
    );
    // The other account is intact, including its search index.
    let hits = s
        .list_threads(
            &search_query(AccountScope::All, "pineapple numbers.pdf"),
            &PageRequest::default(),
        )
        .unwrap();
    assert_eq!(hits.threads.len(), 1);
    assert_eq!(hits.threads[0].key, ThreadKey::new(b, "t1"));
    assert_eq!(counts(&s, b, "INBOX"), (1, 1));
    assert_eq!(s.list_drafts(AccountScope::All).unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// Labels
// ---------------------------------------------------------------------------

#[test]
fn labels_are_ordered_counted_replaced_and_deleted() {
    let s = store();
    let a = account(&s, "a@example.com");
    let mut labels = vec![
        remote_label("Label_2", "work", LabelKind::User),
        remote_label("TRASH", "TRASH", LabelKind::System),
        remote_label("CATEGORY_SOCIAL", "CATEGORY_SOCIAL", LabelKind::System),
        remote_label("Label_1", "Alpha/Beta", LabelKind::User),
        remote_label("SENT", "SENT", LabelKind::System),
        remote_label("UNREAD", "UNREAD", LabelKind::System),
        remote_label("INBOX", "INBOX", LabelKind::System),
        remote_label("STARRED", "STARRED", LabelKind::System),
    ];
    labels[0].color = Some(LabelColor {
        background: "#16a765".into(),
        text: "#ffffff".into(),
    });
    labels[0].show_in_sidebar = false;
    assert!(s.replace_labels(a, &labels).unwrap());
    assert!(
        !s.replace_labels(a, &labels).unwrap(),
        "no change the second time"
    );

    let order: Vec<String> = s
        .list_labels(a)
        .unwrap()
        .iter()
        .map(|l| l.id.0.clone())
        .collect();
    assert_eq!(
        order,
        [
            "INBOX",
            "STARRED",
            "SENT",
            "TRASH",
            "CATEGORY_SOCIAL",
            "UNREAD",
            "Label_1",
            "Label_2"
        ]
    );
    let work = s.get_label(a, &LabelId::new("Label_2")).unwrap().unwrap();
    assert_eq!(work.color, labels[0].color);
    assert!(!work.show_in_sidebar && work.kind == LabelKind::User && work.account_id == a);
    assert!(
        s.get_label(a, &LabelId::new("Label_404"))
            .unwrap()
            .is_none()
    );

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
                &["INBOX", "UNREAD", "Label_2"],
            ),
            message(
                a,
                "m2",
                "t2",
                "x@x.org",
                "two",
                T0 + 1,
                &["INBOX", "Label_2"],
            ),
            message(
                a,
                "m3",
                "t3",
                "x@x.org",
                "three",
                T0 + 2,
                &["Label_1", "UNREAD"],
            ),
        ],
    );
    assert_eq!(counts(&s, a, "INBOX"), (2, 1));
    assert_eq!(counts(&s, a, "Label_2"), (2, 1));
    assert_eq!(counts(&s, a, "Label_1"), (1, 1));
    assert_eq!(counts(&s, a, "STARRED"), (0, 0));
    assert_eq!(
        counts(&s, a, "ROMAIL_ALL"),
        (3, 2),
        "synthetic All Mail label"
    );

    // Rename + drop one: replace reports the change and removes the row.
    labels[0].name = "Work".into();
    labels.retain(|l| l.id.as_str() != "Label_1");
    assert!(s.replace_labels(a, &labels).unwrap());
    assert!(s.get_label(a, &LabelId::new("Label_1")).unwrap().is_none());
    assert_eq!(
        s.get_label(a, &LabelId::new("Label_2"))
            .unwrap()
            .unwrap()
            .name,
        "Work"
    );
    s.upsert_label(a, &remote_label("Label_9", "zeta", LabelKind::User))
        .unwrap();
    s.upsert_label(a, &remote_label("Label_9", "Zeta", LabelKind::User))
        .unwrap();
    assert_eq!(s.list_labels(a).unwrap().last().unwrap().name, "Zeta");

    // Deleting a label strips it from the messages that carry it.
    let changes = s.delete_label(a, &LabelId::new("Label_2")).unwrap();
    assert_eq!(
        changes.threads_changed,
        vec![ThreadId::new("t1"), ThreadId::new("t2")]
    );
    assert!(changes.labels_changed.contains(&LabelId::new("Label_2")));
    assert!(s.get_label(a, &LabelId::new("Label_2")).unwrap().is_none());
    assert!(listed(&s, a, "Label_2").is_empty());
    assert_eq!(
        s.count_threads(&label_query(AccountScope::One(a), "Label_2"))
            .unwrap(),
        0
    );
    assert!(!summary(&s, a, "t1").has_label("Label_2"));
    assert_eq!(listed(&s, a, "INBOX"), ["t2", "t1"]);
    check_invariants(&s);
}

// ---------------------------------------------------------------------------
// Threads: aggregates, membership, sync merges
// ---------------------------------------------------------------------------

#[test]
fn thread_summary_is_aggregated_from_its_messages() {
    let s = store();
    let a = account(&s, "me@example.com");
    let mut second = message(
        a,
        "m2",
        "t1",
        "Bob <bob@x.org>",
        "Re: Plan",
        T0 + 2000,
        &["INBOX", "UNREAD"],
    );
    second.message.snippet = "newest words".into();
    second.message.attachments = vec![attachment("2", "plan.pdf", 9)];
    second.attachments_known = true;
    let changes = apply(
        &s,
        a,
        vec![
            second,
            message(
                a,
                "m1",
                "t1",
                "Ada Lovelace <ada@x.org>",
                "Plan",
                T0,
                &["INBOX", "STARRED"],
            ),
            message(
                a,
                "m3",
                "t1",
                "ADA@x.org",
                "Re: Plan",
                T0 + 1000,
                &["SENT", "IMPORTANT", "DRAFT"],
            ),
        ],
    );
    assert_eq!(changes.threads_changed, vec![ThreadId::new("t1")]);
    assert_eq!(changes.messages_added.len(), 3);
    assert!(changes.labels_changed.contains(&LabelId::new("INBOX")));

    let t = summary(&s, a, "t1");
    assert_eq!(t.subject, "Plan", "subject of the oldest message");
    assert_eq!(t.snippet, "newest words", "snippet of the newest message");
    assert_eq!(t.last_date, Timestamp(T0 + 2000));
    assert_eq!(t.message_count, 3);
    let senders: Vec<&str> = t.participants.iter().map(|p| p.email.as_str()).collect();
    assert_eq!(
        senders,
        ["ada@x.org", "bob@x.org"],
        "distinct senders, oldest first"
    );
    assert_eq!(t.participants[0].name.as_deref(), Some("Ada Lovelace"));
    assert!(t.unread && t.starred && t.important && t.has_attachments && t.has_draft);
    let labels: BTreeSet<&str> = t.label_ids.iter().map(LabelId::as_str).collect();
    assert_eq!(
        labels,
        BTreeSet::from(["INBOX", "STARRED", "SENT", "IMPORTANT", "DRAFT", "UNREAD"])
    );

    let detail = s.get_thread(&ThreadKey::new(a, "t1")).unwrap().unwrap();
    assert_eq!(detail.summary, t);
    let order: Vec<&str> = detail
        .messages
        .iter()
        .map(|m| m.message.id.as_str())
        .collect();
    assert_eq!(order, ["m1", "m3", "m2"], "oldest first");
    assert!(s.get_thread(&ThreadKey::new(a, "nope")).unwrap().is_none());
    assert!(
        s.get_thread_summaries(&[
            ThreadKey::new(a, "nope"),
            ThreadKey::new(AccountId(99), "t1")
        ])
        .unwrap()
        .is_empty()
    );
    check_invariants(&s);
}

#[test]
fn thread_recipients_are_whom_the_newest_message_went_to() {
    let s = store();
    let a = account(&s, "ada@x.org");
    let mut first = message(a, "m1", "t1", "ada@x.org", "Plan", T0, &["SENT"]);
    first.message.to = vec![Address::new("Bob", "bob@x.org")];
    let mut newest = message(a, "m2", "t1", "ada@x.org", "Plan", T0 + 1000, &["SENT"]);
    // The sender copied on its own mail is skipped; Cc counts after To.
    newest.message.to = vec![Address::bare("ADA@x.org")];
    newest.message.cc = vec![Address::new("Cleo", "cleo@x.org")];
    let mut to_self = message(a, "m3", "t2", "ada@x.org", "Note", T0, &["SENT"]);
    to_self.message.to = vec![Address::bare("ada@x.org")];
    apply(&s, a, vec![first, newest, to_self]);
    let keys = [
        ThreadKey::new(a, "t1"),
        ThreadKey::new(a, "t2"),
        ThreadKey::new(a, "missing"),
    ];
    let found = s.thread_recipients(&keys).unwrap();
    assert_eq!(
        found,
        vec![(ThreadKey::new(a, "t1"), Address::new("Cleo", "cleo@x.org"))]
    );
    assert!(s.thread_recipients(&[]).unwrap().is_empty());
}

#[test]
fn trash_and_spam_follow_the_membership_rule() {
    let s = store();
    let a = account(&s, "me@example.com");
    apply(
        &s,
        a,
        vec![
            // t1: one live message and one trashed (newer, unread, starred).
            message(a, "m1", "t1", "ada@x.org", "Live", T0, &["INBOX"]),
            message(
                a,
                "m2",
                "t1",
                "bob@x.org",
                "Re: Live",
                T0 + 10,
                &["TRASH", "UNREAD", "STARRED"],
            ),
            // t2: everything trashed.
            message(
                a,
                "m3",
                "t2",
                "cy@x.org",
                "Gone",
                T0 + 20,
                &["TRASH", "UNREAD"],
            ),
            // t3: spam.
            message(
                a,
                "m4",
                "t3",
                "spam@x.org",
                "Win",
                T0 + 30,
                &["SPAM", "INBOX"],
            ),
        ],
    );
    assert_eq!(listed(&s, a, "INBOX"), ["t1"]);
    assert_eq!(listed(&s, a, "TRASH"), ["t2", "t1"]);
    assert_eq!(listed(&s, a, "SPAM"), ["t3"]);
    assert_eq!(listed(&s, a, "ROMAIL_ALL"), ["t1"]);
    assert!(
        listed(&s, a, "STARRED").is_empty(),
        "a trashed message contributes only TRASH"
    );
    assert!(listed(&s, a, "UNREAD").is_empty());

    // Summary of t1 ignores the trashed message; t2's uses what there is.
    let t1 = summary(&s, a, "t1");
    assert_eq!(
        (t1.message_count, t1.unread, t1.starred, t1.last_date),
        (1, false, false, Timestamp(T0))
    );
    assert_eq!(t1.label_ids, vec![LabelId::new("INBOX")]);
    let t2 = summary(&s, a, "t2");
    assert_eq!((t2.message_count, t2.unread), (1, true));
    assert_eq!(counts(&s, a, "ROMAIL_ALL"), (1, 0));
    assert_eq!(
        s.count_threads(&label_query(AccountScope::One(a), "TRASH"))
            .unwrap(),
        2
    );
    // The reader still gets every message of the thread.
    assert_eq!(
        s.get_thread(&ThreadKey::new(a, "t1"))
            .unwrap()
            .unwrap()
            .messages
            .len(),
        2
    );

    // Trash / untrash as local mutations (+TRASH -INBOX and back).
    let t = |id: &str| vec![ThreadId::new(id)];
    s.apply_local_mutation(
        a,
        &Mutation::TrashThreads {
            thread_ids: t("t1"),
        },
        Timestamp(0),
    )
    .unwrap();
    assert!(listed(&s, a, "INBOX").is_empty() && listed(&s, a, "ROMAIL_ALL").is_empty());
    assert_eq!(listed(&s, a, "TRASH"), ["t2", "t1"]);
    assert_eq!(summary(&s, a, "t1").last_date, Timestamp(T0 + 10));
    s.apply_local_mutation(
        a,
        &Mutation::UntrashThreads {
            thread_ids: t("t1"),
        },
        Timestamp(0),
    )
    .unwrap();
    assert_eq!(listed(&s, a, "INBOX"), ["t1"]);
    assert_eq!(listed(&s, a, "TRASH"), ["t2"]);
    assert_eq!(summary(&s, a, "t1").message_count, 2);
    check_invariants(&s);
}

#[test]
fn remote_batches_replace_delete_and_report_changes() {
    let s = store();
    let a = account(&s, "me@example.com");
    system_labels(&s, a);
    let thread = |id: &str, messages: Vec<RemoteMessage>| RemoteThread {
        id: ThreadId::new(id),
        history_id: None,
        messages,
    };
    let v1 = RemoteBatch {
        threads: vec![
            thread(
                "t1",
                vec![
                    message(a, "m1", "t1", "ada@x.org", "One", T0, &["INBOX"]),
                    message(
                        a,
                        "m2",
                        "t1",
                        "bob@x.org",
                        "Re: One",
                        T0 + 1,
                        &["INBOX", "UNREAD"],
                    ),
                ],
            ),
            thread(
                "t2",
                vec![message(
                    a,
                    "m3",
                    "t2",
                    "cy@x.org",
                    "Two",
                    T0 + 2,
                    &["INBOX"],
                )],
            ),
        ],
        messages: vec![
            message(a, "m4", "t3", "dee@x.org", "Three", T0 + 3, &["INBOX"]),
            message(
                a,
                "local:q1",
                "t1",
                "me@example.com",
                "Re: One",
                T0 + 4,
                &["SENT"],
            ),
        ],
        ..RemoteBatch::default()
    };
    let first = s.apply_remote_batch(a, &v1).unwrap();
    assert_eq!(first.threads_changed.len(), 3);
    assert_eq!(first.messages_added.len(), 5);
    assert!(first.threads_removed.is_empty());

    // Applying the same data again writes nothing and reports nothing.
    let again = s.apply_remote_batch(a, &v1).unwrap();
    assert!(again.is_empty(), "{again:?}");

    let v2 = RemoteBatch {
        backfill: None,
        cursor: None,
        label_sets: Vec::new(),
        // t1 lost m2 on the server; the local queued message must survive.
        threads: vec![
            thread(
                "t1",
                vec![message(a, "m1", "t1", "ada@x.org", "One", T0, &["INBOX"])],
            ),
            thread("t2", vec![]),
        ],
        messages: vec![message(
            a,
            "m5",
            "t4",
            "eve@x.org",
            "Four",
            T0 + 5,
            &["INBOX", "UNREAD"],
        )],
        label_changes: vec![
            (
                MessageId::new("m4"),
                LabelDelta::new(&["STARRED"], &["INBOX"]),
            ),
            (
                MessageId::new("unknown"),
                LabelDelta::new(&["STARRED"], &[]),
            ),
        ],
        deleted_messages: vec![MessageId::new("also-unknown")],
        deleted_threads: vec![ThreadId::new("never-seen")],
        history_id: Some(HistoryId(42)),
    };
    let second = s.apply_remote_batch(a, &v2).unwrap();
    assert_eq!(
        second.threads_changed,
        vec![
            ThreadId::new("t1"),
            ThreadId::new("t3"),
            ThreadId::new("t4")
        ]
    );
    assert_eq!(second.threads_removed, vec![ThreadId::new("t2")]);
    assert_eq!(second.messages_added, vec![MessageId::new("m5")]);
    for label in ["INBOX", "STARRED", "UNREAD"] {
        assert!(
            second.labels_changed.contains(&LabelId::new(label)),
            "{label}"
        );
    }
    let t1: Vec<String> = s
        .get_thread(&ThreadKey::new(a, "t1"))
        .unwrap()
        .unwrap()
        .messages
        .iter()
        .map(|m| m.message.id.0.clone())
        .collect();
    assert_eq!(t1, ["m1", "local:q1"]);
    assert!(s.get_message(a, &MessageId::new("m2")).unwrap().is_none());
    assert!(s.get_thread(&ThreadKey::new(a, "t2")).unwrap().is_none());
    assert_eq!(listed(&s, a, "INBOX"), ["t4", "t1"]);
    assert_eq!(listed(&s, a, "STARRED"), ["t3"]);
    assert_eq!(counts(&s, a, "INBOX"), (2, 1));

    // Deletions by id; a message that moves to another thread updates both.
    let v3 = RemoteBatch {
        messages: vec![message(a, "m1", "t9", "ada@x.org", "One", T0, &["INBOX"])],
        deleted_messages: vec![MessageId::new("m5")],
        deleted_threads: vec![ThreadId::new("t3")],
        ..RemoteBatch::default()
    };
    let third = s.apply_remote_batch(a, &v3).unwrap();
    assert_eq!(
        third.threads_changed,
        vec![ThreadId::new("t1"), ThreadId::new("t9")]
    );
    assert_eq!(
        third.threads_removed,
        vec![ThreadId::new("t3"), ThreadId::new("t4")]
    );
    assert!(third.messages_added.is_empty());
    assert_eq!(summary(&s, a, "t1").message_count, 1);
    assert_eq!(listed(&s, a, "ROMAIL_ALL"), ["t1", "t9"]);
    assert_eq!(s.stats().unwrap().messages, 2);
    check_invariants(&s);
}

#[test]
fn bodies_and_attachments_survive_metadata_only_updates() {
    let s = store();
    let a = account(&s, "me@example.com");
    let key = ThreadKey::new(a, "t1");
    let mut full = message(a, "m1", "t1", "ada@x.org", "Docs", T0, &["INBOX"]);
    full.body = Some(MessageBody {
        plain: Some("see attached".into()),
        html: Some("<p>see <b>attached</b></p>".into()),
    });
    let mut inline = attachment("1.2", "logo.png", 512);
    inline.inline = true;
    inline.content_id = Some("logo@cid".into());
    full.message.attachments = vec![
        attachment("10", "z-last.pdf", 2048),
        attachment("2", "a-first.pdf", 1024),
        inline,
    ];
    full.attachments_known = true;
    apply(
        &s,
        a,
        vec![
            full.clone(),
            message(a, "m2", "t1", "bob@x.org", "Re: Docs", T0 + 1, &["INBOX"]),
        ],
    );

    assert_eq!(
        s.messages_missing_body(&key).unwrap(),
        vec![MessageId::new("m2")]
    );
    assert_eq!(s.get_body(a, &MessageId::new("m1")).unwrap(), full.body);
    assert!(s.get_body(a, &MessageId::new("m2")).unwrap().is_none());
    assert!(s.get_body(a, &MessageId::new("nope")).unwrap().is_none());
    assert_eq!(
        s.get_message(a, &MessageId::new("m1")).unwrap().unwrap(),
        full.message,
        "round trip, attachment order kept"
    );
    assert!(summary(&s, a, "t1").has_attachments);

    // A later metadata-only fetch (labels changed) must not erase anything.
    let mut meta = message(
        a,
        "m1",
        "t1",
        "ada@x.org",
        "Docs",
        T0,
        &["INBOX", "STARRED"],
    );
    meta.message.history_id = Some(HistoryId(5));
    apply(&s, a, vec![meta]);
    let detail = s.get_thread(&key).unwrap().unwrap();
    assert_eq!(detail.messages[0].body, full.body);
    assert_eq!(
        detail.messages[0].message.attachments,
        full.message.attachments
    );
    assert_eq!(detail.messages[0].message.history_id, Some(HistoryId(5)));
    assert!(detail.messages[1].body.is_none());
    assert!(detail.summary.has_attachments && detail.summary.starred);
    assert_eq!(
        found(&s, "filename:a-first"),
        ["t1"],
        "attachment names stay indexed"
    );

    // put_body fills the gap; unknown messages are fine.
    let body = MessageBody {
        plain: None,
        html: Some("<div>kumquat <i>jam</i></div>".into()),
    };
    s.put_body(a, &MessageId::new("m2"), &body).unwrap();
    s.put_body(a, &MessageId::new("vanished"), &body).unwrap();
    assert!(s.messages_missing_body(&key).unwrap().is_empty());
    assert_eq!(s.get_body(a, &MessageId::new("m2")).unwrap(), Some(body));
    assert_eq!(found(&s, "kumquat jam"), ["t1"]);
    assert_eq!(s.stats().unwrap().bodies, 2);

    // An authoritative fetch with no attachments clears them.
    let mut cleared = full.clone();
    cleared.message.attachments.clear();
    apply(&s, a, vec![cleared]);
    assert!(!summary(&s, a, "t1").has_attachments);
    assert!(found(&s, "filename:a-first").is_empty());
    check_invariants(&s);
}

// ---------------------------------------------------------------------------
// Lists: ordering, paging, counts
// ---------------------------------------------------------------------------

/// 250 inbox threads, many sharing a timestamp so the tie-breakers matter.
fn seed_ties(s: &SqliteStore, account: AccountId, prefix: &str) -> Vec<(i64, String)> {
    let mut expected = Vec::new();
    let mut messages = Vec::new();
    for i in 0..250 {
        let date = T0 + (i / 7) as i64 * 1000;
        let thread = format!("{prefix}{i:03}");
        messages.push(message(
            account,
            &format!("m-{thread}"),
            &thread,
            "x@x.org",
            "s",
            date,
            &["INBOX"],
        ));
        expected.push((date, thread));
    }
    apply(s, account, messages);
    expected
}

#[test]
fn label_pages_are_keyset_ordered_without_gaps_or_duplicates() {
    let s = store();
    let a = account(&s, "me@example.com");
    let mut expected = seed_ties(&s, a, "t");
    expected.sort_by(|x, y| y.cmp(x));
    let expected: Vec<String> = expected.into_iter().map(|(_, t)| t).collect();
    let query = label_query(AccountScope::One(a), "INBOX");
    assert_eq!(s.count_threads(&query).unwrap(), 250);

    let mut seen = Vec::new();
    let mut request = PageRequest::top(100);
    let mut pages = 0;
    loop {
        let page = s.list_threads(&query, &request).unwrap();
        pages += 1;
        seen.extend(ids(&page));
        match page.next {
            Some(cursor) => {
                assert_eq!(cursor, ThreadCursor::after(page.threads.last().unwrap()));
                request = PageRequest::after(cursor, 100);
            }
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, expected);

    // An exactly-full last page has no next cursor.
    let page = s.list_threads(&query, &PageRequest::top(250)).unwrap();
    assert!(page.threads.len() == 250 && page.next.is_none());
    // Offsets agree with the keyset order; limits are clamped.
    let page = s
        .list_threads(&query, &PageRequest::offset(120, 30))
        .unwrap();
    assert_eq!(ids(&page), expected[120..150]);
    assert_eq!(page.next.unwrap().thread_id.0, expected[149]);
    assert!(
        s.list_threads(&query, &PageRequest::offset(10_000, 30))
            .unwrap()
            .threads
            .is_empty()
    );
    assert_eq!(
        s.list_threads(&query, &PageRequest::top(0))
            .unwrap()
            .threads
            .len(),
        1
    );
    assert_eq!(
        s.list_threads(&query, &PageRequest::top(9_999))
            .unwrap()
            .threads
            .len(),
        250
    );
    assert!(
        s.list_threads(
            &label_query(AccountScope::One(a), "Label_none"),
            &PageRequest::default()
        )
        .unwrap()
        .threads
        .is_empty()
    );

    // New mail arriving does not disturb a cursor further down.
    let first = s.list_threads(&query, &PageRequest::top(100)).unwrap();
    apply(
        &s,
        a,
        vec![message(
            a,
            "fresh",
            "fresh",
            "x@x.org",
            "s",
            T0 + 10 * DAY,
            &["INBOX"],
        )],
    );
    let second = s
        .list_threads(&query, &PageRequest::after(first.next.unwrap(), 100))
        .unwrap();
    assert_eq!(ids(&second), expected[100..200]);
    assert_eq!(
        ids(&s.list_threads(&query, &PageRequest::top(1)).unwrap()),
        ["fresh"]
    );
}

#[test]
fn unified_view_interleaves_accounts_in_one_total_order() {
    let s = store();
    let a = account(&s, "a@example.com");
    let b = account(&s, "b@example.com");
    let mut expected: Vec<(i64, i64, String)> = Vec::new();
    for (acct, prefix) in [(a, "t"), (b, "t")] {
        // Same thread ids in both accounts on purpose.
        for (date, thread) in seed_ties(&s, acct, prefix) {
            expected.push((date, acct.0, thread));
        }
    }
    expected.sort_by(|x, y| y.cmp(x));
    let query = label_query(AccountScope::All, "INBOX");
    assert_eq!(s.count_threads(&query).unwrap(), 500);

    let mut seen = Vec::new();
    let mut request = PageRequest::top(64);
    loop {
        let page = s.list_threads(&query, &request).unwrap();
        seen.extend(
            page.threads
                .iter()
                .map(|t| (t.last_date.0, t.key.account_id.0, t.key.thread_id.0.clone())),
        );
        match page.next {
            Some(cursor) => request = PageRequest::after(cursor, 64),
            None => break,
        }
    }
    assert_eq!(seen, expected);
    let page = s
        .list_threads(&query, &PageRequest::offset(250, 10))
        .unwrap();
    let got: Vec<_> = page
        .threads
        .iter()
        .map(|t| (t.last_date.0, t.key.account_id.0, t.key.thread_id.0.clone()))
        .collect();
    assert_eq!(got, expected[250..260]);
    // Scoped to one account the other one's rows are invisible.
    assert_eq!(
        s.count_threads(&label_query(AccountScope::One(b), "INBOX"))
            .unwrap(),
        250
    );
    let only_b = s
        .list_threads(
            &label_query(AccountScope::One(b), "INBOX"),
            &PageRequest::top(500),
        )
        .unwrap();
    assert!(only_b.threads.iter().all(|t| t.key.account_id == b) && only_b.threads.len() == 250);
}

#[test]
fn list_queries_are_index_range_scans() {
    let (_dir, s) = file_store();
    let a = account(&s, "me@example.com");
    seed_ties(&s, a, "t");
    let cursor = ThreadCursor {
        last_date: Timestamp(T0 + 5000),
        account_id: a,
        thread_id: ThreadId::new("t040"),
    };
    let cases = [
        (
            label_query(AccountScope::One(a), "INBOX"),
            PageRequest::top(100),
            "USING PRIMARY KEY",
        ),
        (
            label_query(AccountScope::One(a), "INBOX"),
            PageRequest::after(cursor.clone(), 100),
            "USING PRIMARY KEY",
        ),
        (
            label_query(AccountScope::One(a), "INBOX"),
            PageRequest::offset(100, 100),
            "USING PRIMARY KEY",
        ),
        (
            label_query(AccountScope::All, "INBOX"),
            PageRequest::top(100),
            "thread_labels_all",
        ),
        (
            label_query(AccountScope::All, "INBOX"),
            PageRequest::after(cursor.clone(), 100),
            "thread_labels_all",
        ),
        (
            search_query(AccountScope::One(a), "is:unread"),
            PageRequest::after(cursor.clone(), 100),
            "USING PRIMARY KEY",
        ),
        (
            search_query(AccountScope::All, "in:inbox has:attachment"),
            PageRequest::top(100),
            "thread_labels_all",
        ),
    ];
    s.with_reader(|conn| {
        for (query, page, index) in &cases {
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
            assert!(text.contains(index), "{query:?} {page:?}: {text}");
            assert!(!text.contains("TEMP B-TREE"), "no sort allowed: {text}");
            assert!(!text.contains("SCAN tl"), "must be a range search: {text}");
            if matches!(page.start, rumomail_core::query::PageStart::After(_)) {
                assert!(
                    text.contains("(last_date,") && text.contains(")<("),
                    "cursor must be an index bound: {text}"
                );
            }
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn counts_follow_every_kind_of_change() {
    let s = store();
    let a = account(&s, "me@example.com");
    system_labels(&s, a);
    apply(
        &s,
        a,
        vec![
            message(a, "m1", "t1", "x@x.org", "s", T0, &["INBOX", "UNREAD"]),
            message(a, "m2", "t2", "x@x.org", "s", T0 + 1, &["INBOX", "UNREAD"]),
            message(a, "m3", "t3", "x@x.org", "s", T0 + 2, &["INBOX"]),
        ],
    );
    assert_eq!(counts(&s, a, "INBOX"), (3, 2));
    assert_eq!(counts(&s, a, "UNREAD"), (2, 2));

    // Mark read.
    s.apply_local_mutation(a, &modify_threads(&["t1"], &[], &["UNREAD"]), Timestamp(0))
        .unwrap();
    assert_eq!(counts(&s, a, "INBOX"), (3, 1));
    assert_eq!(counts(&s, a, "UNREAD"), (1, 1));
    // A reply arrives on t3: its date changes, totals must not double count.
    apply(
        &s,
        a,
        vec![message(
            a,
            "m4",
            "t3",
            "y@x.org",
            "Re: s",
            T0 + 50,
            &["INBOX", "UNREAD"],
        )],
    );
    assert_eq!(counts(&s, a, "INBOX"), (3, 2));
    assert_eq!(listed(&s, a, "INBOX"), ["t3", "t2", "t1"]);
    // Archive two threads at once.
    let result = s
        .apply_local_mutation(
            a,
            &modify_threads(&["t2", "t3"], &[], &["INBOX"]),
            Timestamp(0),
        )
        .unwrap();
    assert_eq!(result.changes.threads_changed.len(), 2);
    assert_eq!(result.changes.labels_changed, vec![LabelId::new("INBOX")]);
    assert_eq!(counts(&s, a, "INBOX"), (1, 0));
    assert_eq!(counts(&s, a, "ROMAIL_ALL"), (3, 2));
    assert_eq!(
        s.count_threads(&label_query(AccountScope::All, "INBOX"))
            .unwrap(),
        1
    );
    // A no-op mutation changes nothing but is still queued.
    let noop = s
        .apply_local_mutation(a, &modify_threads(&["t2"], &[], &["INBOX"]), Timestamp(0))
        .unwrap();
    assert!(noop.changes.is_empty());
    assert_eq!(s.list_mutations(AccountScope::One(a)).unwrap().len(), 3);
    // Clearing the mailbox zeroes everything but keeps labels/outbox/drafts.
    s.save_draft(&Draft::new(DraftId::new("local:d"), a))
        .unwrap();
    s.set_sync_state(
        a,
        &SyncState {
            history_id: Some(HistoryId(9)),
            initial_sync_done: true,
            ..SyncState::default()
        },
    )
    .unwrap();
    s.clear_mailbox(a).unwrap();
    assert_eq!(counts(&s, a, "INBOX"), (0, 0));
    assert!(listed(&s, a, "ROMAIL_ALL").is_empty());
    assert_eq!(s.sync_state(a).unwrap(), SyncState::default());
    assert_eq!(s.list_labels(a).unwrap().len(), 8);
    assert_eq!(s.list_mutations(AccountScope::One(a)).unwrap().len(), 3);
    assert_eq!(s.list_drafts(AccountScope::One(a)).unwrap().len(), 1);
    assert!(
        found(&s, "snippet").is_empty(),
        "search index is cleared too"
    );
    let stats = s.stats().unwrap();
    assert_eq!((stats.threads, stats.messages), (0, 0));
    check_invariants(&s);
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// A small mailbox exercising every operator. Returns the account.
fn seed_search(s: &SqliteStore) -> AccountId {
    let a = account(s, "me@example.com");
    s.replace_labels(
        a,
        &[
            remote_label("INBOX", "INBOX", LabelKind::System),
            remote_label("Label_1", "Work Stuff", LabelKind::User),
            remote_label("Label_2", "receipts", LabelKind::User),
        ],
    )
    .unwrap();
    let mut invoice = message(
        a,
        "m1",
        "invoice",
        "Ada Lovelace <ada@analytical.org>",
        "Invoice for March",
        T0,
        &["INBOX", "UNREAD", "Label_2"],
    );
    invoice.message.attachments = vec![attachment("2", "invoice-march.pdf", 1000)];
    invoice.attachments_known = true;
    invoice.message.snippet = "Please find the invoice attached".into();
    let mut plan = message(
        a,
        "m2",
        "plan",
        "Bob Builder <bob@build.io>",
        "Q3 plan review",
        T0 + DAY,
        &["INBOX", "STARRED", "Label_1"],
    );
    plan.message.to = vec![
        Address::new("Me", "me@example.com"),
        Address::new("Carol Danvers", "carol@marvel.example"),
    ];
    plan.message.cc = vec![Address::bare("dave@build.io")];
    plan.message.bcc = vec![Address::bare("secret@build.io")];
    plan.body = Some(MessageBody {
        plain: Some(
            "The quarterly roadmap needs a café meeting.\nInvoices are not discussed.".into(),
        ),
        html: None,
    });
    let mut sent = message(
        a,
        "m3",
        "plan",
        "Me <me@example.com>",
        "Re: Q3 plan review",
        T0 + 2 * DAY,
        &["SENT"],
    );
    sent.message.to = vec![Address::new("Bob Builder", "bob@build.io")];
    sent.message.snippet = "Sounds good, see you then".into();
    let mut trashed = message(
        a,
        "m4",
        "trashed",
        "ada@analytical.org",
        "Old invoice",
        T0 - 30 * DAY,
        &["TRASH"],
    );
    trashed.message.snippet = "an invoice nobody wants".into();
    let mut spam = message(
        a,
        "m5",
        "spam",
        "win@lottery.biz",
        "You won",
        T0 + 3 * DAY,
        &["SPAM"],
    );
    spam.message.snippet = "claim your invoice prize".into();
    let mut news = message(
        a,
        "m6",
        "news",
        "News <news@letter.example>",
        "Weekly digest",
        T0 + 4 * DAY,
        &["CATEGORY_PROMOTIONS", "IMPORTANT"],
    );
    news.message.snippet = "Ten things about roadmaps".into();
    apply(s, a, vec![invoice, plan, sent, trashed, spam, news]);
    a
}

#[test]
fn search_supports_gmail_operators() {
    let s = store();
    let a = seed_search(&s);
    let all = ["invoice", "news", "plan"];
    let cases: &[(&str, &[&str])] = &[
        // Free text: prefix words, phrases, any column, diacritics, case.
        ("invoice", &["invoice", "plan"]),
        ("inv", &["invoice", "plan"]),
        ("INVOICE march", &["invoice"]),
        ("\"invoice attached\"", &["invoice"]),
        ("\"attached invoice\"", &[]),
        ("cafe", &["plan"]),
        ("CAFÉ meeting", &["plan"]),
        ("roadmap", &["news", "plan"]),
        ("lovelace", &["invoice"]),
        ("build.io", &["plan"]),
        ("nonexistentword", &[]),
        // Terms must match the same message.
        ("quarterly sounds", &[]),
        // Addresses.
        ("from:ada", &["invoice"]),
        ("from:ada@analytical.org", &["invoice"]),
        ("from:\"bob builder\"", &["plan"]),
        ("from:me", &["plan"]),
        ("to:carol", &["plan"]),
        ("to:dave", &["plan"]),
        ("cc:dave", &["plan"]),
        ("cc:carol", &[]),
        ("bcc:secret", &["plan"]),
        ("to:bob", &["plan"]),
        ("from:bob to:bob", &[]),
        // Subject.
        ("subject:plan", &["plan"]),
        ("subject:\"review q3\"", &["plan"]),
        ("subject:roadmap", &[]),
        ("subject:invoice", &["invoice"]),
        // Labels by name, id, alias; mailboxes; flags.
        ("label:receipts", &["invoice"]),
        ("label:work-stuff", &["plan"]),
        ("label:\"Work Stuff\"", &["plan"]),
        ("label:Label_1", &["plan"]),
        ("label:promotions", &["news"]),
        ("label:nope", &[]),
        ("in:inbox", &["invoice", "plan"]),
        ("in:sent", &["plan"]),
        ("in:starred", &["plan"]),
        ("is:unread", &["invoice"]),
        ("is:starred", &["plan"]),
        ("is:important", &["news"]),
        ("is:read", &["news", "plan"]),
        ("is:read in:inbox", &["plan"]),
        ("has:attachment", &["invoice"]),
        ("filename:pdf", &["invoice"]),
        ("filename:invoice-march.pdf", &["invoice"]),
        ("filename:docx", &[]),
        // Dates (T0 = 2024-06-01).
        ("after:2024/06/02", &["news", "plan"]),
        ("before:2024/06/02", &["invoice"]),
        ("after:2024-06-01 before:2024-06-03", &["invoice", "plan"]),
        ("older_than:1d", &all),
        ("newer_than:1d", &[]),
        // Negation.
        ("-invoice", &["news", "plan"]),
        ("roadmap -cafe", &["news"]),
        ("in:inbox -is:unread", &["plan"]),
        ("-in:inbox", &["news", "plan"]),
        ("-label:receipts -from:news", &["plan"]),
        ("-has:attachment in:inbox", &["plan"]),
        // Trash and spam only when asked for.
        ("in:trash", &["trashed"]),
        ("in:trash invoice", &["trashed"]),
        ("label:spam", &["spam"]),
        (
            "in:anywhere invoice",
            &["invoice", "plan", "spam", "trashed"],
        ),
        (
            "in:anywhere",
            &["invoice", "news", "plan", "spam", "trashed"],
        ),
        ("in:anywhere is:unread", &["invoice"]),
        ("in:trash is:read", &["trashed"]),
        ("in:spam -invoice", &[]),
        // Combined.
        (
            "from:ada has:attachment is:unread invoice label:receipts after:2024/05/31",
            &["invoice"],
        ),
        // Nothing to search for.
        ("", &[]),
        ("   ", &[]),
        ("!!!", &[]),
    ];
    for (query, expected) in cases {
        assert_eq!(found(&s, query), *expected, "query {query:?}");
        // The single-account scope gives the same answer here.
        let scoped = s
            .list_threads(
                &search_query(AccountScope::One(a), query),
                &PageRequest::top(500),
            )
            .unwrap();
        assert_eq!(
            scoped.threads.len(),
            expected.len(),
            "scoped query {query:?}"
        );
    }

    // Results are whole threads, newest thread first.
    let page = s
        .list_threads(
            &search_query(AccountScope::All, "roadmap"),
            &PageRequest::default(),
        )
        .unwrap();
    assert_eq!(ids(&page), ["news", "plan"]);
    assert_eq!(page.threads[1].message_count, 2);
    // Another account never leaks into a scoped search.
    let b = account(&s, "b@example.com");
    apply(
        &s,
        b,
        vec![message(
            b,
            "x1",
            "other",
            "ada@analytical.org",
            "Invoice copy",
            T0,
            &["INBOX", "Label_1"],
        )],
    );
    assert_eq!(found(&s, "invoice"), ["invoice", "other", "plan"]);
    assert_eq!(found(&s, "in:inbox"), ["invoice", "other", "plan"]);
    assert_eq!(
        found(&s, "label:work-stuff"),
        ["plan"],
        "user label ids are per account"
    );
    let scoped = s
        .list_threads(
            &search_query(AccountScope::One(b), "invoice"),
            &PageRequest::default(),
        )
        .unwrap();
    assert_eq!(ids(&scoped), ["other"]);
    assert_eq!(
        s.count_threads(&search_query(AccountScope::One(b), "is:read"))
            .unwrap(),
        1
    );
}

#[test]
fn search_pages_with_cursors_in_both_strategies() {
    let s = store();
    let a = account(&s, "a@example.com");
    let b = account(&s, "b@example.com");
    let mut expected: Vec<(i64, i64, String)> = Vec::new();
    for acct in [a, b] {
        let mut messages = Vec::new();
        for i in 0..120 {
            let date = T0 + (i / 5) as i64 * 1000;
            let thread = format!("t{i:03}");
            let labels: &[&str] = if i % 2 == 0 {
                &["INBOX", "UNREAD"]
            } else {
                &["INBOX"]
            };
            let mut m = message(
                acct,
                &format!("m{i}"),
                &thread,
                "x@x.org",
                "s",
                date,
                labels,
            );
            m.message.snippet = if i % 2 == 0 {
                "ticket pending".into()
            } else {
                "other".into()
            };
            messages.push(m);
            // A second matching message in the same thread must not duplicate it.
            if i % 4 == 0 {
                let mut m2 = message(
                    acct,
                    &format!("n{i}"),
                    &thread,
                    "y@x.org",
                    "s",
                    date - 5,
                    labels,
                );
                m2.message.snippet = "ticket again".into();
                messages.push(m2);
            }
            if i % 2 == 0 {
                expected.push((date, acct.0, thread));
            }
        }
        apply(&s, acct, messages);
    }
    expected.sort_by(|x, y| y.cmp(x));
    // FTS-driven ("ticket") and label-driven ("is:unread") give the same set here.
    for text in ["ticket", "is:unread", "ticket is:unread in:inbox"] {
        let query = search_query(AccountScope::All, text);
        assert_eq!(s.count_threads(&query).unwrap(), 120, "{text}");
        let mut seen = Vec::new();
        let mut request = PageRequest::top(50);
        loop {
            let page = s.list_threads(&query, &request).unwrap();
            seen.extend(
                page.threads
                    .iter()
                    .map(|t| (t.last_date.0, t.key.account_id.0, t.key.thread_id.0.clone())),
            );
            match page.next {
                Some(cursor) => request = PageRequest::after(cursor, 50),
                None => break,
            }
        }
        assert_eq!(seen, expected, "{text}");
        let page = s
            .list_threads(&query, &PageRequest::offset(100, 50))
            .unwrap();
        assert_eq!(page.threads.len(), 20, "{text}");
        assert!(page.next.is_none());
        // Per-account scope.
        let query = search_query(AccountScope::One(a), text);
        let first = s.list_threads(&query, &PageRequest::top(50)).unwrap();
        let second = s
            .list_threads(&query, &PageRequest::after(first.next.clone().unwrap(), 50))
            .unwrap();
        let got: Vec<String> = ids(&first).into_iter().chain(ids(&second)).collect();
        let want: Vec<String> = expected
            .iter()
            .filter(|e| e.1 == a.0)
            .map(|e| e.2.clone())
            .collect();
        assert_eq!(got, want, "{text}");
        assert!(second.next.is_none());
    }
}

#[test]
fn hostile_search_input_is_data_not_syntax() {
    let s = store();
    seed_search(&s);
    let nasty = [
        "\"",
        "\"\"",
        "\"unterminated",
        "a\"b",
        "*",
        "inv*",
        "^invoice",
        "invoice AND",
        "AND",
        "OR",
        "NOT",
        "NEAR(invoice plan)",
        "(",
        ")",
        "((invoice",
        "{subject}: x",
        "subject:",
        "subject:\"",
        "from:\"",
        "from:*",
        "body:invoice",
        "nosuchcolumn:invoice",
        "-",
        "--",
        "-\"",
        "+invoice",
        "invoice;DROP TABLE messages;--",
        "' OR 1=1 --",
        "%",
        "_",
        "\\",
        "a\\\"b",
        "\u{0}",
        "inv\u{0}oice",
        "😀",
        "from:😀",
        "label:\"",
        "label:%",
        "filename:*.*",
        "in:",
        "is:",
        "has:",
        "before:",
        "after:9999/99/99",
        "older_than:x",
        "subject:(a OR b)",
        "to:{a b}",
        "\"\"\"\"\"",
        "a:b:c",
        ":",
        "::",
        "-:",
        "rowid:1",
        "messages_fts:x",
        "x NOT",
        "NOT x",
        "x OR",
        "\u{feff}",
        "\u{301}",
        "é\u{301}",
        "-(",
        "from:- to:-",
        "subject:- - -",
        "*inv",
        "\"*\"",
        "\"a\" \"\" \"b\"",
        "Ⓐ",
        "from:Ⓐ",
        "subject:Ⓐ",
        "-Ⓐ",
        "x Ⓐ",
        "²",
        "ⅷ",
        "\u{e000}",
        "\u{200b}",
        "a\u{200b}",
    ];
    for text in nasty {
        for scope in [AccountScope::All, AccountScope::One(AccountId(1))] {
            let query = search_query(scope, text);
            let page = s.list_threads(&query, &PageRequest::default());
            assert!(page.is_ok(), "list {text:?}: {:?}", page.err());
            let count = s.count_threads(&query);
            assert!(count.is_ok(), "count {text:?}: {:?}", count.err());
            assert_eq!(
                count.unwrap(),
                page.unwrap().threads.len() as u64,
                "{text:?}"
            );
        }
    }
    // Operators inside quotes or with FTS syntax are literal text.
    assert_eq!(found(&s, "inv*"), ["invoice", "plan"]);
    assert_eq!(
        found(&s, "invoice OR nonexistentword"),
        Vec::<String>::new(),
        "OR is a plain word locally"
    );
    assert_eq!(s.stats().unwrap().messages, 6, "nothing was dropped");
}

#[test]
fn search_index_tracks_edits_deletes_and_body_pruning() {
    let dir = tempfile::tempdir().unwrap();
    let s = SqliteStore::open_with(
        dir.path().join("r.db"),
        StoreOptions {
            body_cache_max_bytes: 60,
        },
    )
    .unwrap();
    let a = account(&s, "me@example.com");
    let mut m1 = message(a, "m1", "t1", "ada@x.org", "Mango season", T0, &["INBOX"]);
    m1.message.snippet = "short preview".into();
    apply(
        &s,
        a,
        vec![
            m1.clone(),
            message(a, "m2", "t2", "bob@x.org", "Papaya", T0 + DAY, &["INBOX"]),
        ],
    );
    assert_eq!(found(&s, "mango"), ["t1"]);
    assert_eq!(found(&s, "preview"), ["t1"]);

    // Subject and sender edits replace the old terms.
    m1.message.subject = "Guava season".into();
    m1.message.from = Address::new("Zed Zulu", "zed@x.org");
    apply(&s, a, vec![m1.clone()]);
    assert!(found(&s, "mango").is_empty() && found(&s, "from:ada").is_empty());
    assert_eq!(found(&s, "guava from:zulu"), ["t1"]);

    // With a body the body is indexed instead of the snippet...
    let old_body = MessageBody {
        plain: Some("deep inside the body lives a quokka".into()),
        html: None,
    };
    let new_body = MessageBody {
        plain: Some("a wombat wandered past the newer mail".into()),
        html: None,
    };
    s.put_body(a, &MessageId::new("m1"), &old_body).unwrap();
    assert_eq!(found(&s, "quokka"), ["t1"]);
    assert_eq!(s.body_cache_bytes().unwrap(), 35);
    // ...and when the cache is over its cap the oldest body is dropped and
    // the message falls back to its snippet.
    s.put_body(a, &MessageId::new("m2"), &new_body).unwrap();
    assert_eq!(s.body_cache_bytes().unwrap(), 72);
    s.optimize().unwrap();
    assert_eq!(s.body_cache_bytes().unwrap(), 37);
    assert!(s.get_body(a, &MessageId::new("m1")).unwrap().is_none());
    assert_eq!(
        s.get_body(a, &MessageId::new("m2")).unwrap(),
        Some(new_body)
    );
    assert_eq!(
        s.messages_missing_body(&ThreadKey::new(a, "t1")).unwrap(),
        vec![MessageId::new("m1")]
    );
    assert!(found(&s, "quokka").is_empty());
    assert_eq!(found(&s, "preview"), ["t1"]);
    assert_eq!(found(&s, "wombat"), ["t2"]);
    assert_eq!(s.prune_bodies(0).unwrap(), 1);
    assert_eq!(s.stats().unwrap().bodies, 0);

    // Deleted messages leave the index.
    s.apply_remote_batch(
        a,
        &RemoteBatch {
            deleted_messages: vec![MessageId::new("m1")],
            ..RemoteBatch::default()
        },
    )
    .unwrap();
    assert!(found(&s, "guava").is_empty());
    assert_eq!(found(&s, "papaya"), ["t2"]);
    check_invariants(&s);
}

// ---------------------------------------------------------------------------
// Outbox and optimistic state
// ---------------------------------------------------------------------------

#[test]
fn outbox_entries_are_queued_retried_failed_and_cancelled() {
    let s = store();
    let a = account(&s, "a@example.com");
    let b = account(&s, "b@example.com");
    apply(
        &s,
        a,
        vec![message(a, "m1", "t1", "x@x.org", "s", T0, &["INBOX"])],
    );
    let now = Timestamp(1_000_000);

    let first = s
        .apply_local_mutation(a, &modify_threads(&["t1"], &[], &["INBOX"]), now)
        .unwrap();
    let send = Mutation::SendDraft {
        draft_id: DraftId::new("local:d1"),
        not_before: now.plus(std::time::Duration::from_secs(10)),
    };
    let second = s
        .apply_local_mutation(a, &send, Timestamp(now.0 + 10_000))
        .unwrap();
    let other = s
        .apply_local_mutation(
            b,
            &Mutation::SaveDraft {
                draft_id: DraftId::new("local:d2"),
            },
            now,
        )
        .unwrap();
    assert!(first.mutation_id < second.mutation_id && second.mutation_id < other.mutation_id);
    assert_eq!(first.changes.threads_changed, vec![ThreadId::new("t1")]);
    assert!(second.changes.is_empty());

    // Only due entries of the account, oldest first, limited.
    let due = s.due_mutations(a, now, 10).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(
        (due[0].id, due[0].account_id, due[0].state, due[0].attempts),
        (first.mutation_id, a, MutationState::Pending, 0)
    );
    assert_eq!(due[0].mutation, modify_threads(&["t1"], &[], &["INBOX"]));
    assert_eq!(
        s.due_mutations(a, Timestamp(now.0 + 10_000), 10)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        s.due_mutations(a, Timestamp(now.0 + 10_000), 1).unwrap()[0].id,
        first.mutation_id
    );
    assert_eq!(s.list_mutations(AccountScope::All).unwrap().len(), 3);
    assert_eq!(s.stats().unwrap().pending_mutations, 3);

    // Transient failure: back off.
    s.retry_mutation(first.mutation_id, "HTTP 503", Timestamp(now.0 + 5_000))
        .unwrap();
    assert!(s.due_mutations(a, now, 10).unwrap().is_empty());
    let retried = &s.due_mutations(a, Timestamp(now.0 + 5_000), 10).unwrap()[0];
    assert_eq!(
        (
            retried.attempts,
            retried.last_error.as_deref(),
            retried.next_attempt_at
        ),
        (1, Some("HTTP 503"), Timestamp(now.0 + 5_000))
    );

    // Permanent failure: kept for display, never due again.
    s.fail_mutation(first.mutation_id, "HTTP 400").unwrap();
    assert!(
        s.due_mutations(a, Timestamp(i64::MAX), 10)
            .unwrap()
            .iter()
            .all(|m| m.id != first.mutation_id)
    );
    let failed = &s.list_mutations(AccountScope::One(a)).unwrap()[0];
    assert_eq!(
        (failed.state, failed.attempts, failed.last_error.as_deref()),
        (MutationState::Failed, 2, Some("HTTP 400"))
    );
    assert_eq!(s.stats().unwrap().pending_mutations, 2);

    // Undo-send and completion remove entries.
    assert!(s.cancel_mutation(second.mutation_id).unwrap());
    assert!(!s.cancel_mutation(second.mutation_id).unwrap());
    s.complete_mutation(other.mutation_id).unwrap();
    s.complete_mutation(other.mutation_id).unwrap();
    assert!(
        s.cancel_mutation(first.mutation_id).unwrap(),
        "dismissing a failure"
    );
    assert!(s.list_mutations(AccountScope::All).unwrap().is_empty());

    // An unknown account applies nothing and queues nothing.
    let err = s
        .apply_local_mutation(
            AccountId(404),
            &modify_threads(&["t1"], &["STARRED"], &[]),
            now,
        )
        .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err}");
    assert!(s.list_mutations(AccountScope::All).unwrap().is_empty());
}

#[test]
fn pending_mutations_are_overlaid_on_stale_server_data() {
    let s = store();
    let a = account(&s, "me@example.com");
    system_labels(&s, a);
    let server = |labels_m1: &[&str], labels_m2: &[&str]| RemoteBatch {
        threads: vec![RemoteThread {
            id: ThreadId::new("t1"),
            history_id: None,
            messages: vec![
                message(a, "m1", "t1", "ada@x.org", "Hi", T0, labels_m1),
                message(a, "m2", "t1", "bob@x.org", "Re: Hi", T0 + 1, labels_m2),
            ],
        }],
        ..RemoteBatch::default()
    };
    let stale = server(&["INBOX", "UNREAD"], &["INBOX", "UNREAD"]);
    s.apply_remote_batch(a, &stale).unwrap();
    apply(
        &s,
        a,
        vec![message(
            a,
            "m9",
            "t2",
            "cy@x.org",
            "Other",
            T0 + 2,
            &["INBOX"],
        )],
    );

    // The user archives + marks read t1 and stars only m2; none of it has
    // reached the server yet.
    let archive = s
        .apply_local_mutation(
            a,
            &modify_threads(&["t1"], &[], &["INBOX", "UNREAD"]),
            Timestamp(0),
        )
        .unwrap();
    let star = s
        .apply_local_mutation(
            a,
            &Mutation::ModifyMessages {
                message_ids: vec![
                    MessageId::new("m2"),
                    MessageId::new("m9"),
                    MessageId::new("unknown"),
                ],
                delta: LabelDelta::new(&["STARRED"], &[]),
            },
            Timestamp(0),
        )
        .unwrap();
    assert_eq!(
        star.changes.threads_changed,
        vec![ThreadId::new("t1"), ThreadId::new("t2")]
    );
    assert_eq!(listed(&s, a, "INBOX"), ["t2"]);
    assert_eq!(listed(&s, a, "STARRED"), ["t2", "t1"]);

    // A sync pass delivers the old server state for t1 (plus a new message).
    let mut with_new = stale.clone();
    with_new.threads[0].messages.push(message(
        a,
        "m3",
        "t1",
        "ada@x.org",
        "Re: Hi",
        T0 + 5,
        &["INBOX", "UNREAD"],
    ));
    let changes = s.apply_remote_batch(a, &with_new).unwrap();
    assert_eq!(changes.messages_added, vec![MessageId::new("m3")]);
    let t1 = summary(&s, a, "t1");
    assert!(
        !t1.in_inbox() && !t1.unread && t1.starred,
        "optimistic state wins: {t1:?}"
    );
    assert_eq!(listed(&s, a, "INBOX"), ["t2"]);
    let detail = s.get_thread(&ThreadKey::new(a, "t1")).unwrap().unwrap();
    let starred: Vec<bool> = detail
        .messages
        .iter()
        .map(|m| m.message.is_starred())
        .collect();
    assert_eq!(
        starred,
        [false, true, false],
        "message-level delta hits only its message"
    );
    assert!(
        summary(&s, a, "t2").starred,
        "threads the batch did not touch are left alone"
    );
    check_invariants(&s);

    // A failed mutation stops being overlaid: the server's view comes back.
    s.fail_mutation(archive.mutation_id, "HTTP 400").unwrap();
    s.apply_remote_batch(a, &stale).unwrap();
    let t1 = summary(&s, a, "t1");
    assert!(t1.in_inbox() && t1.unread && t1.starred && t1.message_count == 2);
    // Once the star is confirmed and removed, server data is authoritative.
    s.complete_mutation(star.mutation_id).unwrap();
    s.apply_remote_batch(a, &server(&["INBOX"], &["INBOX"]))
        .unwrap();
    let t1 = summary(&s, a, "t1");
    assert!(t1.in_inbox() && !t1.unread && !t1.starred);
    assert_eq!(counts(&s, a, "INBOX"), (2, 0));
    check_invariants(&s);
}

#[test]
fn drafts_are_saved_listed_deleted_and_rebound() {
    let s = store();
    let a = account(&s, "a@example.com");
    let b = account(&s, "b@example.com");
    let local = DraftId::new("local:1111");
    let mut draft = Draft::new(local.clone(), a);
    draft.to = vec![Address::new("Ada", "ada@x.org")];
    draft.subject = "Hello".into();
    draft.body = "First version".into();
    draft.thread_id = Some(ThreadId::new("t1"));
    draft.updated_at = Timestamp(T0);
    s.save_draft(&draft).unwrap();
    draft.body = "Second version".into();
    draft.updated_at = Timestamp(T0 + 10);
    s.save_draft(&draft).unwrap();
    assert_eq!(s.get_draft(a, &local).unwrap().unwrap(), draft);
    assert!(
        s.get_draft(b, &local).unwrap().is_none(),
        "drafts are per account"
    );

    let mut newer = Draft::new(DraftId::new("local:2222"), a);
    newer.updated_at = Timestamp(T0 + 20);
    let mut other = Draft::new(DraftId::new("local:3333"), b);
    other.updated_at = Timestamp(T0 + 15);
    s.save_draft(&newer).unwrap();
    s.save_draft(&other).unwrap();
    let order: Vec<String> = s
        .list_drafts(AccountScope::All)
        .unwrap()
        .iter()
        .map(|d| d.id.0.clone())
        .collect();
    assert_eq!(order, ["local:2222", "local:3333", "local:1111"]);
    assert_eq!(s.list_drafts(AccountScope::One(b)).unwrap(), vec![other]);
    let missing = Draft::new(DraftId::new("local:x"), AccountId(404));
    assert!(matches!(
        s.save_draft(&missing).unwrap_err(),
        Error::NotFound(_)
    ));

    // Queue work for the local id, then Gmail assigns the real one.
    let not_before = Timestamp(T0 + 5_000);
    let save = s
        .apply_local_mutation(
            a,
            &Mutation::SaveDraft {
                draft_id: local.clone(),
            },
            Timestamp(0),
        )
        .unwrap();
    let send = s
        .apply_local_mutation(
            a,
            &Mutation::SendDraft {
                draft_id: local.clone(),
                not_before,
            },
            not_before,
        )
        .unwrap();
    let unrelated = s
        .apply_local_mutation(
            a,
            &Mutation::DeleteDraft {
                draft_id: newer.id.clone(),
            },
            Timestamp(0),
        )
        .unwrap();
    let foreign = s
        .apply_local_mutation(
            b,
            &Mutation::SaveDraft {
                draft_id: local.clone(),
            },
            Timestamp(0),
        )
        .unwrap();
    s.fail_mutation(save.mutation_id, "HTTP 500").unwrap();
    let remote = DraftId::new("r-987");
    s.rebind_draft(a, &local, &remote).unwrap();

    assert!(s.get_draft(a, &local).unwrap().is_none());
    let rebound = s.get_draft(a, &remote).unwrap().unwrap();
    assert_eq!(rebound.id, remote);
    assert_eq!(
        (rebound.body.as_str(), rebound.updated_at),
        ("Second version", Timestamp(T0 + 10))
    );
    let by_id: BTreeMap<_, _> = s
        .list_mutations(AccountScope::All)
        .unwrap()
        .into_iter()
        .map(|m| (m.id, m))
        .collect();
    assert_eq!(
        by_id[&save.mutation_id].mutation,
        Mutation::SaveDraft {
            draft_id: remote.clone()
        }
    );
    assert_eq!(
        by_id[&send.mutation_id].mutation,
        Mutation::SendDraft {
            draft_id: remote.clone(),
            not_before
        }
    );
    assert_eq!(by_id[&send.mutation_id].next_attempt_at, not_before);
    assert_eq!(
        by_id[&unrelated.mutation_id].mutation,
        Mutation::DeleteDraft {
            draft_id: newer.id.clone()
        }
    );
    assert_eq!(
        by_id[&foreign.mutation_id].mutation,
        Mutation::SaveDraft {
            draft_id: local.clone()
        },
        "other accounts untouched"
    );
    // Rebinding again (or a draft that is gone) is harmless.
    s.rebind_draft(a, &local, &remote).unwrap();
    assert_eq!(s.list_drafts(AccountScope::One(a)).unwrap().len(), 2);

    assert!(s.delete_draft(a, &remote).unwrap());
    assert!(!s.delete_draft(a, &remote).unwrap());
    assert!(s.get_draft(a, &remote).unwrap().is_none());
}

// ---------------------------------------------------------------------------
// Contacts
// ---------------------------------------------------------------------------

#[test]
fn contacts_are_learned_from_mail_and_ranked() {
    let s = store();
    let a = account(&s, "me@example.com");
    let b = account(&s, "other@example.com");
    let received =
        |id: &str, from: &str, date: i64| message(a, id, id, from, "s", date, &["INBOX"]);
    let mut sent = message(a, "s1", "s1", "Me <me@example.com>", "s", T0 + 5, &["SENT"]);
    sent.message.to = vec![
        Address::new("Dana Scully", "dana@fbi.example"),
        Address::bare("ME@example.com"),
    ];
    sent.message.cc = vec![Address::new("Fox Mulder", "fox@fbi.example")];
    let mut draft = message(a, "d1", "d1", "me@example.com", "s", T0 + 6, &["DRAFT"]);
    draft.message.to = vec![Address::bare("never-sent@x.org")];
    apply(
        &s,
        a,
        vec![
            received("r1", "Alan Turing <alan@bletchley.example>", T0),
            received("r2", "Alan M. Turing <ALAN@bletchley.example>", T0 + 1),
            received("r3", "alan@bletchley.example", T0 + 2),
            received("r4", "Ada Lovelace <ada@analytical.example>", T0 + 3),
            received("r5", "Élodie Dupont <elodie@fr.example>", T0 + 4),
            received("r6", "50%_off <deals@shop.example>", T0 + 4),
            sent,
            draft,
        ],
    );
    apply(
        &s,
        b,
        vec![message(
            b,
            "x1",
            "x1",
            "Dana K. Scully <dana@fbi.example>",
            "s",
            T0 + 9,
            &["INBOX"],
        )],
    );

    let emails = |scope, prefix: &str, limit| -> Vec<String> {
        s.suggest_contacts(scope, prefix, limit)
            .unwrap()
            .into_iter()
            .map(|c| c.email)
            .collect()
    };
    let one = AccountScope::One(a);
    // People written to first, then by frequency, then recency. Own address
    // and draft recipients are never suggested.
    assert_eq!(
        emails(one, "", 10),
        [
            "dana@fbi.example",
            "fox@fbi.example",
            "alan@bletchley.example",
            "deals@shop.example",
            "elodie@fr.example",
            "ada@analytical.example",
        ]
    );
    assert_eq!(emails(one, "", 2).len(), 2);
    // Word-start matching on name and address, case-insensitive.
    assert_eq!(
        emails(one, "a", 10),
        ["alan@bletchley.example", "ada@analytical.example"]
    );
    assert_eq!(emails(one, "TUR", 10), ["alan@bletchley.example"]);
    assert_eq!(
        emails(one, "fbi", 10),
        ["dana@fbi.example", "fox@fbi.example"]
    );
    assert_eq!(
        emails(one, "lan", 10),
        Vec::<String>::new(),
        "not a substring match"
    );
    assert_eq!(emails(one, "élo", 10), ["elodie@fr.example"]);
    assert_eq!(emails(one, "50%", 10), ["deals@shop.example"]);
    assert!(emails(one, "%", 10).is_empty() && emails(one, "_", 10).is_empty());
    // The most recent display name wins; re-syncing a message does not recount.
    let alan = &s.suggest_contacts(one, "alan", 1).unwrap()[0];
    assert_eq!(alan.name.as_deref(), Some("Alan M. Turing"));
    apply(
        &s,
        a,
        vec![received(
            "r4",
            "Ada Lovelace <ada@analytical.example>",
            T0 + 3,
        )],
    );
    assert_eq!(emails(one, "", 10)[5], "ada@analytical.example");
    // Scopes: the unified view merges per address.
    assert_eq!(emails(AccountScope::One(b), "", 10), ["dana@fbi.example"]);
    let all = s.suggest_contacts(AccountScope::All, "dana", 10).unwrap();
    assert_eq!(
        all,
        vec![Address::new("Dana K. Scully", "dana@fbi.example")]
    );
}

// ---------------------------------------------------------------------------
// Files, maintenance, concurrency, scale
// ---------------------------------------------------------------------------

#[test]
fn data_survives_reopen_and_stats_and_optimize_work() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("romail.db");
    let a;
    {
        let s = SqliteStore::open(&path).unwrap();
        a = account(&s, "me@example.com");
        testkit::seed_mailbox(&s, a, &MailboxSpec::new(1, 600)).unwrap();
        s.set_setting("ui.last_view", "INBOX").unwrap();
        s.optimize().unwrap();
        let stats = s.stats().unwrap();
        assert_eq!(
            (stats.accounts, stats.messages, stats.schema_version),
            (1, 600, SCHEMA_VERSION)
        );
        assert!(stats.threads > 100 && stats.threads < 600 && stats.bodies > 50);
        assert!(stats.db_bytes > 100_000, "{}", stats.db_bytes);
    }
    let s = SqliteStore::open(&path).unwrap();
    let store: &dyn MailStore = &s;
    assert_eq!(
        store.get_setting("ui.last_view").unwrap().as_deref(),
        Some("INBOX")
    );
    store.delete_setting("ui.last_view").unwrap();
    assert_eq!(store.get_setting("ui.last_view").unwrap(), None);
    assert_eq!(store.stats().unwrap().messages, 600);
    let inbox = label_query(AccountScope::One(a), "INBOX");
    let page = store.list_threads(&inbox, &PageRequest::top(50)).unwrap();
    assert_eq!(page.threads.len(), 50);
    assert!(
        page.threads
            .windows(2)
            .all(|w| w[0].last_date >= w[1].last_date)
    );
    assert!(store.count_threads(&inbox).unwrap() >= 50);
    assert!(!found(&s, testkit::TYPICAL_WORD).is_empty());
    check_invariants(&s);
    assert_eq!(
        SqliteStore::open_in_memory()
            .unwrap()
            .stats()
            .unwrap()
            .db_bytes,
        0
    );
}

#[test]
fn readers_are_not_blocked_by_and_stay_consistent_with_a_busy_writer() {
    let (_dir, s) = file_store();
    let s = Arc::new(s);
    let a = account(&s, "me@example.com");
    let threads = testkit::synthetic_threads(a, &MailboxSpec::new(7, 3000));
    let total_threads = threads.len();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let readers: Vec<_> = (0..4)
        .map(|i| {
            let s = s.clone();
            let done = done.clone();
            std::thread::spawn(move || {
                let all = label_query(AccountScope::One(a), "ROMAIL_ALL");
                let mut reads = 0u32;
                let mut last_count = 0;
                while !done.load(std::sync::atomic::Ordering::Relaxed) || reads < 20 {
                    let count = s.count_threads(&all).unwrap();
                    assert!(count >= last_count, "counts only grow while seeding");
                    last_count = count;
                    let page = s.list_threads(&all, &PageRequest::top(100)).unwrap();
                    assert!(
                        page.threads
                            .windows(2)
                            .all(|w| w[0].last_date >= w[1].last_date)
                    );
                    for t in page.threads.iter().take(3) {
                        // Every listed thread is readable in full.
                        let detail = s.get_thread(&t.key).unwrap();
                        assert!(detail.is_some_and(|d| !d.messages.is_empty()));
                    }
                    if i == 0 {
                        s.list_threads(
                            &search_query(AccountScope::All, "the is:read"),
                            &PageRequest::top(20),
                        )
                        .unwrap();
                        s.list_labels(a).unwrap();
                    }
                    reads += 1;
                }
                reads
            })
        })
        .collect();

    let mut iter = threads.into_iter().peekable();
    let mut archived = 0;
    while iter.peek().is_some() {
        let batch: Vec<RemoteThread> = iter.by_ref().take(100).collect();
        let first = batch[0].id.clone();
        s.apply_remote_batch(
            a,
            &RemoteBatch {
                threads: batch,
                ..RemoteBatch::default()
            },
        )
        .unwrap();
        s.apply_local_mutation(
            a,
            &Mutation::ModifyThreads {
                thread_ids: vec![first],
                delta: LabelDelta::new(&["STARRED"], &["INBOX"]),
            },
            Timestamp(0),
        )
        .unwrap();
        archived += 1;
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    for reader in readers {
        assert!(reader.join().unwrap() >= 20);
    }
    assert_eq!(s.stats().unwrap().threads as usize, total_threads);
    assert_eq!(
        s.list_mutations(AccountScope::One(a)).unwrap().len(),
        archived
    );
    check_invariants(&s);
}

#[test]
fn derived_data_stays_consistent_under_random_operations() {
    let s = store();
    let a = account(&s, "me@example.com");
    let mut rng = testkit::Rng::new(20240601);
    let label_pool = [
        "INBOX",
        "UNREAD",
        "STARRED",
        "IMPORTANT",
        "SENT",
        "TRASH",
        "SPAM",
        "Label_1",
        "Label_2",
        "DRAFT",
    ];
    let random_labels = |rng: &mut testkit::Rng| -> Vec<&'static str> {
        label_pool
            .iter()
            .copied()
            .filter(|_| rng.chance(25))
            .collect()
    };
    let mut pending = Vec::new();
    for step in 0..400 {
        let thread = format!("t{}", rng.below(25));
        let msg = format!("m{}", rng.below(80));
        match rng.below(9) {
            0..=2 => {
                let labels = random_labels(&mut rng);
                let mut m = message(
                    a,
                    &msg,
                    &thread,
                    &format!("p{}@x.org", rng.below(5)),
                    "subj",
                    T0 + rng.below(1000) as i64,
                    &labels,
                );
                if rng.chance(30) {
                    m.message.attachments = vec![attachment("2", "f.pdf", 1)];
                    m.attachments_known = true;
                }
                if rng.chance(30) {
                    m.body = Some(MessageBody {
                        plain: Some(format!("body {step}")),
                        html: None,
                    });
                }
                apply(&s, a, vec![m]);
            }
            3 => {
                // Whole-thread replacement with 0..3 messages.
                let n = rng.below(4);
                let messages = (0..n)
                    .map(|i| {
                        let labels = random_labels(&mut rng);
                        message(
                            a,
                            &format!("{thread}-r{i}"),
                            &thread,
                            "r@x.org",
                            "subj",
                            T0 + rng.below(1000) as i64,
                            &labels,
                        )
                    })
                    .collect();
                let batch = RemoteBatch {
                    threads: vec![RemoteThread {
                        id: ThreadId::new(thread.as_str()),
                        history_id: None,
                        messages,
                    }],
                    ..RemoteBatch::default()
                };
                s.apply_remote_batch(a, &batch).unwrap();
            }
            4 => {
                let add = random_labels(&mut rng);
                let remove = random_labels(&mut rng);
                let result = s
                    .apply_local_mutation(
                        a,
                        &modify_threads(&[thread.as_str()], &add, &remove),
                        Timestamp(0),
                    )
                    .unwrap();
                pending.push(result.mutation_id);
            }
            5 => {
                let delta = LabelDelta::new(&random_labels(&mut rng), &random_labels(&mut rng));
                let batch = RemoteBatch {
                    label_changes: vec![(MessageId::new(msg.as_str()), delta)],
                    ..RemoteBatch::default()
                };
                s.apply_remote_batch(a, &batch).unwrap();
            }
            6 => {
                let batch = RemoteBatch {
                    deleted_messages: vec![MessageId::new(msg.as_str())],
                    deleted_threads: if rng.chance(20) {
                        vec![ThreadId::new(thread.as_str())]
                    } else {
                        vec![]
                    },
                    ..RemoteBatch::default()
                };
                s.apply_remote_batch(a, &batch).unwrap();
            }
            7 => {
                let mutation = if rng.chance(50) {
                    Mutation::TrashThreads {
                        thread_ids: vec![ThreadId::new(thread.as_str())],
                    }
                } else {
                    Mutation::UntrashThreads {
                        thread_ids: vec![ThreadId::new(thread.as_str())],
                    }
                };
                pending.push(
                    s.apply_local_mutation(a, &mutation, Timestamp(0))
                        .unwrap()
                        .mutation_id,
                );
            }
            _ => {
                // The server confirms or rejects something.
                if !pending.is_empty() {
                    let id = pending.swap_remove(rng.below(pending.len() as u64) as usize);
                    if rng.chance(70) {
                        s.complete_mutation(id).unwrap()
                    } else {
                        s.fail_mutation(id, "x").unwrap()
                    }
                }
            }
        }
        if step % 40 == 39 {
            check_invariants(&s);
        }
    }
    check_invariants(&s);
    // Lists agree with counts for every label that has members.
    for label in label_pool.iter().chain(&["ROMAIL_ALL"]) {
        let query = label_query(AccountScope::One(a), label);
        let page = s.list_threads(&query, &PageRequest::top(500)).unwrap();
        assert_eq!(
            page.threads.len() as u64,
            s.count_threads(&query).unwrap(),
            "{label}"
        );
        assert!(
            page.threads
                .windows(2)
                .all(|w| (w[0].last_date, &w[0].key.thread_id)
                    > (w[1].last_date, &w[1].key.thread_id))
        );
    }
    assert!(
        s.stats().unwrap().threads > 5,
        "the run should leave a non-trivial mailbox"
    );
}

/// Account tags, label preferences and edits, shared labels, the MCP audit
/// trail and the v3 migration.
mod channels;
mod crm;
mod identities;
mod round3;
mod round4;
mod tags_and_shared;

#[test]
fn connections_cursors_and_backfill_state_are_persisted() {
    use rumomail_core::account::{Connection, ConnectionKind, ServerSettings, SyncCursor};
    use rumomail_core::syncpolicy::BackfillState;

    let s = store();
    // The default kind of a stored account is the Gmail API...
    let api = account(&s, "api@example.com");
    assert_eq!(
        s.get_account(api).unwrap().unwrap().connection,
        Connection::GmailApi
    );
    // ...and an IMAP account keeps its (non-secret) server settings.
    let settings = ServerSettings::gmail("imap@example.com");
    let mut imap = s
        .insert_account(&NewAccount {
            email: "imap@example.com".into(),
            display_name: "Imap".into(),
            connection: Connection::ImapSmtp {
                settings: settings.clone(),
            },
        })
        .unwrap();
    assert_eq!(imap.connection_kind(), ConnectionKind::ImapSmtp);
    assert_eq!(imap.connection.settings(), Some(&settings));
    let listed = s.list_accounts().unwrap();
    assert_eq!(listed[1].connection, imap.connection);

    // Editing the server settings goes through `update_account`.
    let mut edited = settings;
    edited.smtp.port = 587;
    imap.connection = Connection::ImapSmtp {
        settings: edited.clone(),
    };
    s.update_account(&imap).unwrap();
    assert_eq!(
        s.find_account_by_email("IMAP@example.com")
            .unwrap()
            .unwrap()
            .connection
            .settings(),
        Some(&edited)
    );

    // The opaque cursor and the backfill state round-trip through
    // `set_sync_state`...
    let backfill = BackfillState {
        page_token: Some("older-2".into()),
        threads_synced: 700,
        oldest_synced: Some(Timestamp(T0)),
        complete: false,
        paused: true,
        estimated_total: 12_000,
    };
    let state = SyncState {
        cursor: Some(SyncCursor("{\"v\":1,\"mailboxes\":[]}".into())),
        backfill: backfill.clone(),
        initial_sync_done: true,
        ..SyncState::default()
    };
    s.set_sync_state(imap.id, &state).unwrap();
    assert_eq!(s.sync_state(imap.id).unwrap(), state);

    // ...and are advanced by a remote batch, in its transaction, without
    // disturbing the rest of the state.
    let next = BackfillState {
        page_token: None,
        threads_synced: 800,
        complete: true,
        ..backfill
    };
    s.apply_remote_batch(
        imap.id,
        &RemoteBatch {
            cursor: Some(SyncCursor("next".into())),
            backfill: Some(next.clone()),
            ..RemoteBatch::default()
        },
    )
    .unwrap();
    let after = s.sync_state(imap.id).unwrap();
    assert_eq!(after.cursor, Some(SyncCursor("next".into())));
    assert_eq!(after.backfill, next);
    assert!(after.initial_sync_done);
    assert_eq!(after.effective_cursor(), Some(SyncCursor("next".into())));

    // A Gmail API account's cursor still follows its history id.
    s.apply_remote_batch(
        api,
        &RemoteBatch {
            history_id: Some(HistoryId(77)),
            ..RemoteBatch::default()
        },
    )
    .unwrap();
    assert_eq!(
        s.sync_state(api).unwrap().effective_cursor(),
        Some(SyncCursor::gmail_history(HistoryId(77)))
    );
}

//! Round-3 store features: snooze and mute, complete label sets, filters,
//! vacation responder, blocked senders, the contacts view, scheduled sends,
//! pruning, cleaned snippets, the v5 migration, and cancellable / bounded
//! search.

use std::time::{Duration, Instant};

use rumomail_core::cancel::{CancelToken, Supersede};
use rumomail_core::contacts::{ContactOrder, ContactQuery};
use rumomail_core::filters::{
    BlockedSender, FilterAction, FilterCriteria, FilterSpec, RemoteFilter, VacationSettings,
};
use rumomail_core::ids::FilterId;
use rumomail_core::labels::ReservedLabel;
use rumomail_core::snooze::SnoozedThread;
use rumomail_core::syncpolicy::{BackfillPolicy, BackfillState, backfill_policy_key};
use rumomail_core::unsubscribe::UnsubscribeInfo;

use super::*;

const SNOOZED: &str = "Label_snz";
const MUTED: &str = "Label_mut";

fn keys(page: &ThreadPage) -> Vec<(i64, String)> {
    page.threads
        .iter()
        .map(|t| (t.key.account_id.0, t.key.thread_id.0.clone()))
        .collect()
}

/// System labels plus the two reserved labels under the given ids.
fn labels_with_reserved(store: &SqliteStore, account: AccountId, snoozed: &str, muted: &str) {
    let mut all: Vec<RemoteLabel> = [
        "INBOX", "SENT", "DRAFT", "TRASH", "SPAM", "STARRED", "UNREAD",
    ]
    .iter()
    .map(|id| remote_label(id, id, LabelKind::System))
    .collect();
    let mut snoozed = remote_label(snoozed, "Romail/Snoozed", LabelKind::User);
    snoozed.show_in_sidebar = false;
    let mut muted = remote_label(muted, "Romail/Muted", LabelKind::User);
    muted.show_in_sidebar = false;
    all.push(snoozed);
    all.push(muted);
    all.push(remote_label("Label_1", "Work", LabelKind::User));
    store.replace_labels(account, &all).unwrap();
}

fn snooze(threads: &[&str], wake_at: i64) -> Mutation {
    Mutation::SnoozeThreads {
        thread_ids: threads.iter().map(|t| ThreadId::new(*t)).collect(),
        label_id: LabelId::new(SNOOZED),
        wake_at: Timestamp(wake_at),
    }
}

fn unsnooze(threads: &[&str], resurfaced_at: Option<i64>) -> Mutation {
    Mutation::UnsnoozeThreads {
        thread_ids: threads.iter().map(|t| ThreadId::new(*t)).collect(),
        label_id: LabelId::new(SNOOZED),
        resurfaced_at: resurfaced_at.map(Timestamp),
    }
}

fn reserved_query(scope: AccountScope, which: ReservedLabel) -> ThreadQuery {
    ThreadQuery::new(scope, MailboxView::Reserved(which))
}

fn wake_times(list: &[SnoozedThread]) -> Vec<(i64, String, i64)> {
    list.iter()
        .map(|s| (s.key.account_id.0, s.key.thread_id.0.clone(), s.wake_at.0))
        .collect()
}

/// Three inbox threads `t1` (oldest) to `t3` (newest), one message each.
fn three_inbox_threads(s: &SqliteStore, a: AccountId) {
    apply(
        s,
        a,
        vec![
            message(a, "m1", "t1", "ada@x.org", "one", T0, &["INBOX"]),
            message(
                a,
                "m2",
                "t2",
                "bob@x.org",
                "two",
                T0 + 1000,
                &["INBOX", "UNREAD"],
            ),
            message(a, "m3", "t3", "cy@x.org", "three", T0 + 2000, &["INBOX"]),
        ],
    );
}

// ---------------------------------------------------------------------------
// Snooze and mute
// ---------------------------------------------------------------------------

#[test]
fn snoozing_hides_a_thread_until_its_wake_time_and_brings_it_back_on_top() {
    let s = store();
    let a = account(&s, "me@example.com");
    labels_with_reserved(&s, a, SNOOZED, MUTED);
    three_inbox_threads(&s, a);
    let wake = T0 + DAY;

    let done = s
        .apply_local_mutation(a, &snooze(&["t1"], wake), Timestamp(0))
        .unwrap();
    assert_eq!(done.changes.threads_changed, [ThreadId::new("t1")]);
    assert!(done.changes.labels_changed.contains(&LabelId::new("INBOX")));
    assert!(done.changes.labels_changed.contains(&LabelId::new(SNOOZED)));

    // Out of the Inbox, under Snoozed, with its wake time on the row.
    assert_eq!(listed(&s, a, "INBOX"), ["t3", "t2"]);
    let snoozed_view = reserved_query(AccountScope::All, ReservedLabel::Snoozed);
    let page = s
        .list_threads(&snoozed_view, &PageRequest::top(10))
        .unwrap();
    assert_eq!(ids(&page), ["t1"]);
    assert_eq!(s.count_threads(&snoozed_view).unwrap(), 1);
    let row = summary(&s, a, "t1");
    assert_eq!(row.local.snoozed_until, Some(Timestamp(wake)));
    assert!(row.is_snoozed() && !row.in_inbox() && !row.local.muted);
    assert_eq!(page.threads[0].local, row.local);
    assert_eq!(
        s.get_thread(&ThreadKey::new(a, "t1"))
            .unwrap()
            .unwrap()
            .summary
            .local,
        row.local
    );
    assert_eq!(summary(&s, a, "t2").local, Default::default());

    // The worker's view: nothing due before the wake time, the thread after.
    assert_eq!(
        wake_times(&s.list_snoozes(AccountScope::All).unwrap()),
        [(a.0, "t1".into(), wake)]
    );
    assert!(
        s.due_snoozes(a, Timestamp(wake - 1), 10)
            .unwrap()
            .is_empty()
    );
    let due = s.due_snoozes(a, Timestamp(wake), 10).unwrap();
    assert_eq!(wake_times(&due), [(a.0, "t1".into(), wake)]);
    assert!(due[0].snoozed_at.0 > 0, "when it was snoozed is remembered");

    // Re-snoozing only moves the wake time, and still reports the thread.
    let later = wake + DAY;
    let again = s
        .apply_local_mutation(a, &snooze(&["t1"], later), Timestamp(0))
        .unwrap();
    assert_eq!(again.changes.threads_changed, [ThreadId::new("t1")]);
    assert_eq!(
        summary(&s, a, "t1").local.snoozed_until,
        Some(Timestamp(later))
    );
    assert!(s.due_snoozes(a, Timestamp(wake), 10).unwrap().is_empty());
    check_invariants(&s);

    // The wake-up: back in the Inbox, sorted as if it had just arrived.
    let now = T0 + 3 * DAY;
    s.apply_local_mutation(a, &unsnooze(&["t1"], Some(now)), Timestamp(0))
        .unwrap();
    assert_eq!(listed(&s, a, "INBOX"), ["t1", "t3", "t2"]);
    let row = summary(&s, a, "t1");
    assert_eq!(row.local.snoozed_until, None);
    assert_eq!(row.local.resurfaced_at, Some(Timestamp(now)));
    assert_eq!(
        row.last_date,
        Timestamp(T0),
        "the mail itself is as old as before"
    );
    assert_eq!(row.sort_date(), Timestamp(now));
    assert!(s.list_snoozes(AccountScope::All).unwrap().is_empty());
    assert!(
        s.due_snoozes(a, Timestamp(now + DAY), 10)
            .unwrap()
            .is_empty()
    );
    assert!(
        s.list_threads(&snoozed_view, &PageRequest::top(10))
            .unwrap()
            .threads
            .is_empty()
    );
    // Cursors carry the sort date: paging past the resurfaced row works.
    let first = s
        .list_threads(
            &label_query(AccountScope::All, "INBOX"),
            &PageRequest::top(1),
        )
        .unwrap();
    let cursor = first.next.clone().unwrap();
    assert_eq!(cursor, ThreadCursor::after(&first.threads[0]));
    assert_eq!(cursor.last_date, Timestamp(now));
    let rest = s
        .list_threads(
            &label_query(AccountScope::All, "INBOX"),
            &PageRequest::after(cursor, 10),
        )
        .unwrap();
    assert_eq!(ids(&rest), ["t3", "t2"]);
    // Search orders by the same key.
    assert_eq!(
        ids(&s
            .list_threads(
                &search_query(AccountScope::All, "in:inbox"),
                &PageRequest::top(10)
            )
            .unwrap()),
        ["t1", "t3", "t2"]
    );
    check_invariants(&s);

    // A newer message ends the boost: the thread sorts by its mail again.
    apply(
        &s,
        a,
        vec![message(
            a,
            "m1b",
            "t1",
            "ada@x.org",
            "Re: one",
            now + 5000,
            &["INBOX"],
        )],
    );
    let row = summary(&s, a, "t1");
    assert_eq!(row.local.resurfaced_at, None);
    assert_eq!(row.sort_date(), Timestamp(now + 5000));
    check_invariants(&s);
}

#[test]
fn a_manual_unsnooze_returns_the_thread_to_its_normal_position() {
    let s = store();
    let a = account(&s, "me@example.com");
    labels_with_reserved(&s, a, SNOOZED, MUTED);
    three_inbox_threads(&s, a);
    s.apply_local_mutation(a, &snooze(&["t1", "t2"], T0 + DAY), Timestamp(0))
        .unwrap();
    assert_eq!(listed(&s, a, "INBOX"), ["t3"]);
    assert_eq!(listed(&s, a, SNOOZED), ["t2", "t1"]);

    // A queued un-snooze takes the thread out of the due list even if it is
    // snoozed again behind it.
    let back = s
        .apply_local_mutation(a, &unsnooze(&["t1"], None), Timestamp(0))
        .unwrap();
    assert_eq!(listed(&s, a, "INBOX"), ["t3", "t1"]);
    assert_eq!(summary(&s, a, "t1").local, Default::default());
    s.apply_local_mutation(a, &snooze(&["t1"], T0 + 10), Timestamp(0))
        .unwrap();
    assert_eq!(
        wake_times(&s.due_snoozes(a, Timestamp(T0 + 2 * DAY), 10).unwrap()),
        [(a.0, "t2".into(), T0 + DAY)],
        "t1 is on its way back already"
    );
    s.complete_mutation(back.mutation_id).unwrap();
    assert_eq!(
        wake_times(&s.due_snoozes(a, Timestamp(T0 + 2 * DAY), 10).unwrap()),
        [(a.0, "t1".into(), T0 + 10), (a.0, "t2".into(), T0 + DAY)],
        "soonest first"
    );
    assert_eq!(
        s.due_snoozes(a, Timestamp(T0 + 2 * DAY), 1).unwrap().len(),
        1
    );

    // Snoozing in an account that does not exist is reported as such.
    assert!(matches!(
        s.apply_local_mutation(AccountId(404), &snooze(&["t1"], T0), Timestamp(0))
            .unwrap_err(),
        Error::NotFound(_)
    ));
    check_invariants(&s);
}

#[test]
fn a_snooze_ended_elsewhere_forgets_its_wake_time_but_stale_data_does_not() {
    let s = store();
    let a = account(&s, "me@example.com");
    labels_with_reserved(&s, a, SNOOZED, MUTED);
    three_inbox_threads(&s, a);
    let wake = T0 + DAY;
    let queued = s
        .apply_local_mutation(a, &snooze(&["t1", "t2"], wake), Timestamp(0))
        .unwrap();

    // The server has not seen the snooze yet: its (stale) copy still says
    // Inbox. The pending entry is overlaid, so the snooze stands.
    apply(
        &s,
        a,
        vec![message(
            a,
            "m1",
            "t1",
            "ada@x.org",
            "one",
            T0,
            &["INBOX", "STARRED"],
        )],
    );
    let row = summary(&s, a, "t1");
    assert_eq!(row.local.snoozed_until, Some(Timestamp(wake)));
    assert!(!row.in_inbox() && row.starred);

    // The server confirms; a later sync shows t1 moved back to the Inbox by
    // another client and t2 still snoozed.
    s.complete_mutation(queued.mutation_id).unwrap();
    apply(
        &s,
        a,
        vec![
            message(a, "m1", "t1", "ada@x.org", "one", T0, &["INBOX"]),
            message(
                a,
                "m2",
                "t2",
                "bob@x.org",
                "two",
                T0 + 1000,
                &[SNOOZED, "UNREAD"],
            ),
        ],
    );
    assert_eq!(summary(&s, a, "t1").local, Default::default());
    assert_eq!(
        summary(&s, a, "t2").local.snoozed_until,
        Some(Timestamp(wake))
    );
    assert_eq!(
        wake_times(&s.list_snoozes(AccountScope::One(a)).unwrap()),
        [(a.0, "t2".into(), wake)]
    );

    // Removing just the label elsewhere (the thread stays archived) also
    // ends the snooze, reported as a complete label set the way IMAP does.
    s.apply_remote_batch(
        a,
        &RemoteBatch {
            label_sets: vec![(MessageId::new("m2"), vec![LabelId::new("UNREAD")])],
            ..RemoteBatch::default()
        },
    )
    .unwrap();
    assert_eq!(summary(&s, a, "t2").local, Default::default());
    assert!(s.list_snoozes(AccountScope::All).unwrap().is_empty());
    check_invariants(&s);
}

#[test]
fn wake_times_survive_a_full_resync_but_not_the_thread_being_deleted() {
    let s = store();
    let a = account(&s, "me@example.com");
    labels_with_reserved(&s, a, SNOOZED, MUTED);
    three_inbox_threads(&s, a);
    let wake = T0 + DAY;
    let queued = s
        .apply_local_mutation(a, &snooze(&["t1", "t2"], wake), Timestamp(0))
        .unwrap();
    s.complete_mutation(queued.mutation_id).unwrap();

    // The sync cursor expired: everything cached is dropped and re-fetched.
    s.clear_mailbox(a).unwrap();
    assert!(listed(&s, a, "ROMAIL_ALL").is_empty());
    assert_eq!(
        s.list_snoozes(AccountScope::All).unwrap().len(),
        2,
        "wake times are kept"
    );
    assert_eq!(s.due_snoozes(a, Timestamp(wake), 10).unwrap().len(), 2);
    apply(
        &s,
        a,
        vec![
            message(a, "m1", "t1", "ada@x.org", "one", T0, &[SNOOZED]),
            message(a, "m2", "t2", "bob@x.org", "two", T0 + 1000, &[SNOOZED]),
            message(a, "m3", "t3", "cy@x.org", "three", T0 + 2000, &["INBOX"]),
        ],
    );
    assert_eq!(
        summary(&s, a, "t1").local.snoozed_until,
        Some(Timestamp(wake))
    );
    assert_eq!(
        summary(&s, a, "t2").local.snoozed_until,
        Some(Timestamp(wake))
    );
    check_invariants(&s);

    // Deleted on the server: nothing is left to wake. Trashed: neither.
    s.apply_remote_batch(
        a,
        &RemoteBatch {
            deleted_threads: vec![ThreadId::new("t1")],
            ..RemoteBatch::default()
        },
    )
    .unwrap();
    apply(
        &s,
        a,
        vec![message(
            a,
            "m2",
            "t2",
            "bob@x.org",
            "two",
            T0 + 1000,
            &[SNOOZED, "TRASH"],
        )],
    );
    assert!(s.list_snoozes(AccountScope::All).unwrap().is_empty());
    assert_eq!(summary(&s, a, "t2").local, Default::default());
    // Deleting the account takes its wake times along.
    s.apply_local_mutation(a, &snooze(&["t3"], wake), Timestamp(0))
        .unwrap();
    assert_eq!(s.list_snoozes(AccountScope::All).unwrap().len(), 1);
    s.delete_account(a).unwrap();
    assert!(s.list_snoozes(AccountScope::All).unwrap().is_empty());
}

#[test]
fn a_snooze_label_still_being_created_is_recognised_and_survives_its_rebind() {
    let s = store();
    let a = account(&s, "me@example.com");
    system_labels(&s, a);
    three_inbox_threads(&s, a);
    assert_eq!(s.reserved_label(a, ReservedLabel::Snoozed).unwrap(), None);
    assert!(
        s.list_threads(
            &reserved_query(AccountScope::All, ReservedLabel::Snoozed),
            &PageRequest::top(5)
        )
        .unwrap()
        .threads
        .is_empty(),
        "no label yet: an empty view, not an error"
    );

    // First use: the label is created locally, then the snooze names it.
    let local = LabelId::new("local:snz");
    s.apply_local_mutation(
        a,
        &Mutation::CreateLabel {
            label_id: local.clone(),
            spec: ReservedLabel::Snoozed.spec(),
        },
        Timestamp(0),
    )
    .unwrap();
    let wake = T0 + DAY;
    s.apply_local_mutation(
        a,
        &Mutation::SnoozeThreads {
            thread_ids: vec![ThreadId::new("t2")],
            label_id: local.clone(),
            wake_at: Timestamp(wake),
        },
        Timestamp(0),
    )
    .unwrap();
    assert_eq!(
        s.reserved_label(a, ReservedLabel::Snoozed)
            .unwrap()
            .unwrap()
            .id,
        local
    );
    assert_eq!(
        summary(&s, a, "t2").local.snoozed_until,
        Some(Timestamp(wake))
    );

    // Gmail assigns the real id: the thread is still snoozed, under it.
    let remote = LabelId::new("Label_77");
    s.rebind_label(a, &local, &remote).unwrap();
    let row = summary(&s, a, "t2");
    assert_eq!(row.local.snoozed_until, Some(Timestamp(wake)));
    assert!(row.has_label("Label_77"));
    assert_eq!(
        ids(&s
            .list_threads(
                &reserved_query(AccountScope::One(a), ReservedLabel::Snoozed),
                &PageRequest::top(5)
            )
            .unwrap()),
        ["t2"]
    );
    match &s
        .list_mutations(AccountScope::All)
        .unwrap()
        .last()
        .unwrap()
        .mutation
    {
        Mutation::SnoozeThreads { label_id, .. } => assert_eq!(label_id, &remote),
        other => panic!("unexpected {other:?}"),
    }
    check_invariants(&s);
}

#[test]
fn muted_threads_are_marked_and_listed_across_accounts() {
    let s = store();
    let a = account(&s, "a@example.com");
    let b = account(&s, "b@example.com");
    let c = account(&s, "c@example.com");
    // The reserved labels have different ids in each account; c has none.
    labels_with_reserved(&s, a, SNOOZED, MUTED);
    labels_with_reserved(&s, b, "Label_9", "Label_8");
    system_labels(&s, c);
    for (account, base) in [(a, 0), (b, 500), (c, 900)] {
        apply(
            &s,
            account,
            vec![
                message(account, "m1", "t1", "x@x.org", "one", T0 + base, &["INBOX"]),
                message(
                    account,
                    "m2",
                    "t2",
                    "y@x.org",
                    "two",
                    T0 + base + 100,
                    &["INBOX"],
                ),
            ],
        );
    }
    // Mute is a plain label change.
    s.apply_local_mutation(
        a,
        &modify_threads(&["t1"], &[MUTED], &["INBOX"]),
        Timestamp(0),
    )
    .unwrap();
    s.apply_local_mutation(
        b,
        &modify_threads(&["t2"], &["Label_8"], &["INBOX"]),
        Timestamp(0),
    )
    .unwrap();
    // Label_8 means nothing in account a.
    s.apply_local_mutation(a, &modify_threads(&["t2"], &["Label_8"], &[]), Timestamp(0))
        .unwrap();

    assert!(summary(&s, a, "t1").local.muted);
    assert!(!summary(&s, a, "t2").local.muted);
    assert!(summary(&s, b, "t2").local.muted);
    let muted = reserved_query(AccountScope::All, ReservedLabel::Muted);
    assert_eq!(
        keys(&s.list_threads(&muted, &PageRequest::top(10)).unwrap()),
        [(b.0, "t2".to_owned()), (a.0, "t1".to_owned())]
    );
    assert_eq!(s.count_threads(&muted).unwrap(), 2);
    assert_eq!(
        keys(
            &s.list_threads(
                &reserved_query(AccountScope::One(a), ReservedLabel::Muted),
                &PageRequest::top(10)
            )
            .unwrap()
        ),
        [(a.0, "t1".to_owned())]
    );
    assert_eq!(
        s.count_threads(&reserved_query(AccountScope::One(c), ReservedLabel::Muted))
            .unwrap(),
        0
    );
    // Unmuting clears the mark and leaves the thread where it is.
    s.apply_local_mutation(a, &modify_threads(&["t1"], &[], &[MUTED]), Timestamp(0))
        .unwrap();
    let row = summary(&s, a, "t1");
    assert!(!row.local.muted && !row.in_inbox());
    assert_eq!(s.count_threads(&muted).unwrap(), 1);
    check_invariants(&s);
}

// ---------------------------------------------------------------------------
// Complete label sets, snippets, unsubscribe data
// ---------------------------------------------------------------------------

#[test]
fn complete_label_sets_replace_a_messages_labels_under_the_pending_overlay() {
    let s = store();
    let a = account(&s, "me@example.com");
    system_labels(&s, a);
    apply(
        &s,
        a,
        vec![
            message(a, "m1", "t1", "ada@x.org", "one", T0, &["INBOX", "UNREAD"]),
            message(a, "m2", "t1", "ada@x.org", "Re: one", T0 + 10, &["INBOX"]),
            message(a, "m3", "t2", "bob@x.org", "two", T0 + 20, &["INBOX"]),
        ],
    );
    let sets = |sets: Vec<(&str, Vec<&str>)>| RemoteBatch {
        label_sets: sets
            .into_iter()
            .map(|(id, labels)| {
                (
                    MessageId::new(id),
                    labels.into_iter().map(LabelId::new).collect(),
                )
            })
            .collect(),
        ..RemoteBatch::default()
    };
    let changes = s
        .apply_remote_batch(
            a,
            &sets(vec![
                ("m1", vec!["STARRED", "STARRED"]),
                ("m3", vec!["INBOX"]),
                ("ghost", vec!["INBOX"]),
            ]),
        )
        .unwrap();
    assert_eq!(
        changes.threads_changed,
        [ThreadId::new("t1")],
        "only what really changed"
    );
    let row = summary(&s, a, "t1");
    assert!(row.starred && !row.unread && row.in_inbox());
    assert_eq!(
        s.get_message(a, &MessageId::new("m1"))
            .unwrap()
            .unwrap()
            .label_ids,
        [LabelId::new("STARRED")],
        "exactly the set, without duplicates"
    );
    assert_eq!(counts(&s, a, "UNREAD"), (0, 0));
    // The same labels in another order are not a change.
    apply(
        &s,
        a,
        vec![message(
            a,
            "m4",
            "t3",
            "cy@x.org",
            "three",
            T0 + 30,
            &["INBOX", "UNREAD"],
        )],
    );
    assert!(
        s.apply_remote_batch(a, &sets(vec![("m4", vec!["UNREAD", "INBOX"])]))
            .unwrap()
            .is_empty()
    );

    // A pending archive wins over a label set that still says Inbox.
    s.apply_local_mutation(a, &modify_threads(&["t2"], &[], &["INBOX"]), Timestamp(0))
        .unwrap();
    s.apply_remote_batch(a, &sets(vec![("m3", vec!["INBOX", "UNREAD"])]))
        .unwrap();
    let row = summary(&s, a, "t2");
    assert!(row.unread && !row.in_inbox());
    // A set that empties a message's labels keeps the thread in All Mail.
    s.apply_remote_batch(a, &sets(vec![("m1", vec![]), ("m2", vec![])]))
        .unwrap();
    assert_eq!(listed(&s, a, "INBOX"), ["t3"]);
    assert!(listed(&s, a, "ROMAIL_ALL").contains(&"t1".to_owned()));
    check_invariants(&s);
}

#[test]
fn snippets_are_stored_without_the_quoted_reply_header() {
    let s = store();
    let a = account(&s, "me@example.com");
    system_labels(&s, a);
    let mut original = message(a, "m1", "t1", "ada@x.org", "Plans", T0, &["INBOX"]);
    original.message.snippet = "Shall we meet on Friday?".into();
    let mut reply = message(
        a,
        "m2",
        "t1",
        "me@example.com",
        "Re: Plans",
        T0 + 10,
        &["SENT"],
    );
    reply.message.snippet =
        "Friday works for me. On Mon, 3 Jun 2024 at 09:12, Ada Lovelace <ada@x.org> wrote: Shall we meet".into();
    let mut top_quoted = message(
        a,
        "m3",
        "t2",
        "bob@x.org",
        "Re: Budget",
        T0 + 20,
        &["INBOX"],
    );
    top_quoted.message.snippet =
        "On Tue, 4 Jun 2024 at 10:00, Me Myself <me@example.com> wrote: > numbers attached".into();
    apply(&s, a, vec![original, reply, top_quoted]);

    // Every reader of the store sees the cleaned text: message, thread
    // summary, thread detail and search results.
    let stored = s.get_message(a, &MessageId::new("m2")).unwrap().unwrap();
    assert_eq!(stored.snippet, "Friday works for me.");
    assert_eq!(summary(&s, a, "t1").snippet, "Friday works for me.");
    assert_eq!(summary(&s, a, "t2").snippet, "numbers attached");
    let detail = s.get_thread(&ThreadKey::new(a, "t1")).unwrap().unwrap();
    assert_eq!(detail.messages[1].message.snippet, "Friday works for me.");
    assert_eq!(
        detail.messages[0].message.snippet,
        "Shall we meet on Friday?"
    );
    let page = s
        .list_threads(
            &search_query(AccountScope::All, "friday works"),
            &PageRequest::top(5),
        )
        .unwrap();
    assert_eq!(page.threads[0].snippet, "Friday works for me.");
    // The header's words are not what the reply is about.
    assert!(found(&s, "lovelace").is_empty());
    assert_eq!(found(&s, "numbers"), ["t2"]);
    // Re-delivering the same raw snippet is not a change.
    let mut again = message(
        a,
        "m2",
        "t1",
        "me@example.com",
        "Re: Plans",
        T0 + 10,
        &["SENT"],
    );
    again.message.snippet =
        "Friday works for me. On Mon, 3 Jun 2024 at 09:12, Ada Lovelace <ada@x.org> wrote: Shall we meet".into();
    assert!(apply(&s, a, vec![again]).is_empty());
    check_invariants(&s);
}

#[test]
fn unsubscribe_data_is_stored_with_the_message() {
    let s = store();
    let a = account(&s, "me@example.com");
    system_labels(&s, a);
    let info = UnsubscribeInfo::parse(
        "<https://lists.example.com/u?id=1>, <mailto:leave@lists.example.com?subject=unsubscribe>",
        Some("List-Unsubscribe=One-Click"),
    )
    .unwrap();
    assert!(info.one_click);
    let mut news = message(
        a,
        "m1",
        "t1",
        "news@lists.example.com",
        "Weekly",
        T0,
        &["INBOX"],
    );
    news.message.unsubscribe = Some(info.clone());
    let plain = message(a, "m2", "t2", "ada@x.org", "Hi", T0 + 1, &["INBOX"]);
    apply(&s, a, vec![news.clone(), plain]);

    assert_eq!(
        s.get_message(a, &MessageId::new("m1"))
            .unwrap()
            .unwrap()
            .unsubscribe,
        Some(info.clone())
    );
    assert_eq!(
        s.get_message(a, &MessageId::new("m2"))
            .unwrap()
            .unwrap()
            .unsubscribe,
        None
    );
    let detail = s.get_thread(&ThreadKey::new(a, "t1")).unwrap().unwrap();
    assert_eq!(detail.messages[0].message.unsubscribe, Some(info));
    // Unchanged data is not a change; losing the header is.
    assert!(apply(&s, a, vec![news.clone()]).is_empty());
    news.message.unsubscribe = None;
    assert_eq!(
        apply(&s, a, vec![news]).threads_changed,
        [ThreadId::new("t1")]
    );
    assert_eq!(
        s.get_message(a, &MessageId::new("m1"))
            .unwrap()
            .unwrap()
            .unsubscribe,
        None
    );
}

// ---------------------------------------------------------------------------
// Filters, vacation responder, blocked senders
// ---------------------------------------------------------------------------

fn skip_inbox(from: &str) -> FilterSpec {
    FilterSpec {
        criteria: FilterCriteria {
            from: Some(from.to_owned()),
            ..FilterCriteria::default()
        },
        action: FilterAction {
            add_label_ids: vec![LabelId::new("Label_1")],
            remove_label_ids: vec![LabelId::new("INBOX")],
            forward: None,
        },
    }
}

fn remote_filter(id: &str, spec: FilterSpec) -> RemoteFilter {
    RemoteFilter {
        id: FilterId::new(id),
        spec,
    }
}

fn filter_ids(s: &SqliteStore, a: AccountId) -> Vec<String> {
    s.list_filters(a)
        .unwrap()
        .into_iter()
        .map(|f| f.id.0)
        .collect()
}

#[test]
fn filters_are_cached_edited_optimistically_and_rebound() {
    let s = store();
    let a = account(&s, "me@example.com");
    let b = account(&s, "other@example.com");
    assert!(s.list_filters(a).unwrap().is_empty());

    // The server's list.
    let server = vec![
        remote_filter("f2", skip_inbox("news@example.com")),
        remote_filter("f1", skip_inbox("shop@example.com")),
    ];
    assert!(s.replace_filters(a, &server).unwrap());
    assert!(
        !s.replace_filters(a, &server).unwrap(),
        "nothing changed the second time"
    );
    assert_eq!(filter_ids(&s, a), ["f1", "f2"], "stable order, by id");
    let cached = &s.list_filters(a).unwrap()[1];
    assert_eq!(
        (cached.account_id, &cached.spec),
        (a, &skip_inbox("news@example.com"))
    );
    assert!(s.list_filters(b).unwrap().is_empty(), "per account");

    // A queued creation appears at once under its local id.
    let local = FilterId::new("local:f-new");
    let block = FilterSpec::block_sender("Spammer@Example.com").unwrap();
    let create = s
        .apply_local_mutation(
            a,
            &Mutation::CreateFilter {
                filter_id: local.clone(),
                spec: block.clone(),
            },
            Timestamp(0),
        )
        .unwrap();
    assert!(create.changes.is_empty(), "filters are not mail");
    assert_eq!(filter_ids(&s, a), ["f1", "f2", "local:f-new"]);
    assert!(matches!(
        s.apply_local_mutation(
            a,
            &Mutation::CreateFilter {
                filter_id: local.clone(),
                spec: block.clone()
            },
            Timestamp(0)
        )
        .unwrap_err(),
        Error::Invalid(_)
    ));
    // The block rule points at it.
    let mut rule = BlockedSender::new(a, "Spammer@Example.com", Timestamp(T0)).unwrap();
    rule.filter_id = Some(local.clone());
    assert!(s.block_sender(&rule).unwrap());

    // A queued deletion disappears at once.
    let delete = s
        .apply_local_mutation(
            a,
            &Mutation::DeleteFilter {
                filter_id: FilterId::new("f1"),
            },
            Timestamp(0),
        )
        .unwrap();
    assert_eq!(filter_ids(&s, a), ["f2", "local:f-new"]);

    // A refresh that predates both edits changes neither; a filter removed
    // on the server goes, a new one arrives.
    let server = vec![
        remote_filter("f1", skip_inbox("shop@example.com")),
        remote_filter("f3", skip_inbox("forum@example.com")),
    ];
    assert!(s.replace_filters(a, &server).unwrap());
    assert_eq!(filter_ids(&s, a), ["f3", "local:f-new"]);

    // Gmail assigns the real id: row, block rule and outbox entry follow.
    let remote = FilterId::new("ANe1Bmj");
    s.rebind_filter(a, &local, &remote).unwrap();
    s.rebind_filter(a, &local, &remote).unwrap();
    assert_eq!(filter_ids(&s, a), ["ANe1Bmj", "f3"]);
    assert_eq!(s.list_filters(a).unwrap()[0].spec, block);
    let rules = s.list_blocked_senders(AccountScope::One(a)).unwrap();
    assert_eq!(rules[0].filter_id, Some(remote.clone()));
    assert!(rules[0].on_server());
    let entry = s.get_mutation(create.mutation_id).unwrap().unwrap();
    assert_eq!(entry.mutation.filter_id(), Some(&remote));

    // Once the deletion reached the server, a refresh without f1 is quiet;
    // one that drops the block's filter keeps the rule but not the link.
    s.complete_mutation(delete.mutation_id).unwrap();
    s.complete_mutation(create.mutation_id).unwrap();
    assert!(
        s.replace_filters(a, &[remote_filter("f3", skip_inbox("forum@example.com"))])
            .unwrap()
    );
    assert_eq!(filter_ids(&s, a), ["f3"]);
    let rules = s.list_blocked_senders(AccountScope::All).unwrap();
    assert_eq!((rules.len(), rules[0].filter_id.clone()), (1, None));
    assert!(s.is_sender_blocked(a, "spammer@example.com").unwrap());

    // Unknown accounts are reported; deleting an account takes its filters.
    assert!(matches!(
        s.apply_local_mutation(
            AccountId(404),
            &Mutation::CreateFilter {
                filter_id: FilterId::new("local:x"),
                spec: block
            },
            Timestamp(0)
        )
        .unwrap_err(),
        Error::NotFound(_)
    ));
    s.delete_account(a).unwrap();
    assert!(s.list_filters(a).unwrap().is_empty());
    assert!(
        s.list_blocked_senders(AccountScope::All)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn rebinding_a_filter_onto_a_row_the_refresh_already_stored_keeps_one() {
    let s = store();
    let a = account(&s, "me@example.com");
    let local = FilterId::new("local:f");
    let spec = skip_inbox("news@example.com");
    s.apply_local_mutation(
        a,
        &Mutation::CreateFilter {
            filter_id: local.clone(),
            spec: spec.clone(),
        },
        Timestamp(0),
    )
    .unwrap();
    // The refresh saw the new filter before the worker recorded its id.
    s.replace_filters(a, &[remote_filter("f9", spec.clone())])
        .unwrap();
    assert_eq!(filter_ids(&s, a), ["f9", "local:f"]);
    s.rebind_filter(a, &local, &FilterId::new("f9")).unwrap();
    assert_eq!(filter_ids(&s, a), ["f9"]);
    // Deleting a filter that only ever existed locally just removes the row.
    s.apply_local_mutation(
        a,
        &Mutation::DeleteFilter {
            filter_id: FilterId::new("f9"),
        },
        Timestamp(0),
    )
    .unwrap();
    assert!(s.list_filters(a).unwrap().is_empty());
}

#[test]
fn vacation_settings_are_cached_and_a_pending_edit_wins_over_a_refresh() {
    let s = store();
    let a = account(&s, "me@example.com");
    assert_eq!(s.vacation(a).unwrap(), None, "unknown until first fetched");
    let off = VacationSettings::default();
    s.put_vacation(a, &off).unwrap();
    assert_eq!(s.vacation(a).unwrap(), Some(off.clone()));

    let away = VacationSettings {
        enabled: true,
        subject: "Away".into(),
        body: "Back on Monday.\nAda".into(),
        contacts_only: true,
        domain_only: false,
        start: Some(Timestamp(T0)),
        end: Some(Timestamp(T0 + 7 * DAY)),
    };
    let first = s
        .apply_local_mutation(
            a,
            &Mutation::UpdateVacation {
                settings: away.clone(),
            },
            Timestamp(0),
        )
        .unwrap();
    assert!(first.changes.is_empty());
    assert_eq!(s.vacation(a).unwrap(), Some(away.clone()));
    let mut longer = away.clone();
    longer.end = Some(Timestamp(T0 + 14 * DAY));
    let second = s
        .apply_local_mutation(
            a,
            &Mutation::UpdateVacation {
                settings: longer.clone(),
            },
            Timestamp(0),
        )
        .unwrap();

    // The server still says "off": the newest queued edit stands.
    s.put_vacation(a, &off).unwrap();
    assert_eq!(s.vacation(a).unwrap(), Some(longer.clone()));
    // A failed edit no longer shadows the server.
    s.complete_mutation(first.mutation_id).unwrap();
    s.fail_mutation(second.mutation_id, "403").unwrap();
    s.put_vacation(a, &off).unwrap();
    assert_eq!(s.vacation(a).unwrap(), Some(off));

    assert!(matches!(
        s.put_vacation(AccountId(404), &away).unwrap_err(),
        Error::NotFound(_)
    ));
    s.delete_account(a).unwrap();
    assert_eq!(s.vacation(a).unwrap(), None);
}

#[test]
fn blocked_senders_are_exact_case_insensitive_and_per_account() {
    let s = store();
    let a = account(&s, "a@example.com");
    let b = account(&s, "b@example.com");
    let rule = BlockedSender::new(a, "Noisy <Noisy@Example.COM>", Timestamp(T0)).unwrap();
    assert_eq!(rule.email, "noisy@example.com");
    assert!(s.block_sender(&rule).unwrap(), "new");
    assert!(s.is_sender_blocked(a, "noisy@example.com").unwrap());
    assert!(s.is_sender_blocked(a, " NOISY@example.com ").unwrap());
    assert!(!s.is_sender_blocked(a, "noisy@example.com.au").unwrap());
    assert!(!s.is_sender_blocked(a, "other-noisy@example.com").unwrap());
    assert!(!s.is_sender_blocked(b, "noisy@example.com").unwrap());

    // Blocking again keeps the date and only updates the filter link.
    let mut again = BlockedSender::new(a, "NOISY@example.com", Timestamp(T0 + 99)).unwrap();
    again.filter_id = Some(FilterId::new("local:f1"));
    assert!(!s.block_sender(&again).unwrap(), "already there");
    s.block_sender(&BlockedSender::new(b, "zed@example.com", Timestamp(T0 + 1)).unwrap())
        .unwrap();
    s.block_sender(&BlockedSender::new(b, "abe@example.com", Timestamp(T0 + 2)).unwrap())
        .unwrap();
    let all = s.list_blocked_senders(AccountScope::All).unwrap();
    assert_eq!(
        all.iter()
            .map(|r| (r.account_id, r.email.as_str()))
            .collect::<Vec<_>>(),
        [
            (b, "abe@example.com"),
            (a, "noisy@example.com"),
            (b, "zed@example.com")
        ],
        "by address"
    );
    assert_eq!(all[1].created_at, Timestamp(T0));
    assert_eq!(all[1].filter_id, Some(FilterId::new("local:f1")));
    assert!(!all[1].on_server(), "its filter is still queued");
    assert_eq!(
        s.list_blocked_senders(AccountScope::One(a)).unwrap().len(),
        1
    );

    // Deleting the filter (locally) detaches it; the rule stays.
    s.apply_local_mutation(
        a,
        &Mutation::DeleteFilter {
            filter_id: FilterId::new("local:f1"),
        },
        Timestamp(0),
    )
    .unwrap();
    assert_eq!(
        s.list_blocked_senders(AccountScope::One(a)).unwrap()[0].filter_id,
        None
    );

    // Unblocking hands back the row (the service deletes its filter).
    let removed = s.unblock_sender(a, "Noisy@Example.com").unwrap().unwrap();
    assert_eq!(
        (removed.account_id, removed.email.as_str()),
        (a, "noisy@example.com")
    );
    assert!(!s.is_sender_blocked(a, "noisy@example.com").unwrap());
    assert_eq!(s.unblock_sender(a, "noisy@example.com").unwrap(), None);
    assert!(matches!(
        s.block_sender(&BlockedSender::new(AccountId(404), "x@example.com", Timestamp(0)).unwrap())
            .unwrap_err(),
        Error::NotFound(_)
    ));
}

// ---------------------------------------------------------------------------
// Contacts view
// ---------------------------------------------------------------------------

fn sent(
    account: AccountId,
    id: &str,
    thread: &str,
    to: &[&str],
    cc: &[&str],
    date: i64,
) -> RemoteMessage {
    let mut m = message(
        account,
        id,
        thread,
        "Me Myself <me@example.com>",
        "Hello",
        date,
        &["SENT"],
    );
    m.message.to = to.iter().map(|a| Address::parse(a).unwrap()).collect();
    m.message.cc = cc.iter().map(|a| Address::parse(a).unwrap()).collect();
    m
}

fn contact_rows(s: &SqliteStore, query: &ContactQuery) -> Vec<(String, u32, u32)> {
    s.list_contacts(query)
        .unwrap()
        .into_iter()
        .map(|c| (c.email, c.sent_count, c.received_count))
        .collect()
}

#[test]
fn contacts_are_aggregated_across_accounts_ranked_filtered_and_paged() {
    let s = store();
    let a = account(&s, "me@example.com");
    let b = account(&s, "me@work.example");
    let now = Timestamp::now().0;
    let recent = now - DAY;
    let old = now - 800 * DAY;
    apply(
        &s,
        a,
        vec![
            // Ada: written to twice, heard from once.
            sent(
                a,
                "s1",
                "t1",
                &["Ada Lovelace <ada@x.org>"],
                &["Bob <bob@x.org>"],
                recent,
            ),
            sent(a, "s2", "t2", &["ADA@x.org"], &[], recent + 5),
            message(
                a,
                "r1",
                "t1",
                "Ada L. <ada@x.org>",
                "Re: Hello",
                recent + 10,
                &["INBOX"],
            ),
            // A bulk sender: many messages, never written to.
            message(
                a,
                "n1",
                "t3",
                "Shop News <no-reply@shop.example>",
                "Sale",
                recent,
                &["INBOX"],
            ),
            message(
                a,
                "n2",
                "t4",
                "Shop News <no-reply@shop.example>",
                "Sale 2",
                recent + 1,
                &["INBOX"],
            ),
            message(
                a,
                "n3",
                "t5",
                "Shop News <no-reply@shop.example>",
                "Sale 3",
                recent + 2,
                &["INBOX"],
            ),
            // Heard from long ago.
            message(
                a,
                "o1",
                "t6",
                "Émile Zola <emile@x.org>",
                "J'accuse",
                old,
                &["INBOX"],
            ),
            message(
                a,
                "o2",
                "t6",
                "Émile Zola <emile@x.org>",
                "Re: J'accuse",
                old + 1,
                &["INBOX"],
            ),
            // Drafts count for nobody.
            {
                let mut d = message(a, "d1", "t7", "me@example.com", "draft", recent, &["DRAFT"]);
                d.message.to = vec![Address::bare("nobody@x.org")];
                d
            },
        ],
    );
    apply(
        &s,
        b,
        vec![
            message(
                b,
                "w1",
                "t1",
                "Ada (work) <ada@x.org>",
                "Review",
                recent + 20,
                &["INBOX"],
            ),
            message(
                b,
                "w2",
                "t2",
                "Cy <cy@work.example>",
                "Lunch",
                recent,
                &["INBOX"],
            ),
        ],
    );

    // Unified, by frequency: Ada (2 sent + 2 received, both accounts) first,
    // Bob (1 sent) above people who only wrote; someone heard from once
    // yesterday ties with someone heard from twice years ago, and the
    // newer contact wins the tie; the bulk sender is hidden.
    let top = ContactQuery::top(AccountScope::All, 50);
    assert_eq!(
        contact_rows(&s, &top),
        [
            ("ada@x.org".to_owned(), 2, 2),
            ("bob@x.org".to_owned(), 1, 0),
            ("cy@work.example".to_owned(), 0, 1),
            ("emile@x.org".to_owned(), 0, 2),
        ]
    );
    let ada = &s.list_contacts(&top).unwrap()[0];
    assert_eq!(ada.accounts, [a, b]);
    assert_eq!(
        ada.name.as_deref(),
        Some("Ada (work)"),
        "the most recent name"
    );
    assert_eq!(ada.last_seen, Timestamp(recent + 20));
    assert_eq!(s.list_contacts(&top).unwrap(), {
        let mut expected = s.list_contacts(&top).unwrap();
        rumomail_core::contacts::sort_contacts(
            &mut expected,
            ContactOrder::Frequency,
            Timestamp::now(),
        );
        expected
    });

    // One account only.
    let mut one = ContactQuery::top(AccountScope::One(b), 50);
    assert_eq!(
        contact_rows(&s, &one),
        [
            ("ada@x.org".to_owned(), 0, 1),
            ("cy@work.example".to_owned(), 0, 1)
        ]
    );
    assert_eq!(s.list_contacts(&one).unwrap()[0].accounts, [b]);
    one.scope = AccountScope::One(a);
    assert_eq!(
        s.list_contacts(&one).unwrap()[0].name.as_deref(),
        Some("Ada L.")
    );

    // Automated senders on request; other orders; word-prefix filter.
    let mut q = ContactQuery::top(AccountScope::All, 50);
    q.include_automated = true;
    assert!(contact_rows(&s, &q).contains(&("no-reply@shop.example".to_owned(), 0, 3)));
    q.order = ContactOrder::Name;
    assert_eq!(
        s.list_contacts(&q)
            .unwrap()
            .iter()
            .map(|c| c.display().to_owned())
            .collect::<Vec<_>>(),
        ["Ada (work)", "Bob", "Cy", "Shop News", "Émile Zola"]
    );
    q.order = ContactOrder::Recent;
    assert_eq!(s.list_contacts(&q).unwrap()[0].email, "ada@x.org");
    assert_eq!(
        s.list_contacts(&q).unwrap().last().unwrap().email,
        "emile@x.org"
    );
    let filtered = |text: &str| {
        let mut q = ContactQuery::top(AccountScope::All, 50);
        q.include_automated = true;
        q.filter = text.to_owned();
        s.list_contacts(&q)
            .unwrap()
            .into_iter()
            .map(|c| c.email)
            .collect::<Vec<_>>()
    };
    assert_eq!(filtered("ada"), ["ada@x.org"]);
    assert!(
        filtered("l").is_empty(),
        "the filter matches the name the row shows"
    );
    assert_eq!(filtered("ZOL"), ["emile@x.org"]);
    assert_eq!(filtered("ém"), ["emile@x.org"]);
    assert_eq!(filtered("shop"), ["no-reply@shop.example"]);
    assert_eq!(filtered("x.org").len(), 3);
    assert!(
        filtered("da").is_empty(),
        "prefix of a word, not any substring"
    );
    assert!(filtered("%").is_empty() && filtered("..").is_empty());

    // Paging; the limit is clamped to 1..=500.
    let mut page = ContactQuery::top(AccountScope::All, 2);
    assert_eq!(s.list_contacts(&page).unwrap().len(), 2);
    page.offset = 2;
    assert_eq!(
        contact_rows(&s, &page),
        [
            ("cy@work.example".to_owned(), 0, 1),
            ("emile@x.org".to_owned(), 0, 2)
        ]
    );
    page.offset = 99;
    assert!(s.list_contacts(&page).unwrap().is_empty());
    page.offset = 0;
    page.limit = 0;
    assert_eq!(s.list_contacts(&page).unwrap().len(), 1);

    // One contact by address.
    let ada = s
        .get_contact(AccountScope::All, " Ada@X.org ")
        .unwrap()
        .unwrap();
    assert_eq!((ada.sent_count, ada.received_count), (2, 2));
    assert_eq!(
        s.get_contact(AccountScope::One(b), "ada@x.org")
            .unwrap()
            .unwrap()
            .sent_count,
        0
    );
    assert_eq!(
        s.get_contact(AccountScope::One(b), "bob@x.org").unwrap(),
        None
    );
    assert_eq!(
        s.get_contact(AccountScope::All, "nobody@x.org").unwrap(),
        None
    );
    check_invariants(&s);
}

#[test]
fn contact_counts_follow_the_cache_and_never_count_a_message_twice() {
    let s = store();
    let a = account(&s, "me@example.com");
    system_labels(&s, a);
    let batch = || {
        vec![
            sent(a, "s1", "t1", &["ada@x.org"], &["bob@x.org"], T0),
            message(a, "r1", "t1", "ada@x.org", "Re", T0 + 1, &["INBOX"]),
            message(a, "r2", "t2", "ada@x.org", "Again", T0 + 2, &["INBOX"]),
        ]
    };
    let all = {
        let mut q = ContactQuery::top(AccountScope::All, 50);
        q.include_automated = true;
        q
    };
    apply(&s, a, batch());
    apply(&s, a, batch());
    assert_eq!(
        contact_rows(&s, &all),
        [
            ("ada@x.org".to_owned(), 1, 2),
            ("bob@x.org".to_owned(), 1, 0)
        ]
    );

    // A message leaving the cache takes its contribution along.
    s.apply_remote_batch(
        a,
        &RemoteBatch {
            deleted_messages: vec![MessageId::new("r2")],
            ..RemoteBatch::default()
        },
    )
    .unwrap();
    assert_eq!(contact_rows(&s, &all)[0], ("ada@x.org".to_owned(), 1, 1));
    // A thread replaced without one of its messages.
    s.apply_remote_batch(
        a,
        &RemoteBatch {
            threads: vec![RemoteThread {
                id: ThreadId::new("t1"),
                history_id: None,
                messages: vec![message(
                    a,
                    "r1",
                    "t1",
                    "ada@x.org",
                    "Re",
                    T0 + 1,
                    &["INBOX"],
                )],
            }],
            ..RemoteBatch::default()
        },
    )
    .unwrap();
    assert_eq!(
        contact_rows(&s, &all),
        [("ada@x.org".to_owned(), 0, 1)],
        "bob is gone with the sent mail"
    );
    check_invariants(&s);

    // A full resync rebuilds the table instead of doubling it.
    apply(&s, a, batch());
    s.clear_mailbox(a).unwrap();
    assert!(s.list_contacts(&all).unwrap().is_empty());
    apply(&s, a, batch());
    assert_eq!(
        contact_rows(&s, &all),
        [
            ("ada@x.org".to_owned(), 1, 2),
            ("bob@x.org".to_owned(), 1, 0)
        ]
    );
    // A sender correction, and a draft that turns into sent mail.
    apply(
        &s,
        a,
        vec![message(
            a,
            "r2",
            "t2",
            "Bob <bob@x.org>",
            "Again",
            T0 + 2,
            &["INBOX"],
        )],
    );
    assert_eq!(
        contact_rows(&s, &all),
        [
            ("ada@x.org".to_owned(), 1, 1),
            ("bob@x.org".to_owned(), 1, 1)
        ]
    );
    let mut draft = message(a, "d1", "t3", "me@example.com", "wip", T0 + 3, &["DRAFT"]);
    draft.message.to = vec![Address::bare("cy@x.org")];
    apply(&s, a, vec![draft]);
    assert_eq!(s.get_contact(AccountScope::All, "cy@x.org").unwrap(), None);
    s.apply_remote_batch(
        a,
        &RemoteBatch {
            label_sets: vec![(MessageId::new("d1"), vec![LabelId::new("SENT")])],
            ..RemoteBatch::default()
        },
    )
    .unwrap();
    assert_eq!(
        s.get_contact(AccountScope::All, "cy@x.org")
            .unwrap()
            .unwrap()
            .sent_count,
        1
    );
    check_invariants(&s);
}

#[test]
fn a_contacts_conversations_are_an_ordinary_thread_list() {
    let s = store();
    let a = account(&s, "me@example.com");
    let b = account(&s, "me@work.example");
    system_labels(&s, a);
    system_labels(&s, b);
    apply(
        &s,
        a,
        vec![
            message(
                a,
                "m1",
                "t1",
                "Ada <ada@example.com>",
                "from her",
                T0,
                &["INBOX"],
            ),
            sent(a, "m2", "t2", &["Ada <ADA@example.com>"], &[], T0 + 10),
            sent(a, "m3", "t3", &["bob@x.org"], &["ada@example.com"], T0 + 20),
            // Look-alikes that share every word of the address.
            message(
                a,
                "m4",
                "t4",
                "ada@example.com.au",
                "other domain",
                T0 + 30,
                &["INBOX"],
            ),
            message(
                a,
                "m5",
                "t5",
                "x.ada@example.com",
                "other mailbox",
                T0 + 40,
                &["INBOX"],
            ),
            sent(a, "m6", "t6", &["not-ada@example.com"], &[], T0 + 50),
            // Mentioned in the text only.
            message(
                a,
                "m7",
                "t7",
                "cy@x.org",
                "ask ada@example.com",
                T0 + 60,
                &["INBOX"],
            ),
            // Thrown away.
            message(
                a,
                "m8",
                "t8",
                "ada@example.com",
                "trashed",
                T0 + 70,
                &["TRASH"],
            ),
            message(a, "m9", "t9", "ada@example.com", "spam", T0 + 80, &["SPAM"]),
        ],
    );
    let mut bcc = sent(b, "w1", "t1", &["boss@work.example"], &[], T0 + 90);
    bcc.message.bcc = vec![Address::bare("ada@example.com")];
    apply(&s, b, vec![bcc]);

    let contact = s
        .get_contact(AccountScope::All, "ada@example.com")
        .unwrap()
        .unwrap();
    let query = contact.thread_query(AccountScope::All);
    let page = s.list_threads(&query, &PageRequest::top(50)).unwrap();
    assert_eq!(
        keys(&page),
        [
            (b.0, "t1".to_owned()),
            (a.0, "t3".to_owned()),
            (a.0, "t2".to_owned()),
            (a.0, "t1".to_owned())
        ]
    );
    assert_eq!(s.count_threads(&query).unwrap(), 4);
    // Scoped, paged with a cursor, and case-insensitive.
    let scoped = ThreadQuery::new(
        AccountScope::One(a),
        MailboxView::Contact("Ada@Example.com".into()),
    );
    let first = s.list_threads(&scoped, &PageRequest::top(2)).unwrap();
    assert_eq!(ids(&first), ["t3", "t2"]);
    let rest = s
        .list_threads(&scoped, &PageRequest::after(first.next.unwrap(), 2))
        .unwrap();
    assert_eq!((ids(&rest), rest.next), (vec!["t1".to_owned()], None));
    // Unknown or empty addresses list nothing.
    for email in ["nobody@example.com", "", "@", "ada"] {
        let q = ThreadQuery::new(AccountScope::All, MailboxView::Contact(email.into()));
        assert!(
            s.list_threads(&q, &PageRequest::top(5))
                .unwrap()
                .threads
                .is_empty(),
            "{email:?}"
        );
        assert_eq!(s.count_threads(&q).unwrap(), 0);
    }
}

// ---------------------------------------------------------------------------
// Scheduled sends and the outbox listing
// ---------------------------------------------------------------------------

#[test]
fn scheduled_sends_wait_in_the_outbox_across_restarts() {
    let (dir, s) = file_store();
    let a = account(&s, "me@example.com");
    let mut draft = Draft::new(DraftId::new("local:d1"), a);
    draft.subject = "Quarterly numbers".into();
    draft.to = vec![Address::bare("ada@x.org")];
    s.save_draft(&draft).unwrap();
    let send_at = Timestamp(T0 + 3 * DAY);
    let queued = s
        .apply_local_mutation(
            a,
            &Mutation::SendScheduled {
                draft_id: draft.id.clone(),
                send_at,
            },
            send_at,
        )
        .unwrap();
    assert!(
        queued.changes.is_empty(),
        "no local effect: the draft stays a draft"
    );
    assert!(s.get_draft(a, &draft.id).unwrap().is_some());

    // Held until its time, whatever else is due.
    let other = s
        .apply_local_mutation(
            a,
            &modify_threads(&["t1"], &["STARRED"], &[]),
            Timestamp(T0),
        )
        .unwrap();
    let due = |at: i64| -> Vec<i64> {
        s.due_mutations(a, Timestamp(at), 10)
            .unwrap()
            .iter()
            .map(|m| m.id.0)
            .collect()
    };
    assert_eq!(due(T0 + DAY), [other.mutation_id.0]);
    assert_eq!(due(send_at.0 - 1), [other.mutation_id.0]);
    assert_eq!(due(send_at.0), [queued.mutation_id.0, other.mutation_id.0]);

    // The Outbox view's data: found by id, classified, with its time.
    let entry = s.get_mutation(queued.mutation_id).unwrap().unwrap();
    assert_eq!(entry.mutation.sends_at(), Some(send_at));
    assert_eq!(entry.next_attempt_at, send_at);
    assert!(entry.shows_in_outbox() && !entry.is_failed());
    assert_eq!(entry.mutation.draft_id(), Some(&draft.id));
    assert_eq!(s.get_mutation(MutationId(9_999)).unwrap(), None);

    // Gmail assigned the draft an id in the meantime (it was saved).
    let remote = DraftId::new("r-123");
    s.rebind_draft(a, &draft.id, &remote).unwrap();
    assert_eq!(
        s.get_mutation(queued.mutation_id)
            .unwrap()
            .unwrap()
            .mutation,
        Mutation::SendScheduled {
            draft_id: remote.clone(),
            send_at
        }
    );

    // Quit and start again: still scheduled, still not due.
    drop(s);
    let s = SqliteStore::open(dir.path().join("romail.db")).unwrap();
    let scheduled: Vec<_> = s
        .list_mutations(AccountScope::All)
        .unwrap()
        .into_iter()
        .filter(|m| matches!(m.mutation, Mutation::SendScheduled { .. }))
        .collect();
    assert_eq!(scheduled.len(), 1);
    assert_eq!(scheduled[0].id, queued.mutation_id);
    assert!(
        s.due_mutations(a, Timestamp(send_at.0 - 1), 10)
            .unwrap()
            .iter()
            .all(|m| m.id != queued.mutation_id)
    );

    // Rescheduling is cancel + queue again; cancelling leaves the draft.
    assert!(s.cancel_mutation(queued.mutation_id).unwrap());
    assert!(!s.cancel_mutation(queued.mutation_id).unwrap());
    assert!(s.get_draft(a, &remote).unwrap().is_some());
    assert_eq!(s.get_mutation(queued.mutation_id).unwrap(), None);
}

#[test]
fn the_outbox_listing_carries_what_the_outbox_view_shows() {
    let s = store();
    let a = account(&s, "a@example.com");
    let b = account(&s, "b@example.com");
    system_labels(&s, a);
    apply(
        &s,
        a,
        vec![message(a, "m1", "t1", "ada@x.org", "one", T0, &["INBOX"])],
    );
    let healthy = s
        .apply_local_mutation(
            a,
            &modify_threads(&["t1"], &["STARRED"], &[]),
            Timestamp(T0),
        )
        .unwrap();
    let retried = s
        .apply_local_mutation(a, &modify_threads(&["t1"], &[], &["INBOX"]), Timestamp(T0))
        .unwrap();
    let failed = s
        .apply_local_mutation(
            b,
            &Mutation::TrashThreads {
                thread_ids: vec![ThreadId::new("t9")],
            },
            Timestamp(T0),
        )
        .unwrap();
    s.retry_mutation(
        retried.mutation_id,
        "503 backend error",
        Timestamp(T0 + 60_000),
    )
    .unwrap();
    s.retry_mutation(retried.mutation_id, "timed out", Timestamp(T0 + 120_000))
        .unwrap();
    s.fail_mutation(failed.mutation_id, "404: thread not found")
        .unwrap();

    let all = s.list_mutations(AccountScope::All).unwrap();
    assert_eq!(
        all.iter().map(|m| m.id).collect::<Vec<_>>(),
        [healthy.mutation_id, retried.mutation_id, failed.mutation_id],
        "oldest first"
    );
    let shown: Vec<_> = all.iter().filter(|m| m.shows_in_outbox()).collect();
    assert_eq!(shown.len(), 2, "a healthy pending change is not listed");
    let entry = s.get_mutation(retried.mutation_id).unwrap().unwrap();
    assert_eq!(
        (
            entry.state,
            entry.attempts,
            entry.last_error.as_deref(),
            entry.next_attempt_at
        ),
        (
            MutationState::Pending,
            2,
            Some("timed out"),
            Timestamp(T0 + 120_000)
        )
    );
    assert_eq!(entry.mutation.title(), "Update 1 conversation");
    let entry = s.get_mutation(failed.mutation_id).unwrap().unwrap();
    assert_eq!(
        (
            entry.account_id,
            entry.state,
            entry.attempts,
            entry.last_error.as_deref()
        ),
        (b, MutationState::Failed, 1, Some("404: thread not found"))
    );
    // Per-thread failure badges, and per-account listing.
    assert_eq!(
        rumomail_core::mutation::failed_threads(&all),
        [(ThreadKey::new(b, "t9"), failed.mutation_id)]
    );
    assert_eq!(s.list_mutations(AccountScope::One(b)).unwrap().len(), 1);
    assert_eq!(s.stats().unwrap().pending_mutations, 2);
    // Retry from the view: due again at once, the error kept until it works.
    s.retry_mutation(retried.mutation_id, "timed out", Timestamp(T0))
        .unwrap();
    assert!(
        s.due_mutations(a, Timestamp(T0), 10)
            .unwrap()
            .iter()
            .any(|m| m.id == retried.mutation_id)
    );
    // Discard.
    assert!(s.cancel_mutation(failed.mutation_id).unwrap());
    assert!(
        rumomail_core::mutation::failed_threads(&s.list_mutations(AccountScope::All).unwrap())
            .is_empty()
    );
}

// ---------------------------------------------------------------------------
// How much mail to keep
// ---------------------------------------------------------------------------

#[test]
fn pruning_narrows_the_cache_to_the_policy_and_keeps_what_must_stay() {
    let s = store();
    let a = account(&s, "me@example.com");
    let other = account(&s, "other@example.com");
    labels_with_reserved(&s, a, SNOOZED, MUTED);
    system_labels(&s, other);
    let now = T0 + 400 * DAY;
    let month = 2_629_800_000i64;
    let old = now - 7 * month;
    let mut batch = Vec::new();
    // 300 old threads (two messages each) and 60 recent ones.
    for i in 0..300 {
        let t = format!("old{i:03}");
        batch.push(message(
            a,
            &format!("{t}-a"),
            &t,
            "ada@x.org",
            "old news",
            old - i * 1000,
            &["INBOX"],
        ));
        batch.push(message(
            a,
            &format!("{t}-b"),
            &t,
            "bob@x.org",
            "Re: old news",
            old - i * 1000 + 1,
            &[],
        ));
    }
    for i in 0..60 {
        let t = format!("new{i:02}");
        batch.push(message(
            a,
            &format!("{t}-a"),
            &t,
            "cy@x.org",
            "fresh",
            now - DAY - i * 1000,
            &["INBOX"],
        ));
    }
    // Old threads that must survive.
    batch.push(message(
        a,
        "k1",
        "keep-starred",
        "ada@x.org",
        "starred",
        old,
        &["STARRED"],
    ));
    batch.push(message(
        a,
        "k2",
        "keep-draft",
        "me@example.com",
        "draft",
        old,
        &["DRAFT"],
    ));
    batch.push(message(
        a,
        "k3",
        "keep-snoozed",
        "ada@x.org",
        "snoozed",
        old,
        &["INBOX"],
    ));
    batch.push(message(
        a,
        "k4",
        "keep-labelled-snoozed",
        "ada@x.org",
        "snoozed elsewhere",
        old,
        &[SNOOZED],
    ));
    batch.push(message(
        a,
        "k5",
        "keep-pending",
        "ada@x.org",
        "pending",
        old,
        &["INBOX"],
    ));
    batch.push(message(
        a,
        "k6",
        "keep-pending-message",
        "ada@x.org",
        "pending msg",
        old,
        &["INBOX"],
    ));
    batch.push(message(
        a,
        "k7",
        "keep-failed",
        "ada@x.org",
        "failed",
        old,
        &["INBOX"],
    ));
    // Old mail in Trash goes like any other.
    batch.push(message(
        a,
        "x1",
        "old-trash",
        "ada@x.org",
        "trash",
        old,
        &["TRASH"],
    ));
    apply(&s, a, batch);
    apply(
        &s,
        other,
        vec![message(
            other,
            "o1",
            "old-other",
            "ada@x.org",
            "other",
            old,
            &["INBOX"],
        )],
    );
    s.apply_local_mutation(a, &snooze(&["keep-snoozed"], now + DAY), Timestamp(0))
        .unwrap();
    s.apply_local_mutation(
        a,
        &modify_threads(&["keep-pending"], &[], &["INBOX"]),
        Timestamp(0),
    )
    .unwrap();
    s.apply_local_mutation(
        a,
        &Mutation::ModifyMessages {
            message_ids: vec![MessageId::new("k6")],
            delta: LabelDelta::new(&["STARRED"], &[]),
        },
        Timestamp(now + DAY),
    )
    .unwrap();
    // (k6 is starred locally by its pending entry, which alone would keep it.)
    let failing = s
        .apply_local_mutation(
            a,
            &modify_threads(&["keep-failed"], &["UNREAD"], &[]),
            Timestamp(0),
        )
        .unwrap();
    s.fail_mutation(failing.mutation_id, "boom").unwrap();
    let mut state = s.sync_state(a).unwrap();
    state.backfill = BackfillState {
        page_token: Some("page-9".into()),
        threads_synced: 368,
        oldest_synced: Some(Timestamp(old - 300_000)),
        complete: true,
        paused: true,
        estimated_total: 5000,
    };
    s.set_sync_state(a, &state).unwrap();
    let before = s.stats().unwrap();
    assert_eq!(before.threads, 369);

    // A policy that covers everything cached prunes nothing and leaves the
    // bookkeeping alone.
    assert!(
        s.prune_mailbox(a, BackfillPolicy::Everything, Timestamp(now))
            .unwrap()
            .is_empty()
    );
    assert!(
        s.prune_mailbox(a, BackfillPolicy::Months(12), Timestamp(now))
            .unwrap()
            .is_empty()
    );
    assert_eq!(s.sync_state(a).unwrap().backfill, state.backfill);

    // Six months: the 300 old threads and the old trash go (more than one
    // batch); the exempt ones and the other account stay.
    let changes = s
        .prune_mailbox(a, BackfillPolicy::Months(6), Timestamp(now))
        .unwrap();
    assert_eq!(changes.threads_removed.len(), 301);
    assert!(changes.threads_changed.is_empty());
    assert!(changes.labels_changed.contains(&LabelId::new("INBOX")));
    let left = listed(&s, a, "ROMAIL_ALL");
    assert_eq!(left.len(), 67);
    for kept in [
        "keep-starred",
        "keep-draft",
        "keep-snoozed",
        "keep-labelled-snoozed",
        "keep-pending",
        "keep-pending-message",
        "keep-failed",
    ] {
        assert!(left.contains(&kept.to_owned()), "{kept} must survive");
    }
    assert!(listed(&s, a, "TRASH").is_empty());
    assert_eq!(listed(&s, other, "INBOX"), ["old-other"]);
    assert_eq!(s.stats().unwrap().messages, 60 + 7 + 1);
    assert_eq!(
        summary(&s, a, "keep-snoozed").local.snoozed_until,
        Some(Timestamp(now + DAY))
    );
    assert!(
        found(&s, "old news").is_empty(),
        "pruned mail is out of the search index"
    );
    assert_eq!(
        s.get_contact(AccountScope::One(a), "bob@x.org").unwrap(),
        None,
        "and out of the contacts"
    );
    // The walk starts over from the top; how far it once reached is kept, so
    // the narrowed policy counts as satisfied.
    let backfill = s.sync_state(a).unwrap().backfill;
    assert_eq!(
        backfill,
        BackfillState {
            page_token: None,
            threads_synced: 67,
            oldest_synced: Some(Timestamp(old - 300_000)),
            complete: false,
            paused: true,
            estimated_total: 5000,
        }
    );
    assert!(BackfillPolicy::Months(6).satisfied_by(&backfill, Timestamp(now)));
    check_invariants(&s);
    // Nothing more to do the second time.
    assert!(
        s.prune_mailbox(a, BackfillPolicy::Months(6), Timestamp(now))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn pruning_to_a_conversation_cap_keeps_the_newest() {
    let s = store();
    let a = account(&s, "me@example.com");
    system_labels(&s, a);
    let batch: Vec<RemoteMessage> = (0..150)
        .map(|i| {
            message(
                a,
                &format!("m{i:03}"),
                &format!("t{i:03}"),
                "ada@x.org",
                "s",
                T0 + i * 1000,
                &["INBOX"],
            )
        })
        .collect();
    apply(&s, a, batch);
    // Fewer cached than the cap: nothing to do.
    assert!(
        s.prune_mailbox(a, BackfillPolicy::Conversations(200), Timestamp(T0))
            .unwrap()
            .is_empty()
    );
    // The cap is at least 100: the 50 oldest go.
    let changes = s
        .prune_mailbox(a, BackfillPolicy::Conversations(1), Timestamp(T0))
        .unwrap();
    assert_eq!(changes.threads_removed.len(), 50);
    let left = listed(&s, a, "INBOX");
    assert_eq!(
        (left.len(), left[0].as_str(), left[99].as_str()),
        (100, "t149", "t050")
    );
    assert_eq!(counts(&s, a, "INBOX"), (100, 0));
    let backfill = s.sync_state(a).unwrap().backfill;
    assert_eq!(backfill.threads_synced, 100);
    assert!(BackfillPolicy::Conversations(100).satisfied_by(&backfill, Timestamp(T0)));
    check_invariants(&s);

    // The account's own policy is an ordinary setting, removed with it.
    let key = backfill_policy_key(a);
    MailStore::set_setting(
        &s,
        &key,
        &serde_json::to_string(&BackfillPolicy::Months(3)).unwrap(),
    )
    .unwrap();
    let stored: BackfillPolicy =
        serde_json::from_str(&MailStore::get_setting(&s, &key).unwrap().unwrap()).unwrap();
    assert_eq!(stored, BackfillPolicy::Months(3));
    s.delete_account(a).unwrap();
    assert_eq!(MailStore::get_setting(&s, &key).unwrap(), None);
}

// ---------------------------------------------------------------------------
// Migration to v5
// ---------------------------------------------------------------------------

/// Turn a current database back into exactly what the v4 build wrote: no
/// round-3 tables or columns, the old full-text table without prefix
/// indexes, raw snippets.
fn downgrade_to_v4(path: &std::path::Path, raw_snippets: &[(&str, &str)]) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "DROP TABLE thread_local; DROP TABLE filters; DROP TABLE vacation;
         DROP TABLE blocked_senders;
         ALTER TABLE threads DROP COLUMN sort_date;
         ALTER TABLE threads DROP COLUMN snoozed_until;
         ALTER TABLE threads DROP COLUMN resurfaced_at;
         ALTER TABLE threads DROP COLUMN muted;
         ALTER TABLE messages DROP COLUMN unsubscribe;
         DROP TABLE messages_fts;
         CREATE VIRTUAL TABLE messages_fts USING fts5(
             subject, sender, recipients, cc, body, filenames,
             tokenize = 'unicode61 remove_diacritics 2',
             content = '',
             contentless_delete = 1
         );",
    )
    .unwrap();
    for (message, snippet) in raw_snippets {
        conn.execute(
            "UPDATE messages SET snippet = ?2 WHERE id = ?1",
            [message, snippet],
        )
        .unwrap();
        conn.execute(
            "UPDATE threads SET snippet = ?2
             WHERE id = (SELECT thread_id FROM messages WHERE id = ?1)",
            [message, snippet],
        )
        .unwrap();
    }
    conn.execute_batch(
        "INSERT INTO messages_fts (rowid, subject, sender, recipients, cc, body, filenames)
             SELECT rowid, subject, COALESCE(from_name, '') || ' ' || from_email, to_json, '',
                    snippet, ''
             FROM messages;
         PRAGMA user_version = 4;",
    )
    .unwrap();
}

#[test]
fn a_v4_database_is_upgraded_with_its_mail_search_index_and_snippets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("romail.db");
    let a;
    let inbox_before;
    {
        let s = SqliteStore::open(&path).unwrap();
        a = account(&s, "me@example.com");
        system_labels(&s, a);
        testkit::seed_mailbox(&s, a, &MailboxSpec::new(11, 400)).unwrap();
        let mut reply = message(
            a,
            "reply",
            "t-reply",
            "bob@x.org",
            "Re: Invoice",
            T0,
            &["INBOX"],
        );
        reply.body = Some(MessageBody {
            plain: Some("The quarterly figures are attached.".into()),
            html: None,
        });
        apply(&s, a, vec![reply]);
        s.apply_local_mutation(
            a,
            &modify_threads(&["t-reply"], &["STARRED"], &[]),
            Timestamp(0),
        )
        .unwrap();
        inbox_before = listed(&s, a, "INBOX");
    }
    let raw =
        "Sounds good. On Mon, 3 Jun 2024 at 09:12, Zebediah <zeb@x.org> wrote: Invoice attached";
    downgrade_to_v4(&path, &[("reply", raw)]);
    {
        // It really is the old shape.
        let conn = rusqlite::Connection::open(&path).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 4);
        assert!(conn.prepare("SELECT sort_date FROM threads").is_err());
        let hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'zebediah'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hits, 1);
    }

    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 14);
    // Mail, order, outbox and labels are untouched.
    assert_eq!(listed(&s, a, "INBOX"), inbox_before);
    assert_eq!(s.list_mutations(AccountScope::All).unwrap().len(), 1);
    assert!(summary(&s, a, "t-reply").starred);
    assert_eq!(summary(&s, a, "t-reply").local, Default::default());
    // Stored snippets lost the quoted header, in the message and its thread.
    assert_eq!(
        s.get_message(a, &MessageId::new("reply"))
            .unwrap()
            .unwrap()
            .snippet,
        "Sounds good."
    );
    assert_eq!(summary(&s, a, "t-reply").snippet, "Sounds good.");
    // The index was rebuilt from what is stored: bodies are searchable
    // again, the header's words are not, and short prefixes work.
    assert_eq!(found(&s, "quarterly figures"), ["t-reply"]);
    assert!(found(&s, "zebediah").is_empty());
    assert_eq!(found(&s, "from:bob in:inbox"), ["t-reply"]);
    let everything = s
        .count_threads(&label_query(AccountScope::All, "ROMAIL_ALL"))
        .unwrap();
    assert_eq!(
        s.count_threads(&search_query(AccountScope::All, "w"))
            .unwrap(),
        everything - 1
    );
    s.with_reader(|conn| {
        let prefix: String = conn
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE name = 'messages_fts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(prefix.contains("prefix = '1 2 3'"), "{prefix}");
        Ok(())
    })
    .unwrap();
    check_invariants(&s);
    // The new features work on the upgraded file.
    labels_with_reserved(&s, a, SNOOZED, MUTED);
    s.apply_local_mutation(a, &snooze(&["t-reply"], T0 + DAY), Timestamp(0))
        .unwrap();
    assert_eq!(s.list_snoozes(AccountScope::All).unwrap().len(), 1);
    s.put_vacation(a, &VacationSettings::default()).unwrap();
    s.block_sender(&BlockedSender::new(a, "x@x.org", Timestamp(T0)).unwrap())
        .unwrap();
    // The migration's writes were folded back into the database file: the
    // next start does not replay them.
    drop(s);
    let wal = dir.path().join("romail.db-wal");
    assert!(!wal.exists() || std::fs::metadata(&wal).unwrap().len() == 0);
    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(s.stats().unwrap().schema_version, SCHEMA_VERSION);
    assert_eq!(found(&s, "quarterly figures"), ["t-reply"]);
}

/// v6: a v5 cache keeps snippets whose length limit cut the quote header
/// before "wrote:", which v5 did not recognise. The upgrade cleans them in
/// the message and its thread, and the index no longer finds the header.
#[test]
fn a_v5_database_loses_quote_headers_cut_off_by_the_snippet_length() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("romail.db");
    let a;
    {
        let s = SqliteStore::open(&path).unwrap();
        a = account(&s, "me@example.com");
        system_labels(&s, a);
        let reply = message(
            a,
            "reply",
            "t-reply",
            "bob@x.org",
            "Re: Rollout",
            T0,
            &["INBOX"],
        );
        apply(&s, a, vec![reply]);
    }
    let cut = "Who owns the rollout plan? On Thu, 17 Dec 2026 at 10:02, Zebediah <zeb@x.or";
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("UPDATE messages SET snippet = ?1 WHERE id = 'reply'", [cut])
            .unwrap();
        conn.execute(
            "UPDATE threads SET snippet = ?1 WHERE id = 't-reply'",
            [cut],
        )
        .unwrap();
        conn.execute_batch("PRAGMA user_version = 5;").unwrap();
    }
    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(
        s.get_message(a, &MessageId::new("reply"))
            .unwrap()
            .unwrap()
            .snippet,
        "Who owns the rollout plan?"
    );
    assert_eq!(
        summary(&s, a, "t-reply").snippet,
        "Who owns the rollout plan?"
    );
    assert!(found(&s, "zebediah").is_empty());
    check_invariants(&s);
}

#[test]
fn a_failed_migration_leaves_the_database_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("romail.db");
    drop(SqliteStore::open(&path).unwrap());
    downgrade_to_v4(&path, &[]);
    {
        // Something v5 wants to create is in the way.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE blocked_senders (x); INSERT INTO settings VALUES ('k', 'v');",
        )
        .unwrap();
    }
    let err = SqliteStore::open(&path)
        .err()
        .expect("the migration must fail");
    assert!(
        matches!(err, Error::Storage(ref m) if m.contains("migration to v5")),
        "{err}"
    );
    let conn = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 4, "nothing was half-applied");
    assert!(conn.prepare("SELECT * FROM thread_local").is_err());
    assert!(
        conn.prepare("SELECT rowid FROM messages_fts").is_ok(),
        "the old index is still there"
    );
    // Once the obstacle is gone the upgrade goes through.
    conn.execute_batch("DROP TABLE blocked_senders").unwrap();
    drop(conn);
    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(
        MailStore::get_setting(&s, "k").unwrap().as_deref(),
        Some("v")
    );
}

// ---------------------------------------------------------------------------
// Startup
// ---------------------------------------------------------------------------

#[test]
fn a_clean_close_leaves_no_log_to_replay_and_a_warm_reader_is_ready() {
    let (dir, s) = file_store();
    let a = account(&s, "me@example.com");
    system_labels(&s, a);
    testkit::seed_mailbox(&s, a, &MailboxSpec::new(3, 300)).unwrap();
    // Reads open pooled read-only connections next to the writer.
    let inbox = listed(&s, a, "INBOX");
    assert!(!inbox.is_empty());
    let wal = dir.path().join("romail.db-wal");
    assert!(
        std::fs::metadata(&wal).unwrap().len() > 0,
        "the writes are in the log"
    );
    drop(s);
    assert!(
        !wal.exists() || std::fs::metadata(&wal).unwrap().len() == 0,
        "closing must fold the log into the database"
    );

    let s = SqliteStore::open(dir.path().join("romail.db")).unwrap();
    s.warm_reader().unwrap();
    s.warm_reader().unwrap();
    assert_eq!(listed(&s, a, "INBOX"), inbox);
    // Harmless on an in-memory store.
    store().warm_reader().unwrap();
}

// ---------------------------------------------------------------------------
// Search: cancellation and bounded short prefixes
// ---------------------------------------------------------------------------

#[test]
fn a_cancelled_token_stops_a_read_before_it_starts() {
    let s = store();
    let a = account(&s, "me@example.com");
    three_inbox_threads(&s, a);
    let query = search_query(AccountScope::All, "one");
    let live = CancelToken::new();
    assert_eq!(
        ids(&s
            .list_threads_cancellable(&query, &PageRequest::top(5), &live)
            .unwrap()),
        ["t1"]
    );
    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert!(matches!(
        s.list_threads_cancellable(&query, &PageRequest::top(5), &cancelled),
        Err(Error::Cancelled)
    ));
    // The same result as the plain call, for every kind of view.
    for query in [
        label_query(AccountScope::All, "INBOX"),
        search_query(AccountScope::One(a), "is:unread"),
        search_query(AccountScope::All, "t"),
    ] {
        assert_eq!(
            s.list_threads_cancellable(&query, &PageRequest::top(5), &live)
                .unwrap(),
            s.list_threads(&query, &PageRequest::top(5)).unwrap()
        );
    }
}

#[test]
fn a_running_statement_is_interrupted_and_the_connection_stays_usable() {
    for (_dir, s) in [file_store(), (tempfile::tempdir().unwrap(), store())] {
        let a = account(&s, "me@example.com");
        three_inbox_threads(&s, a);
        let s = Arc::new(s);
        let cancel = CancelToken::new();
        let cancelled_at = Arc::new(parking_lot::Mutex::new(None::<Instant>));
        let canceller = {
            let (cancel, cancelled_at) = (cancel.clone(), cancelled_at.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                *cancelled_at.lock() = Some(Instant::now());
                cancel.cancel();
            })
        };
        // A statement that never finishes on its own.
        let result = s.read_cancellable(&cancel, |conn| {
            let n: i64 = conn.query_row(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c)
                 SELECT COUNT(*) FROM c",
                [],
                |r| r.get(0),
            )?;
            Ok(n)
        });
        let returned = Instant::now();
        canceller.join().unwrap();
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        let latency = returned.duration_since(cancelled_at.lock().unwrap());
        // The check runs every thousand VM steps (microseconds apart); the
        // bound is generous only because test machines are busy.
        assert!(
            latency < Duration::from_millis(100),
            "stopped {latency:?} after the cancel"
        );

        // The connection went back to the pool without the handler: the
        // next reads on it work, including a long one that is not cancelled.
        assert_eq!(listed(&s, a, "INBOX"), ["t3", "t2", "t1"]);
        let fresh = CancelToken::new();
        let counted = s
            .read_cancellable(&fresh, |conn| {
                let n: i64 = conn.query_row(
                    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 200000)
                     SELECT COUNT(*) FROM c",
                    [],
                    |r| r.get(0),
                )?;
                Ok(n)
            })
            .unwrap();
        assert_eq!(counted, 200_000);
        // Writes are unaffected (in-memory stores share the one connection).
        apply(
            &s,
            a,
            vec![message(
                a,
                "m4",
                "t4",
                "dee@x.org",
                "four",
                T0 + 3000,
                &["INBOX"],
            )],
        );
        assert_eq!(listed(&s, a, "INBOX").len(), 4);
    }
}

#[test]
fn a_superseded_search_stops_promptly() {
    // A mailbox large enough that the slowest kind of search (most mail
    // matches the text, nothing matches the date) takes a while.
    let (_dir, s) = file_store();
    let a = account(&s, "me@example.com");
    system_labels(&s, a);
    testkit::seed_mailbox(&s, a, &MailboxSpec::new(5, 30_000)).unwrap();
    let s = Arc::new(s);
    let page = PageRequest::top(100);
    // Queries that have to look at the whole mailbox and find nothing; the
    // slowest on this machine is the one to interrupt.
    let timed = |text: &str| {
        let query = search_query(AccountScope::All, text);
        let started = Instant::now();
        let found = s
            .list_threads_cancellable(&query, &page, &CancelToken::new())
            .unwrap();
        assert!(found.threads.is_empty(), "{text:?} must match nothing");
        (started.elapsed(), query)
    };
    let (full, slow) = [
        "w before:1999/01/01",
        "person w before:1999/01/01",
        "person -w",
        "w -person -the -re before:1999/01/01",
    ]
    .into_iter()
    .map(timed)
    .max_by_key(|(elapsed, _)| *elapsed)
    .unwrap();
    assert!(
        full > Duration::from_millis(1),
        "the fixture must make the search slow: {full:?}"
    );

    // Search-as-you-type: the next keystroke supersedes the running query.
    let searches = Arc::new(Supersede::new());
    let mut stops = Vec::new();
    for _ in 0..20 {
        let first = searches.begin();
        let superseded_at = Arc::new(parking_lot::Mutex::new(None::<Instant>));
        let typist = {
            let (searches, superseded_at) = (searches.clone(), superseded_at.clone());
            let delay = full / 4;
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                *superseded_at.lock() = Some(Instant::now());
                searches.begin()
            })
        };
        let result = s.list_threads_cancellable(&slow, &page, &first.cancel);
        let returned = Instant::now();
        let second = typist.join().unwrap();
        assert!(!searches.is_current(&first));
        match result {
            Err(Error::Cancelled) => {
                stops.push(returned.duration_since(superseded_at.lock().unwrap()));
            }
            // The typist was scheduled late and the query got through.
            Ok(page) => assert!(page.threads.is_empty()),
            Err(other) => panic!("unexpected {other}"),
        }
        // The newer query runs on the same pooled connection and completes.
        let quick = search_query(AccountScope::All, "w");
        let page = s
            .list_threads_cancellable(&quick, &PageRequest::top(20), &second.cancel)
            .unwrap();
        assert_eq!(page.threads.len(), 20);
        assert!(searches.is_current(&second));
    }
    let interrupted = stops.len();
    assert!(
        interrupted >= 10,
        "only {interrupted} of 20 searches were interrupted mid-flight"
    );
    stops.sort();
    let (typical, worst) = (stops[interrupted / 2], stops[interrupted - 1]);
    eprintln!(
        "superseded search: uncancelled {full:?}, {interrupted}/20 interrupted, stopped after {typical:?}, at worst {worst:?}"
    );
    // Target: 5 ms. Measured here: well under a millisecond. The typical
    // stop, because on a loaded machine the system can leave any one of the
    // threads waiting for longer than the whole search takes.
    assert!(
        typical < Duration::from_millis(50) && typical < full / 2,
        "a superseded search kept running for {typical:?} (uncancelled: {full:?})"
    );
}

#[test]
fn short_prefixes_run_as_bounded_walks_and_agree_with_the_full_scan() {
    use crate::query::{Strategy, list_threads_with, page_sql};

    let (_dir, s) = file_store();
    let a = account(&s, "a@example.com");
    let b = account(&s, "b@example.com");
    for account in [a, b] {
        system_labels(&s, account);
    }
    testkit::seed_mailbox(&s, a, &MailboxSpec::new(21, 4_000)).unwrap();
    testkit::seed_mailbox(&s, b, &MailboxSpec::new(22, 2_000)).unwrap();

    let run =
        |query: &ThreadQuery, strategy: Strategy, size: u32, pages: usize| -> Vec<(i64, String)> {
            let mut seen = Vec::new();
            let mut request = PageRequest::top(size);
            for _ in 0..pages {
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
    let sql_for = |scope: AccountScope, text: &str| -> String {
        s.with_reader(|conn| {
            page_sql(conn, &search_query(scope, text), &PageRequest::top(100)).map_err(Error::from)
        })
        .unwrap()
        .unwrap()
        .0
    };
    const POINT: &str = "messages_fts.rowid = m.rowid";
    const SET: &str = "m.rowid IN (SELECT rowid FROM messages_fts";

    // What search-as-you-type sends first: one or two letters and very
    // common words, alone and combined with filters. Each matches a large
    // share of the mailbox.
    for (scope, text) in [
        (AccountScope::All, "w"),
        (AccountScope::All, "p"),
        (AccountScope::One(b), "pe"),
        (AccountScope::All, "the"),
        (AccountScope::All, "w p"),
        (AccountScope::All, "the m"),
        (AccountScope::All, "from:p"),
        (AccountScope::All, "subject:w re"),
        (AccountScope::All, "w in:inbox"),
        (AccountScope::One(a), "w is:unread"),
        (AccountScope::All, "w has:attachment"),
        (AccountScope::All, "w -is:unread in:inbox"),
        (AccountScope::All, "w after:2026/05/20"),
        (AccountScope::All, "th \"the\""),
    ] {
        let query = search_query(scope, text);
        let sql = sql_for(scope, text);
        assert!(
            sql.contains("FROM thread_labels") && sql.contains(POINT),
            "{text:?} must walk the list and probe per message: {sql}"
        );
        // Every execution returns the same threads in the same order, page
        // by page, to the end.
        let by_fts = run(&query, Strategy::FtsScan, 83, usize::MAX);
        assert!(!by_fts.is_empty(), "{text:?} matches something");
        assert_eq!(
            run(&query, Strategy::PointProbe, 83, usize::MAX),
            by_fts,
            "{text:?} point probe"
        );
        assert_eq!(
            run(&query, Strategy::Probe, 83, usize::MAX),
            by_fts,
            "{text:?} probe"
        );
        assert_eq!(
            run(&query, Strategy::Auto, 200, usize::MAX),
            by_fts,
            "{text:?} auto"
        );
        assert_eq!(
            s.count_threads(&query).unwrap() as usize,
            by_fts.len(),
            "{text:?} count"
        );
        let unique: BTreeSet<&(i64, String)> = by_fts.iter().collect();
        assert_eq!(unique.len(), by_fts.len(), "no duplicates for {text:?}");
    }

    // A long common prefix cannot be probed per message (it has no index of
    // its own): the walk probes a set built once instead.
    let sql = sql_for(AccountScope::All, "person");
    assert!(
        sql.contains("FROM thread_labels") && sql.contains(SET) && !sql.contains(POINT),
        "{sql}"
    );
    let query = search_query(AccountScope::All, "person");
    assert_eq!(
        run(&query, Strategy::Auto, 100, 3),
        run(&query, Strategy::FtsScan, 100, 3)
    );
    // Rare text is driven by the index; so is anything reaching into Trash.
    for text in ["zy", "zyxquartz", "w in:anywhere", "w in:trash"] {
        let sql = sql_for(AccountScope::All, text);
        assert!(
            sql.contains("FROM messages_fts CROSS JOIN"),
            "{text:?}: {sql}"
        );
    }
    // A date floor ends the walk where no thread can match any more.
    assert!(sql_for(AccountScope::All, "w after:2026/05/20").contains("tl.last_date >= "));
    assert!(sql_for(AccountScope::All, "is:unread newer_than:3d").contains("tl.last_date >= "));
    assert!(
        !sql_for(AccountScope::All, "is:unread -after:2026/05/20").contains("tl.last_date >= ")
    );

    // The walk is bounded by the page, not by the mailbox: the first page
    // of the most common prefix reads a small fraction of what the full
    // scan reads. Counted in virtual-machine steps, which do not depend on
    // how busy the machine is.
    let steps = |strategy: Strategy| -> i64 {
        s.with_reader(|conn| {
            let query = search_query(AccountScope::All, "w");
            let (sql, params) =
                crate::query::page_sql_with(conn, &query, &PageRequest::top(100), strategy)
                    .map_err(Error::from)?
                    .unwrap();
            let mut stmt = conn.prepare(&sql).unwrap();
            let rows = stmt
                .query_map(rusqlite::params_from_iter(params), |_| Ok(()))
                .unwrap()
                .count();
            assert_eq!(rows, 101);
            Ok(i64::from(
                stmt.get_status(rusqlite::StatementStatus::VmStep),
            ))
        })
        .unwrap()
    };
    let (walk, scan) = (steps(Strategy::PointProbe), steps(Strategy::FtsScan));
    assert!(
        walk * 10 < scan,
        "walk {walk} steps, full scan {scan} steps"
    );
}

#[test]
fn date_floors_do_not_lose_threads_whose_newest_mail_is_newer() {
    let s = store();
    let a = account(&s, "me@example.com");
    system_labels(&s, a);
    labels_with_reserved(&s, a, SNOOZED, MUTED);
    let day = |n: i64| T0 + n * DAY;
    apply(
        &s,
        a,
        vec![
            // Old unread message, newer read reply: the thread sorts late.
            message(
                a,
                "m1",
                "t1",
                "ada@x.org",
                "alpha",
                day(1),
                &["INBOX", "UNREAD"],
            ),
            message(a, "m2", "t1", "ada@x.org", "Re: alpha", day(9), &["INBOX"]),
            message(
                a,
                "m3",
                "t2",
                "bob@x.org",
                "beta",
                day(5),
                &["INBOX", "UNREAD"],
            ),
            message(
                a,
                "m4",
                "t3",
                "cy@x.org",
                "gamma",
                day(2),
                &["INBOX", "UNREAD"],
            ),
            message(a, "m5", "t4", "dee@x.org", "delta", day(6), &["INBOX"]),
        ],
    );
    // 2024-06-05 is four days after T0.
    assert_eq!(found(&s, "is:unread after:2024/06/05"), ["t2"]);
    assert_eq!(found(&s, "after:2024/06/05"), ["t1", "t2", "t4"]);
    assert_eq!(
        found(&s, "after:2024/06/05 -after:2024/06/08"),
        ["t2", "t4"]
    );
    assert_eq!(
        found(&s, "label:inbox after:2024/06/02 after:2024/06/08"),
        ["t1"]
    );
    // A resurfaced thread sorts late but its mail is as old as it was.
    s.apply_local_mutation(a, &snooze(&["t3"], day(20)), Timestamp(0))
        .unwrap();
    s.apply_local_mutation(a, &unsnooze(&["t3"], Some(day(30))), Timestamp(0))
        .unwrap();
    assert_eq!(found(&s, "is:unread after:2024/06/05"), ["t2"]);
    assert_eq!(found(&s, "is:unread before:2024/06/05"), ["t1", "t3"]);
}

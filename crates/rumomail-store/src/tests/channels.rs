//! Channels: filing, listing and counts (`rumomail_core::channels`).

use rumomail_core::channels::{Channel, ChannelSpec, FiledBy, Filing, GENERAL, STARTERS};
use rumomail_core::syncpolicy::BackfillPolicy;

use super::*;

fn mail(account: AccountId, id: &str, thread: &str, date: i64, labels: &[&str]) -> RemoteMessage {
    message(
        account,
        id,
        thread,
        "ada@example.com",
        "Hello",
        date,
        labels,
    )
}

fn spec(name: &str) -> ChannelSpec {
    ChannelSpec {
        name: name.into(),
        description: String::new(),
    }
}

fn channel(s: &SqliteStore, name: &str) -> Channel {
    let all = s.list_channels(AccountScope::All).unwrap();
    all.into_iter().find(|c| c.name == name).unwrap()
}

fn listed(s: &SqliteStore, scope: AccountScope, id: ChannelId) -> Vec<String> {
    let query = ThreadQuery::new(scope, MailboxView::Channel(id));
    let listed = ids(&s.list_threads(&query, &PageRequest::top(100)).unwrap());
    assert_eq!(s.count_threads(&query).unwrap() as usize, listed.len());
    listed
}

#[test]
fn a_channel_lists_its_inbox_conversations_across_accounts() {
    let s = store();
    let (a, b) = (account(&s, "a@x.com"), account(&s, "b@x.com"));
    assert!(s.ensure_starter_channels().unwrap());
    assert!(!s.ensure_starter_channels().unwrap());
    assert_eq!(
        s.list_channels(AccountScope::All).unwrap().len(),
        STARTERS.len()
    );
    apply(&s, a, vec![mail(a, "m1", "t1", T0, &["INBOX", "UNREAD"])]);
    apply(&s, b, vec![mail(b, "m2", "t2", T0 + 1, &["INBOX"])]);
    let id = channel(&s, "newsletters").id;
    let (t1, t2) = (ThreadKey::new(a, "t1"), ThreadKey::new(b, "t2"));
    let changes = s
        .file_threads(&[(t1.clone(), id), (t2.clone(), id)], FiledBy::Sorter)
        .unwrap();
    assert_eq!(changes.len(), 2);
    // Never reported as a label: it is not one.
    assert!(changes.iter().all(|c| c.labels_changed.is_empty()));
    assert_eq!(listed(&s, AccountScope::All, id), ["t2", "t1"]);
    assert_eq!(listed(&s, AccountScope::One(a), id), ["t1"]);
    let c = channel(&s, "newsletters");
    assert_eq!((c.threads_total, c.threads_unread), (2, 1));
    let in_b = s.list_channels(AccountScope::One(b)).unwrap();
    assert_eq!(in_b.iter().find(|c| c.id == id).unwrap().threads_unread, 0);

    // A reply stays in the conversation's channel; archiving clears it.
    apply(&s, a, vec![mail(a, "m3", "t1", T0 + 5, &["INBOX"])]);
    assert_eq!(listed(&s, AccountScope::All, id), ["t1", "t2"]);
    apply(
        &s,
        a,
        vec![
            mail(a, "m1", "t1", T0, &[]),
            mail(a, "m3", "t1", T0 + 5, &[]),
        ],
    );
    assert_eq!(listed(&s, AccountScope::All, id), ["t2"]);
    // Back in the Inbox, back in its channel.
    apply(&s, a, vec![mail(a, "m4", "t1", T0 + 9, &["INBOX"])]);
    assert_eq!(listed(&s, AccountScope::All, id), ["t1", "t2"]);
    check_invariants(&s);
}

#[test]
fn the_user_moves_mail_and_the_sorter_does_not() {
    let s = store();
    let a = account(&s, "a@x.com");
    s.ensure_starter_channels().unwrap();
    apply(
        &s,
        a,
        vec![
            mail(a, "m1", "t1", T0, &["INBOX"]),
            mail(a, "m2", "t2", T0 + 1, &["INBOX"]),
            mail(a, "m3", "t3", T0 + 2, &["SENT"]),
        ],
    );
    let (t1, t2) = (ThreadKey::new(a, "t1"), ThreadKey::new(a, "t2"));
    assert_eq!(
        s.unfiled_threads(None, None, 10).unwrap(),
        [t2.clone(), t1.clone()]
    );
    assert_eq!(
        s.unfiled_threads(None, Some(1), 10).unwrap(),
        std::slice::from_ref(&t2)
    );
    let general = channel(&s, "general").id;
    let trips = s.create_channel(&spec("# Trips")).unwrap();
    assert_eq!(trips.name, "trips");

    let file = |key: &ThreadKey, id, by| s.file_threads(&[(key.clone(), id)], by);
    file(&t1, general, FiledBy::Sorter).unwrap();
    assert_eq!(s.channel_notes_due().unwrap(), None);
    file(&t1, trips.id, FiledBy::User).unwrap();
    // The user filed something: the notes are due, once.
    let upto = s.channel_notes_due().unwrap().expect("due");
    s.save_channel_notes(&[(trips.id, "Hotels".into())], upto)
        .unwrap();
    assert_eq!(s.channel_notes_due().unwrap(), None);
    assert_eq!(channel(&s, "trips").learned, "Hotels");
    assert!(s.channel_left_alone(5).unwrap().is_empty());
    assert_eq!(channel(&s, "general").learned, "");
    assert!(file(&t1, general, FiledBy::Sorter).unwrap().is_empty());
    assert_eq!(
        s.channels_of(&[t1.clone(), t2.clone()]).unwrap(),
        [(t1.clone(), trips.id)]
    );
    let examples = s.channel_examples(5).unwrap();
    assert_eq!(examples.len(), 1);
    assert_eq!((examples[0].channel, &examples[0].thread), (trips.id, &t1));
    assert!(listed(&s, AccountScope::All, general).is_empty());

    // Deleting a channel leaves its mail in the Inbox, to be sorted again.
    s.delete_channel(trips.id).unwrap();
    assert_eq!(s.unfiled_threads(None, None, 10).unwrap(), [t2, t1.clone()]);
    assert_eq!(
        s.count_threads(&ThreadQuery::inbox(AccountScope::All))
            .unwrap(),
        2
    );
    // Filing into the deleted one: an error for the user, a no-op for the
    // sorter (which may have been asking the model meanwhile).
    assert!(file(&t1, trips.id, FiledBy::User).is_err());
    assert!(file(&t1, trips.id, FiledBy::Sorter).unwrap().is_empty());
    let gone = ThreadKey::new(a, "nope");
    assert!(file(&gone, general, FiledBy::User).unwrap().is_empty());
    check_invariants(&s);
}

#[test]
fn names_are_unique_and_general_stays() {
    let s = store();
    let general = {
        s.create_channel(&spec("Trips")).unwrap();
        channel(&s, "general")
    };
    assert!(general.fallback);
    assert!(s.create_channel(&spec("TRIPS")).is_err());
    assert!(s.create_channel(&spec(" # ")).is_err());
    assert!(s.delete_channel(general.id).is_err());
    assert!(s.update_channel(general.id, &spec("misc")).is_err());
    let trips = channel(&s, "trips");
    assert!(s.update_channel(trips.id, &spec("general")).is_err());
    let renamed = s
        .update_channel(
            trips.id,
            &ChannelSpec {
                name: "Travel".into(),
                description: " Flights\n and  hotels ".into(),
            },
        )
        .unwrap();
    assert_eq!(renamed.title(), "#travel");
    assert_eq!(renamed.description, "Flights and hotels");
}

#[test]
fn filing_survives_a_resync_but_not_the_account() {
    let s = store();
    let a = account(&s, "a@x.com");
    s.ensure_starter_channels().unwrap();
    let id = channel(&s, "receipts").id;
    apply(&s, a, vec![mail(a, "m1", "t1", T0, &["INBOX"])]);
    s.file_threads(&[(ThreadKey::new(a, "t1"), id)], FiledBy::User)
        .unwrap();
    s.clear_mailbox(a).unwrap();
    assert!(listed(&s, AccountScope::All, id).is_empty());
    apply(&s, a, vec![mail(a, "m1", "t1", T0, &["INBOX"])]);
    assert_eq!(listed(&s, AccountScope::All, id), ["t1"]);
    s.delete_account(a).unwrap();
    assert_eq!(channel(&s, "receipts").threads_total, 0);
    assert!(s.channel_examples(5).unwrap().is_empty());
}

#[test]
fn filings_from_another_computer_wait_for_their_mail() {
    let s = store();
    let a = account(&s, "a@x.com");
    s.put_channel(&spec("garden"), 3).unwrap();
    s.put_channel(&spec("garden"), 1).unwrap();
    let places: Vec<_> = s
        .channel_places()
        .unwrap()
        .into_iter()
        .map(|(spec, at)| (spec.name, at))
        .collect();
    assert!(places.contains(&("garden".into(), 1)));
    assert_eq!(places.len(), 2, "with {GENERAL}, without the starters");

    let garden = channel(&s, "garden").id;
    let filing = |thread: &str, channel| Filing {
        thread: ThreadKey::new(a, thread),
        channel,
        by: FiledBy::User,
        at: Timestamp(7),
    };
    apply(&s, a, vec![mail(a, "m1", "t1", T0, &["INBOX", "UNREAD"])]);
    let changes = s
        .put_channel_filings(&[
            filing("t1", Some(garden)),
            filing("later", Some(garden)),
            filing("nowhere", Some(ChannelId(999))),
        ])
        .unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(channel(&s, "garden").threads_total, 1);
    assert_eq!(s.channel_filings(a).unwrap().len(), 2);
    // Other mail does not disturb the one that waits.
    apply(&s, a, vec![mail(a, "m2", "t2", T0, &["INBOX"])]);
    apply(&s, a, vec![mail(a, "m3", "later", T0 + 1, &["INBOX"])]);
    assert_eq!(listed(&s, AccountScope::All, garden), ["later", "t1"]);

    s.put_channel_filings(&[filing("t1", None)]).unwrap();
    assert_eq!(listed(&s, AccountScope::All, garden), ["later"]);
    assert_eq!(channel(&s, "garden").threads_total, 1);
}

#[test]
fn mail_dropped_from_this_computer_only_stays_in_its_channel() {
    let s = store();
    let a = account(&s, "a@x.com");
    s.ensure_starter_channels().unwrap();
    let id = channel(&s, "newsletters").id;
    apply(&s, a, vec![mail(a, "m1", "old", 1, &["INBOX"])]);
    s.file_threads(&[(ThreadKey::new(a, "old"), id)], FiledBy::User)
        .unwrap();
    let day = 86_400_000;
    s.prune_mailbox(a, BackfillPolicy::Months(1), Timestamp(400 * day))
        .unwrap();
    assert_eq!(listed(&s, AccountScope::All, id), [] as [&str; 0]);
    assert_eq!(s.channel_filings(a).unwrap().len(), 1);
    // Gone from the server is gone.
    apply(&s, a, vec![mail(a, "m1", "old", 1, &["INBOX"])]);
    let gone = RemoteBatch {
        deleted_messages: vec![MessageId::new("m1")],
        ..RemoteBatch::default()
    };
    s.apply_remote_batch(a, &gone).unwrap();
    assert_eq!(s.channel_filings(a).unwrap(), []);
}

//! Sender identities: the v11 migration, manual and imported identities,
//! the user's default, and aliases counting as the user for Waiting and
//! contacts.

use rumomail_core::contacts::ContactQuery;
use rumomail_core::identity::{Identity, IdentitySource, RemoteIdentity};
use rumomail_core::query::WAITING_DEFAULT_DAYS;

use super::*;

fn waiting_ids(s: &SqliteStore, account: AccountId) -> Vec<String> {
    let query = ThreadQuery::new(
        AccountScope::One(account),
        MailboxView::Waiting {
            older_than_days: WAITING_DEFAULT_DAYS,
        },
    );
    ids(&s.list_threads(&query, &PageRequest::top(100)).unwrap())
}

fn emails(s: &SqliteStore, account: AccountId) -> Vec<(String, IdentitySource, bool)> {
    s.list_identities(AccountScope::One(account))
        .unwrap()
        .into_iter()
        .map(|i| (i.email, i.source, i.is_default))
        .collect()
}

fn remote(email: &str, name: &str, primary: bool, default: bool) -> RemoteIdentity {
    RemoteIdentity {
        email: email.into(),
        name: name.into(),
        reply_to: None,
        is_primary: primary,
        is_default: default,
        verified: true,
    }
}

#[test]
fn manual_identities_are_added_edited_defaulted_and_removed() {
    let s = store();
    let a = account(&s, "me@example.com");
    assert_eq!(
        emails(&s, a),
        [("me@example.com".to_owned(), IdentitySource::Primary, true)]
    );
    let mut alias = Identity::manual(a, "Sales@Example.com", "Me at Sales");
    alias.reply_to = Some("team@example.com".into());
    s.save_identity(&alias).unwrap();
    let mut other = Identity::manual(a, "me@elsewhere.example", "");
    other.signature = Some("-- \nElsewhere".into());
    s.save_identity(&other).unwrap();
    let list = s.list_identities(AccountScope::One(a)).unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[1].email, "sales@example.com");
    assert_eq!(list[1].name, "Me at Sales");
    assert_eq!(list[1].reply_to.as_deref(), Some("team@example.com"));
    assert_eq!(list[2].signature.as_deref(), Some("-- \nElsewhere"));
    // Edit keeps the position.
    alias.name = "Sales desk".into();
    alias.reply_to = None;
    s.save_identity(&alias).unwrap();
    let list = s.list_identities(AccountScope::One(a)).unwrap();
    assert_eq!(list[1].name, "Sales desk");
    assert_eq!(list[1].reply_to, None);
    // Default.
    s.set_default_identity(a, Some("sales@example.com"))
        .unwrap();
    assert!(emails(&s, a)[1].2);
    assert!(!emails(&s, a)[0].2);
    // Removing the default falls back to the primary address.
    assert!(s.delete_identity(a, "SALES@example.com").unwrap());
    assert!(!s.delete_identity(a, "sales@example.com").unwrap());
    let list = emails(&s, a);
    assert_eq!(list.len(), 2);
    assert!(list[0].2, "{list:?}");
    // Nonsense is refused.
    assert!(s.save_identity(&Identity::manual(a, "nope", "")).is_err());
    assert!(
        s.save_identity(&Identity::manual(AccountId(99), "x@y.org", ""))
            .is_err()
    );
    // The identities go with the account.
    s.delete_account(a).unwrap();
    assert!(s.list_identities(AccountScope::All).unwrap().is_empty());
}

#[test]
fn gmail_send_as_addresses_are_replaced_on_refresh_and_read_only() {
    let s = store();
    let a = account(&s, "me@example.com");
    s.save_identity(&Identity::manual(a, "hand@example.com", "By hand"))
        .unwrap();
    let first = [
        remote("me@example.com", "", true, false),
        remote("alias@example.com", "Alias", false, true),
        remote("old@example.com", "Old", false, false),
        // A manual identity for the same address stays the user's.
        remote("hand@example.com", "From Gmail", false, false),
    ];
    assert!(s.replace_remote_identities(a, &first).unwrap());
    assert!(
        !s.replace_remote_identities(a, &first).unwrap(),
        "unchanged"
    );
    let list = s.list_identities(AccountScope::One(a)).unwrap();
    let names: Vec<(&str, IdentitySource, bool)> = list
        .iter()
        .map(|i| (i.email.as_str(), i.source, i.is_default))
        .collect();
    assert_eq!(
        names,
        [
            ("me@example.com", IdentitySource::Gmail, false),
            ("hand@example.com", IdentitySource::Manual, false),
            ("alias@example.com", IdentitySource::Gmail, true),
            ("old@example.com", IdentitySource::Gmail, false),
        ]
    );
    assert_eq!(list[1].name, "By hand");
    // Imported identities cannot be edited here.
    assert!(
        s.save_identity(&Identity::manual(a, "alias@example.com", "Mine"))
            .is_err()
    );
    assert!(!s.delete_identity(a, "alias@example.com").unwrap());
    // The next refresh drops what Gmail no longer lists.
    assert!(
        s.replace_remote_identities(
            a,
            &[
                remote("me@example.com", "", true, true),
                remote("alias@example.com", "Alias", false, false),
            ],
        )
        .unwrap()
    );
    let list = emails(&s, a);
    assert_eq!(list.len(), 3);
    assert!(list[0].2, "Gmail's new default: {list:?}");
    assert!(!list.iter().any(|(e, ..)| e == "old@example.com"));
    // The local choice beats Gmail's.
    s.set_default_identity(a, Some("alias@example.com"))
        .unwrap();
    assert!(
        emails(&s, a)
            .iter()
            .any(|(e, _, d)| e == "alias@example.com" && *d)
    );
}

#[test]
fn an_alias_counts_as_me_for_waiting_and_contacts() {
    let s = store();
    let a = account(&s, "me@example.com");
    let old = Timestamp::now().0 - 5 * DAY;
    // Sent from an alias without the SENT label (an IMAP server that
    // filed it elsewhere): not waiting until the alias is known.
    let mut from_alias = message(
        a,
        "m1",
        "t1",
        "Sales <sales@example.com>",
        "Quote",
        old,
        &["INBOX"],
    );
    from_alias.message.to = vec![Address::bare("client@x.org")];
    apply(&s, a, vec![from_alias]);
    assert!(waiting_ids(&s, a).is_empty());
    let people = |s: &SqliteStore| -> Vec<String> {
        s.list_contacts(&ContactQuery::top(AccountScope::All, 100))
            .unwrap()
            .into_iter()
            .map(|c| c.email)
            .collect()
    };
    assert!(people(&s).contains(&"sales@example.com".to_owned()));

    s.save_identity(&Identity::manual(a, "sales@example.com", "Sales"))
        .unwrap();
    assert_eq!(waiting_ids(&s, a), ["t1"]);
    assert!(!people(&s).contains(&"sales@example.com".to_owned()));
    assert_eq!(s.me().unwrap().account_of("sales+x@example.com"), Some(a));

    // New mail from the alias is not recorded as a contact either.
    let mut more = message(
        a,
        "m2",
        "t2",
        "Sales <sales@example.com>",
        "Another",
        old,
        &["INBOX"],
    );
    more.message.to = vec![Address::bare("client2@x.org")];
    apply(&s, a, vec![more]);
    assert!(!people(&s).contains(&"sales@example.com".to_owned()));
    assert_eq!(waiting_ids(&s, a), ["t2", "t1"]);

    // Removing the alias takes its conversations out of Waiting again.
    assert!(s.delete_identity(a, "sales@example.com").unwrap());
    assert!(waiting_ids(&s, a).is_empty());
    check_invariants(&s);
}

#[test]
fn upgrading_a_v10_database_adds_identities_and_delivered_to() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("romail.db");
    let a = {
        let s = SqliteStore::open(&path).unwrap();
        let a = account(&s, "me@example.com");
        apply(
            &s,
            a,
            vec![message(
                a,
                "r1",
                "t1",
                "Ada <ada@x.org>",
                "Hi",
                T0,
                &["INBOX"],
            )],
        );
        a
    };
    {
        // Back to v10: no identities table, no delivered_json column.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "DROP TABLE identities; ALTER TABLE messages DROP COLUMN delivered_json;
             PRAGMA user_version = 10;",
        )
        .unwrap();
    }
    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 13);
    // Old mail reads back without envelope recipients.
    let old = s.get_message(a, &MessageId::new("r1")).unwrap().unwrap();
    assert!(old.delivered_to.is_empty());
    assert_eq!(old.subject, "Hi");
    // New mail keeps them, and a copy without them does not erase them.
    let mut new = message(a, "r2", "t2", "Ada <ada@x.org>", "Hi", T0, &["INBOX"]);
    new.message.delivered_to = vec!["me+tag@example.com".into()];
    apply(&s, a, vec![new.clone()]);
    let stored = s.get_message(a, &MessageId::new("r2")).unwrap().unwrap();
    assert_eq!(stored.delivered_to, ["me+tag@example.com"]);
    new.message.delivered_to.clear();
    new.message.label_ids.push(LabelId::new("STARRED"));
    apply(&s, a, vec![new]);
    let stored = s.get_message(a, &MessageId::new("r2")).unwrap().unwrap();
    assert_eq!(stored.delivered_to, ["me+tag@example.com"]);
    // Identities work and survive a reopen.
    s.save_identity(&Identity::manual(a, "alias@example.com", "Alias"))
        .unwrap();
    drop(s);
    // Running the step again changes nothing (migrations are idempotent).
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("PRAGMA user_version = 10;")
        .unwrap();
    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(emails(&s, a).len(), 2);
    check_invariants(&s);
}

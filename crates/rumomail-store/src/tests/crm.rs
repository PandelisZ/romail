//! The contacts CRM (schema v9): metadata, tags, aliases, hidden
//! suggestions, the people list and per-person statistics.

use rumomail_core::contacts::{
    ContactField, ContactFilter, ContactMeta, ContactOrder, ContactQuery, PERSON_CONTEXT_MAX_TOTAL,
    PeopleKind,
};

use super::*;

const ME: &str = "me@example.com";

fn received(account: AccountId, id: &str, thread: &str, from: &str, date: i64) -> RemoteMessage {
    message(account, id, thread, from, "Hello", date, &["INBOX"])
}

fn sent_to(account: AccountId, id: &str, thread: &str, to: &str, date: i64) -> RemoteMessage {
    let mut m = message(account, id, thread, ME, "Re: Hello", date, &["SENT"]);
    m.message.to = vec![Address::bare(to)];
    m
}

fn with_files(mut m: RemoteMessage, files: Vec<rumomail_core::model::Attachment>) -> RemoteMessage {
    m.message.attachments = files;
    m.attachments_known = true;
    m
}

fn meta(email: &str) -> ContactMeta {
    ContactMeta::new(email, Timestamp::ZERO)
}

fn crm(s: &SqliteStore, query: ContactQuery) -> Vec<String> {
    s.list_crm(&query)
        .unwrap()
        .into_iter()
        .map(|e| e.contact.email)
        .collect()
}

fn all_people() -> ContactQuery {
    ContactQuery {
        filter_by: ContactFilter {
            kind: PeopleKind::All,
            ..Default::default()
        },
        ..ContactQuery::top(AccountScope::All, 500)
    }
}

fn contact_threads(s: &SqliteStore, email: &str) -> Vec<String> {
    let query = ThreadQuery::new(AccountScope::All, MailboxView::Contact(email.into()));
    ids(&s.list_threads(&query, &PageRequest::top(100)).unwrap())
}

#[test]
fn migration_v9_creates_crm_tables() {
    let (_dir, s) = file_store();
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    s.with_reader(|c| {
        for table in [
            "contact_meta",
            "contact_tags",
            "contact_aliases",
            "contact_hidden",
        ] {
            let exists: bool = c
                .prepare("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1")
                .unwrap()
                .exists([table])
                .unwrap();
            assert!(exists, "{table}");
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn meta_roundtrip_put_get_delete() {
    let s = store();
    assert_eq!(s.get_contact_meta("ada@example.com").unwrap(), None);
    let mut m = meta(" Ada@Example.com ");
    m.company = Some(" Analytical Engines ".into());
    m.title = Some("Countess".into());
    m.notes = "Prefers letters.".into();
    m.tags = vec!["investor".into(), "Friend".into(), "INVESTOR".into()];
    m.fields = vec![ContactField {
        key: "Born".into(),
        value: "1815".into(),
    }];
    let stored = s.put_contact_meta(&m).unwrap();
    assert_eq!(stored.email, "ada@example.com");
    assert_eq!(stored.company.as_deref(), Some("Analytical Engines"));
    assert_eq!(stored.tags, ["Friend", "investor"]);
    assert!(stored.created_at > Timestamp::ZERO);
    assert!(stored.updated_at >= stored.created_at);
    let read = s.get_contact_meta("ADA@example.com").unwrap().unwrap();
    assert_eq!(read, stored);

    // An update keeps created_at and replaces the tags.
    let mut again = read.clone();
    again.tags = vec!["board".into()];
    again.created_at = Timestamp::from_secs(1);
    let again = s.put_contact_meta(&again).unwrap();
    assert_eq!(again.created_at, stored.created_at);
    assert_eq!(
        s.get_contact_meta("ada@example.com").unwrap().unwrap().tags,
        ["board"]
    );

    assert!(s.delete_contact_meta("ada@example.com").unwrap());
    assert!(!s.delete_contact_meta("ada@example.com").unwrap());
    assert_eq!(s.get_contact_meta("ada@example.com").unwrap(), None);
    assert!(s.list_contact_tags().unwrap().is_empty());
    assert!(matches!(
        s.put_contact_meta(&meta("  ")),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn put_empty_meta_deletes_row() {
    let s = store();
    let mut m = meta("bob@example.com");
    m.tags = vec!["x".into()];
    s.put_contact_meta(&m).unwrap();
    assert!(s.get_contact_meta("bob@example.com").unwrap().is_some());
    m.tags.clear();
    m.notes = "   ".into();
    let stored = s.put_contact_meta(&m).unwrap();
    assert!(stored.is_empty());
    assert_eq!(s.get_contact_meta("bob@example.com").unwrap(), None);
    assert!(s.list_contact_tags().unwrap().is_empty());
}

#[test]
fn meta_survives_account_removal() {
    let s = store();
    let a = account(&s, ME);
    apply(
        &s,
        a,
        vec![received(a, "r1", "t1", "Ada <ada@x.example>", T0)],
    );
    let mut m = meta("ada@x.example");
    m.notes = "Met in Paris".into();
    s.put_contact_meta(&m).unwrap();
    s.delete_account(a).unwrap();
    assert_eq!(
        s.get_contact_meta("ada@x.example").unwrap().unwrap().notes,
        "Met in Paris"
    );
    // Still listed, with no mail.
    let entries = s.list_crm(&all_people()).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].contact.received_count, 0);
    assert!(entries[0].has_notes);
}

#[test]
fn meta_survives_messages_leaving_cache() {
    let s = store();
    let a = account(&s, ME);
    apply(
        &s,
        a,
        vec![received(a, "r1", "t1", "Ada <ada@x.example>", T0)],
    );
    let mut m = meta("ada@x.example");
    m.company = Some("Acme".into());
    s.put_contact_meta(&m).unwrap();
    s.apply_remote_batch(
        a,
        &RemoteBatch {
            deleted_messages: vec![MessageId::new("r1")],
            ..RemoteBatch::default()
        },
    )
    .unwrap();
    assert!(
        s.get_contact(AccountScope::All, "ada@x.example")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        s.get_contact_meta("ada@x.example")
            .unwrap()
            .unwrap()
            .company
            .as_deref(),
        Some("Acme")
    );
}

#[test]
fn tags_listed_with_counts_most_used_first() {
    let s = store();
    for (email, tags) in [
        ("a@x", vec!["Investor", "friend"]),
        ("b@x", vec!["investor"]),
        ("c@x", vec!["INVESTOR", "board", "friend"]),
    ] {
        let mut m = meta(email);
        m.tags = tags.into_iter().map(Into::into).collect();
        s.put_contact_meta(&m).unwrap();
    }
    let tags = s.list_contact_tags().unwrap();
    assert_eq!(tags.len(), 3, "{tags:?}");
    assert_eq!(tags[0].0.to_lowercase(), "investor");
    assert_eq!(tags[0].1, 3);
    assert_eq!(tags[1], ("friend".into(), 2));
    assert_eq!(tags[2], ("board".into(), 1));
}

#[test]
fn list_crm_includes_meta_only_people() {
    let s = store();
    let a = account(&s, ME);
    apply(
        &s,
        a,
        vec![received(a, "r1", "t1", "Ada <ada@x.example>", T0)],
    );
    let mut m = meta("grace@navy.example");
    m.display_name = Some("Grace Hopper".into());
    s.put_contact_meta(&m).unwrap();
    let entries = s.list_crm(&all_people()).unwrap();
    let grace = entries
        .iter()
        .find(|e| e.contact.email == "grace@navy.example")
        .expect("meta-only person listed");
    assert_eq!(grace.display(), "Grace Hopper");
    assert_eq!(
        (grace.contact.sent_count, grace.contact.received_count),
        (0, 0)
    );
    assert!(grace.contact.accounts.is_empty());
    assert!(entries.iter().any(|e| e.contact.email == "ada@x.example"));
    // Scoped to an account, meta-only people are still there (not by account).
    let one = ContactQuery {
        scope: AccountScope::One(a),
        ..all_people()
    };
    assert_eq!(crm(&s, one).len(), 2);
}

#[test]
fn list_crm_text_filter_matches_company_and_tags() {
    let s = store();
    let a = account(&s, ME);
    apply(
        &s,
        a,
        vec![
            received(a, "r1", "t1", "Ada Lovelace <ada@x.example>", T0),
            received(a, "r2", "t2", "Bob <bob@y.example>", T0 + 1),
        ],
    );
    let mut m = meta("bob@y.example");
    m.company = Some("Analytical Engines".into());
    m.tags = vec!["investor".into()];
    s.put_contact_meta(&m).unwrap();
    let find = |text: &str| {
        crm(
            &s,
            ContactQuery {
                filter: text.into(),
                ..all_people()
            },
        )
    };
    assert_eq!(find("engines"), ["bob@y.example"]);
    assert_eq!(find("INVEST"), ["bob@y.example"]);
    assert_eq!(find("love"), ["ada@x.example"]);
    assert_eq!(find("y.example"), ["bob@y.example"]);
    assert!(find("ngines").is_empty(), "word prefixes only");
    assert!(find("%").is_empty());
}

#[test]
fn list_crm_filter_vip_notes_tag_automated() {
    let s = store();
    let a = account(&s, ME);
    apply(
        &s,
        a,
        vec![
            received(a, "r1", "t1", "Ada <ada@x.example>", T0),
            received(a, "r2", "t2", "Bob <bob@x.example>", T0 + 1),
            received(a, "r3", "t3", "Shop <no-reply@shop.example>", T0 + 2),
        ],
    );
    s.set_vip("ada@x.example", true).unwrap();
    let mut m = meta("bob@x.example");
    m.notes = "call back".into();
    m.tags = vec!["Lead".into()];
    s.put_contact_meta(&m).unwrap();
    let with = |filter_by: ContactFilter| {
        crm(
            &s,
            ContactQuery {
                filter_by,
                order: ContactOrder::Name,
                ..ContactQuery::top(AccountScope::All, 500)
            },
        )
    };
    assert_eq!(
        with(ContactFilter::default()),
        ["ada@x.example", "bob@x.example"]
    );
    assert_eq!(
        with(ContactFilter {
            vip_only: true,
            ..Default::default()
        }),
        ["ada@x.example"]
    );
    assert_eq!(
        with(ContactFilter {
            has_notes: true,
            ..Default::default()
        }),
        ["bob@x.example"]
    );
    assert_eq!(
        with(ContactFilter {
            tag: Some("lead".into()),
            ..Default::default()
        }),
        ["bob@x.example"]
    );
    assert_eq!(
        with(ContactFilter {
            kind: PeopleKind::Automated,
            ..Default::default()
        }),
        ["no-reply@shop.example"]
    );
    assert_eq!(
        with(ContactFilter {
            kind: PeopleKind::All,
            ..Default::default()
        })
        .len(),
        3
    );
    // The older switch still widens the default.
    let mut q = ContactQuery::top(AccountScope::All, 500);
    q.include_automated = true;
    assert_eq!(crm(&s, q).len(), 3);
}

#[test]
fn list_crm_order_company() {
    let s = store();
    let a = account(&s, ME);
    apply(
        &s,
        a,
        vec![
            received(a, "r1", "t1", "Zed <zed@x.example>", T0),
            received(a, "r2", "t2", "Amy <amy@x.example>", T0 + 1),
            received(a, "r3", "t3", "Cy <cy@x.example>", T0 + 2),
        ],
    );
    for (email, company) in [("zed@x.example", "Acme"), ("cy@x.example", "Beta")] {
        let mut m = meta(email);
        m.company = Some(company.into());
        s.put_contact_meta(&m).unwrap();
    }
    let q = ContactQuery {
        order: ContactOrder::Company,
        ..all_people()
    };
    assert_eq!(
        crm(&s, q.clone()),
        ["zed@x.example", "cy@x.example", "amy@x.example"]
    );
    let paged = ContactQuery {
        offset: 1,
        limit: 1,
        ..q
    };
    assert_eq!(crm(&s, paged), ["cy@x.example"]);
}

fn suggested(s: &SqliteStore, prefix: &str) -> Vec<Address> {
    s.suggest_contacts(AccountScope::All, prefix, 10).unwrap()
}

#[test]
fn hidden_contact_excluded_from_suggest_contacts() {
    let s = store();
    let a = account(&s, ME);
    apply(
        &s,
        a,
        vec![
            received(a, "r1", "t1", "Ada <ada@x.example>", T0),
            received(a, "r2", "t2", "Ada Work <ada@work.example>", T0 + 1),
            received(a, "r3", "t3", "Bob <bob@x.example>", T0 + 2),
        ],
    );
    assert_eq!(suggested(&s, "ada").len(), 2);
    assert!(s.set_suggestions_hidden("ADA@x.example", true).unwrap());
    assert!(!s.set_suggestions_hidden("ada@x.example", true).unwrap());
    let emails: Vec<String> = suggested(&s, "").into_iter().map(|a| a.email).collect();
    assert_eq!(emails, ["bob@x.example", "ada@work.example"]);
    // Hiding is per address: a merge does not spread it to the person's
    // other addresses.
    s.merge_contacts("ada@x.example", "ada@work.example")
        .unwrap();
    let emails: Vec<String> = suggested(&s, "ada").into_iter().map(|a| a.email).collect();
    assert_eq!(emails, ["ada@work.example"]);
    // Showing again removes the (otherwise empty) record.
    assert!(s.set_suggestions_hidden("ada@x.example", false).unwrap());
    assert_eq!(s.get_contact_meta("ada@x.example").unwrap(), None);
    assert_eq!(suggested(&s, "ada").len(), 2);
}

#[test]
fn hiding_an_alias_keeps_the_primary_suggested() {
    let s = store();
    let a = account(&s, ME);
    apply(
        &s,
        a,
        vec![
            received(a, "r1", "t1", "Ada <ada@new.example>", T0),
            received(a, "r2", "t2", "Ada <ada@old.example>", T0 + 1),
        ],
    );
    s.merge_contacts("ada@new.example", "ada@old.example")
        .unwrap();
    assert!(s.set_suggestions_hidden("ada@old.example", true).unwrap());
    let emails: Vec<String> = suggested(&s, "ada").into_iter().map(|a| a.email).collect();
    assert_eq!(emails, ["ada@new.example"]);
    // The person's record does not carry the alias's flag.
    assert_eq!(s.get_contact_meta("ada@old.example").unwrap(), None);
    let entry = s
        .list_crm(&all_people())
        .unwrap()
        .into_iter()
        .find(|e| e.contact.email == "ada@new.example")
        .unwrap();
    assert!(!entry.hide_from_suggestions);
    // Hiding the primary is its own flag, kept through a metadata save.
    assert!(s.set_suggestions_hidden("ada@new.example", true).unwrap());
    let mut m = s.get_contact_meta("ada@new.example").unwrap().unwrap();
    assert!(m.hide_from_suggestions);
    m.company = Some("Engines".into());
    s.put_contact_meta(&m).unwrap();
    assert!(suggested(&s, "ada").is_empty());
    assert!(s.set_suggestions_hidden("ada@old.example", false).unwrap());
    assert_eq!(suggested(&s, "ada").len(), 1);
}

#[test]
fn suggest_contacts_never_offers_the_private_crm_name() {
    let s = store();
    let a = account(&s, ME);
    apply(
        &s,
        a,
        vec![received(a, "r1", "t1", "A. L. <ada@x.example>", T0)],
    );
    let mut m = meta("ada@x.example");
    m.display_name = Some("Ada (owes 5k, slow payer)".into());
    s.put_contact_meta(&m).unwrap();
    // A suggestion becomes a recipient chip, which goes into the headers
    // of the message: it carries the name seen in mail.
    let found = suggested(&s, "ada");
    assert_eq!(found, vec![Address::new("A. L.", "ada@x.example")]);
    assert_eq!(
        found[0].to_string(),
        Address::new("A. L.", "ada@x.example").to_string()
    );
    assert!(!found[0].to_string().contains("owes"));
    // The CRM name still finds the person.
    assert_eq!(suggested(&s, "slow"), found);
}

#[test]
fn merge_folds_counts_and_meta_into_primary() {
    let s = store();
    let a = account(&s, ME);
    apply(
        &s,
        a,
        vec![
            received(a, "r1", "t1", "Ada <ada@x.example>", T0),
            received(a, "r2", "t2", "Ada at work <ada@work.example>", T0 + DAY),
            received(
                a,
                "r3",
                "t3",
                "Ada at work <ada@work.example>",
                T0 + 2 * DAY,
            ),
            sent_to(a, "s1", "t2", "ada@work.example", T0 + 3 * DAY),
        ],
    );
    let mut mine = meta("ada@x.example");
    mine.company = Some("Primary Co".into());
    mine.notes = "Primary notes".into();
    mine.tags = vec!["friend".into()];
    mine.fields = vec![ContactField {
        key: "city".into(),
        value: "London".into(),
    }];
    s.put_contact_meta(&mine).unwrap();
    let mut theirs = meta("ada@work.example");
    theirs.company = Some("Alias Co".into());
    theirs.title = Some("Countess".into());
    theirs.notes = "Alias notes".into();
    theirs.tags = vec!["Work".into(), "FRIEND".into()];
    theirs.fields = vec![
        ContactField {
            key: "City".into(),
            value: "Paris".into(),
        },
        ContactField {
            key: "phone2".into(),
            value: "555".into(),
        },
    ];
    s.put_contact_meta(&theirs).unwrap();
    s.set_vip("ada@work.example", true).unwrap();

    s.merge_contacts("ada@x.example", "ADA@work.example")
        .unwrap();
    // Idempotent.
    s.merge_contacts("ada@x.example", "ada@work.example")
        .unwrap();

    let merged = s.get_contact_meta("ada@work.example").unwrap().unwrap();
    assert_eq!(merged.email, "ada@x.example");
    assert_eq!(merged.company.as_deref(), Some("Primary Co"));
    assert_eq!(merged.title.as_deref(), Some("Countess"));
    assert_eq!(
        merged.notes,
        "Primary notes\n\n— merged from ada@work.example —\nAlias notes"
    );
    assert_eq!(merged.tags, ["friend", "Work"]);
    assert_eq!(
        merged.fields,
        vec![
            ContactField {
                key: "city".into(),
                value: "London".into()
            },
            ContactField {
                key: "phone2".into(),
                value: "555".into()
            },
        ]
    );
    assert!(s.is_vip("ada@x.example").unwrap());
    assert!(s.is_vip("ada@work.example").unwrap());
    assert_eq!(
        s.contact_emails("ada@work.example").unwrap(),
        ["ada@x.example", "ada@work.example"]
    );

    let entries = s.list_crm(&all_people()).unwrap();
    assert_eq!(entries.len(), 1, "{entries:?}");
    let ada = &entries[0];
    assert_eq!(ada.contact.email, "ada@x.example");
    assert_eq!(ada.contact.received_count, 3);
    assert_eq!(ada.contact.sent_count, 1);
    assert_eq!(ada.contact.last_seen, Timestamp(T0 + 3 * DAY));
    assert_eq!(
        ada.contact.name.as_deref(),
        Some("Ada"),
        "the primary's name"
    );
    assert_eq!(ada.aliases, ["ada@work.example"]);
    assert!(ada.contact.vip);
    // Filtering by an alias finds the person.
    let q = ContactQuery {
        filter: "work".into(),
        ..all_people()
    };
    assert_eq!(crm(&s, q), ["ada@x.example"]);
}

#[test]
fn merge_rejects_self_and_alias_as_primary() {
    let s = store();
    let invalid = |r: rumomail_core::Result<()>| matches!(r, Err(Error::Invalid(_)));
    assert!(invalid(s.merge_contacts("a@x", "A@x")));
    assert!(invalid(s.merge_contacts("", "a@x")));
    s.merge_contacts("a@x", "b@x").unwrap();
    // b is an address of a: it cannot take aliases of its own…
    assert!(invalid(s.merge_contacts("b@x", "c@x")));
    // …nor be merged into someone else, nor swallow its primary.
    assert!(invalid(s.merge_contacts("c@x", "b@x")));
    assert!(invalid(s.merge_contacts("b@x", "a@x")));
    assert_eq!(s.contact_emails("b@x").unwrap(), ["a@x", "b@x"]);
}

#[test]
fn merge_reparents_existing_aliases() {
    let s = store();
    s.merge_contacts("b@x", "c@x").unwrap();
    s.merge_contacts("b@x", "d@x").unwrap();
    s.merge_contacts("a@x", "b@x").unwrap();
    assert_eq!(
        s.contact_emails("d@x").unwrap(),
        ["a@x", "b@x", "c@x", "d@x"]
    );
    assert_eq!(s.contact_emails("zzz@x").unwrap(), ["zzz@x"]);
}

#[test]
fn contact_view_includes_alias_mail() {
    let s = store();
    let a = account(&s, ME);
    apply(
        &s,
        a,
        vec![
            received(a, "r1", "t1", "Ada <ada@x.example>", T0),
            received(a, "r2", "t2", "Ada <ada@work.example>", T0 + 1),
            received(a, "r3", "t3", "Bob <bob@x.example>", T0 + 2),
            sent_to(a, "s1", "t4", "ada@work.example", T0 + 3),
        ],
    );
    assert_eq!(contact_threads(&s, "ada@x.example"), ["t1"]);
    s.merge_contacts("ada@x.example", "ada@work.example")
        .unwrap();
    assert_eq!(contact_threads(&s, "ada@x.example"), ["t4", "t2", "t1"]);
    // Opening the alias opens the whole person.
    assert_eq!(contact_threads(&s, "ada@work.example"), ["t4", "t2", "t1"]);
    let count = s
        .count_threads(&ThreadQuery::new(
            AccountScope::All,
            MailboxView::Contact("ada@x.example".into()),
        ))
        .unwrap();
    assert_eq!(count, 3);
}

#[test]
fn unmerge_removes_alias_only() {
    let s = store();
    let mut m = meta("a@x");
    m.notes = "kept".into();
    s.put_contact_meta(&m).unwrap();
    s.merge_contacts("a@x", "b@x").unwrap();
    assert!(s.unmerge_contact("B@x").unwrap());
    assert!(!s.unmerge_contact("b@x").unwrap());
    assert_eq!(s.contact_emails("b@x").unwrap(), ["b@x"]);
    assert_eq!(s.get_contact_meta("a@x").unwrap().unwrap().notes, "kept");
    assert_eq!(s.get_contact_meta("b@x").unwrap(), None);
}

#[test]
fn set_vip_on_alias_marks_primary() {
    let s = store();
    s.merge_contacts("a@x", "b@x").unwrap();
    assert!(s.set_vip("B@x", true).unwrap());
    // The alias is listed too, so a pane matching addresses exactly
    // agrees with `is_vip`.
    assert_eq!(s.list_vips().unwrap(), ["a@x", "b@x"]);
    assert!(s.is_vip("b@x").unwrap() && s.is_vip("a@x").unwrap());
    assert!(!s.set_vip("a@x", true).unwrap());
    // Un-VIP through the alias clears the person.
    assert!(s.set_vip("b@x", false).unwrap());
    assert!(s.list_vips().unwrap().is_empty());
    assert!(!s.is_vip("a@x").unwrap());
}

#[test]
fn merging_a_vip_alias_moves_the_flag_to_the_primary() {
    let s = store();
    s.set_vip("b@x", true).unwrap();
    s.merge_contacts("a@x", "b@x").unwrap();
    let rows: Vec<String> = s
        .with_reader(|c| {
            let mut stmt = c.prepare("SELECT email FROM vip_contacts").unwrap();
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            Ok(rows)
        })
        .unwrap();
    assert_eq!(rows, ["a@x"], "no row left on the alias");
    assert_eq!(s.list_vips().unwrap(), ["a@x", "b@x"]);
    // Un-VIP the primary: nobody is a VIP any more.
    assert!(s.set_vip("a@x", false).unwrap());
    assert!(!s.is_vip("b@x").unwrap());
    assert!(s.list_vips().unwrap().is_empty());
    // Same through the alias when the primary was the VIP.
    s.set_vip("c@x", true).unwrap();
    s.merge_contacts("c@x", "d@x").unwrap();
    assert!(s.list_vips().unwrap().contains(&"d@x".to_owned()));
    assert!(s.set_vip("d@x", false).unwrap());
    assert!(!s.is_vip("c@x").unwrap());
}

#[test]
fn merging_near_cap_records_is_refused_without_losing_data() {
    let s = store();
    let mut a = meta("a@x");
    a.notes = "a".repeat(15_000);
    a.tags = (0..25).map(|i| format!("a{i:02}")).collect();
    s.put_contact_meta(&a).unwrap();
    let mut b = meta("b@x");
    b.notes = "b".repeat(8_000);
    s.put_contact_meta(&b).unwrap();
    let err = s.merge_contacts("a@x", "b@x").unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err:?}");
    // Nothing changed: both records and no alias.
    assert_eq!(s.contact_emails("b@x").unwrap(), ["b@x"]);
    assert_eq!(
        s.get_contact_meta("b@x").unwrap().unwrap().notes.len(),
        8_000
    );
    assert_eq!(
        s.get_contact_meta("a@x").unwrap().unwrap().notes.len(),
        15_000
    );

    // Too many tags together.
    let mut c = meta("c@x");
    c.tags = (0..10).map(|i| format!("c{i:02}")).collect();
    s.put_contact_meta(&c).unwrap();
    assert!(matches!(
        s.merge_contacts("a@x", "c@x"),
        Err(Error::Invalid(_))
    ));
    assert_eq!(s.get_contact_meta("c@x").unwrap().unwrap().tags.len(), 10);

    // Shared tags count once: this one fits.
    let mut d = meta("d@x");
    d.tags = vec!["a01".into(), "A02".into(), "new".into()];
    s.put_contact_meta(&d).unwrap();
    s.merge_contacts("a@x", "d@x").unwrap();
    assert_eq!(s.get_contact_meta("a@x").unwrap().unwrap().tags.len(), 26);
}

/// A conversation with Ada: three exchanges with known reply times, plus a
/// message where she is only copied.
fn seed_stats(s: &SqliteStore) -> AccountId {
    let a = account(s, ME);
    let hour = 3_600_000;
    let mut msgs = vec![
        received(a, "m1", "t1", "Ada <ada@x.example>", T0),
        sent_to(a, "m2", "t1", "ada@x.example", T0 + hour),
        received(a, "m3", "t1", "Ada <ada@x.example>", T0 + 3 * hour),
        sent_to(a, "m4", "t1", "ada@x.example", T0 + 4 * hour),
        received(a, "m5", "t2", "Ada <ada@work.example>", T0 + 10 * hour),
        sent_to(a, "m6", "t2", "ada@work.example", T0 + 11 * hour),
        received(a, "m7", "t2", "Ada <ada@work.example>", T0 + 15 * hour),
    ];
    for (i, parent) in [(1, 0), (2, 1), (3, 2), (5, 4), (6, 5)] {
        msgs[i].message.in_reply_to = msgs[parent].message.rfc822_message_id.clone();
    }
    let mut cc = received(a, "m8", "t3", "Bob <bob@x.example>", T0 + 20 * hour);
    cc.message.cc = vec![Address::bare("ada@x.example")];
    msgs.push(cc);
    apply(s, a, msgs);
    s.merge_contacts("ada@x.example", "ada@work.example")
        .unwrap();
    a
}

#[test]
fn contact_stats_counts_directions_threads_first_last() {
    let s = store();
    let a = seed_stats(&s);
    let hour = 3_600_000;
    let stats = s
        .contact_stats(AccountScope::All, "ada@work.example")
        .unwrap();
    assert_eq!(stats.emails, ["ada@x.example", "ada@work.example"]);
    assert_eq!(stats.received_messages, 4);
    assert_eq!(stats.sent_messages, 3);
    assert_eq!(stats.threads, 3);
    assert_eq!(stats.first_contact, Some(Timestamp(T0)));
    assert_eq!(stats.last_received, Some(Timestamp(T0 + 15 * hour)));
    assert_eq!(stats.last_sent, Some(Timestamp(T0 + 11 * hour)));
    // Another account's scope sees nothing.
    let b = account(&s, "other@example.com");
    let empty = s
        .contact_stats(AccountScope::One(b), "ada@x.example")
        .unwrap();
    assert_eq!(empty.received_messages + empty.sent_messages, 0);
    assert_eq!(empty.first_contact, None);
    assert_eq!(
        s.contact_stats(AccountScope::One(a), "ada@x.example")
            .unwrap()
            .threads,
        3
    );
}

#[test]
fn contact_stats_excludes_trash_spam_drafts() {
    let s = store();
    let a = account(&s, ME);
    let mut draft = message(a, "d1", "t4", ME, "draft", T0 + 4, &["DRAFT"]);
    draft.message.to = vec![Address::bare("ada@x.example")];
    apply(
        &s,
        a,
        vec![
            received(a, "r1", "t1", "Ada <ada@x.example>", T0),
            message(
                a,
                "r2",
                "t2",
                "Ada <ada@x.example>",
                "s",
                T0 + 1,
                &["TRASH"],
            ),
            message(a, "r3", "t3", "Ada <ada@x.example>", "s", T0 + 2, &["SPAM"]),
            draft,
        ],
    );
    let stats = s.contact_stats(AccountScope::All, "ada@x.example").unwrap();
    assert_eq!(
        (stats.received_messages, stats.sent_messages, stats.threads),
        (1, 0, 1)
    );
}

#[test]
fn contact_stats_reply_medians() {
    let s = store();
    seed_stats(&s);
    let stats = s.contact_stats(AccountScope::All, "ada@x.example").unwrap();
    // Mine: 1h, 1h, 1h. Theirs: 2h, 4h (two samples only).
    assert_eq!(stats.my_reply_secs, Some(3_600));
    assert_eq!(stats.their_reply_secs, None);
}

#[test]
fn contact_stats_attachments_exclude_inline() {
    let s = store();
    let a = account(&s, ME);
    let mut logo = attachment("3", "logo.png", 50);
    logo.inline = true;
    let from_her = with_files(
        received(a, "r1", "t1", "Ada <ada@x.example>", T0),
        vec![attachment("2", "plan.pdf", 1_000), logo],
    );
    let to_her = with_files(
        sent_to(a, "s1", "t1", "ada@x.example", T0 + 1),
        vec![attachment("2", "a.txt", 10), attachment("3", "b.txt", 20)],
    );
    apply(&s, a, vec![from_her, to_her]);
    let stats = s.contact_stats(AccountScope::All, "ada@x.example").unwrap();
    assert_eq!(
        (stats.attachments_received, stats.attachments_received_bytes),
        (1, 1_000)
    );
    assert_eq!(
        (stats.attachments_sent, stats.attachments_sent_bytes),
        (2, 30)
    );
}

#[test]
fn contact_stats_count_a_message_stored_in_two_accounts_once() {
    let s = store();
    let work = account(&s, ME);
    let home = account(&s, "me@home.example");
    let copy = |account: AccountId, id: &str| {
        let mut m = with_files(
            received(account, id, &format!("t-{id}"), "Ada <ada@x.example>", T0),
            vec![attachment("2", "deck.pdf", 5_000)],
        );
        // The same message, delivered to both accounts.
        m.message.rfc822_message_id = Some("<one@ada.example>".into());
        m.message.to = vec![Address::bare(ME), Address::bare("me@home.example")];
        m
    };
    apply(&s, work, vec![copy(work, "w1")]);
    apply(&s, home, vec![copy(home, "h1")]);
    let stats = s.contact_stats(AccountScope::All, "ada@x.example").unwrap();
    assert_eq!(stats.received_messages, 1);
    assert_eq!(stats.threads, 1);
    assert_eq!(
        (stats.attachments_received, stats.attachments_received_bytes),
        (1, 5_000)
    );
    assert_eq!(
        s.contact_attachments(AccountScope::All, "ada@x.example", 10)
            .unwrap()
            .len(),
        1
    );
    // Each account on its own still sees its copy.
    let one = s
        .contact_stats(AccountScope::One(home), "ada@x.example")
        .unwrap();
    assert_eq!(one.received_messages, 1);
}

#[test]
fn upgrading_a_v8_database_keeps_contacts_and_vips() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("romail.db");
    let a = {
        let s = SqliteStore::open(&path).unwrap();
        let a = account(&s, ME);
        apply(
            &s,
            a,
            vec![received(a, "r1", "t1", "Ada <ada@x.example>", T0)],
        );
        s.set_vip("ada@x.example", true).unwrap();
        a
    };
    {
        // Back to v8: without the CRM tables.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "DROP TABLE contact_meta; DROP TABLE contact_tags; DROP TABLE contact_aliases;
             DROP TABLE contact_hidden; PRAGMA user_version = 8;",
        )
        .unwrap();
    }
    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    // What was there survives.
    assert_eq!(s.list_vips().unwrap(), ["ada@x.example"]);
    let ada = s
        .get_contact(AccountScope::All, "ada@x.example")
        .unwrap()
        .unwrap();
    assert_eq!(ada.received_count, 1);
    assert_eq!(ada.accounts, [a]);
    assert_eq!(contact_threads(&s, "ada@x.example"), ["t1"]);
    // And the CRM works.
    let mut m = meta("ada@x.example");
    m.company = Some("Engines".into());
    s.put_contact_meta(&m).unwrap();
    s.merge_contacts("ada@x.example", "ada@work.example")
        .unwrap();
    assert!(s.set_suggestions_hidden("ada@work.example", true).unwrap());
    let entry = &s.list_crm(&all_people()).unwrap()[0];
    assert_eq!(entry.company.as_deref(), Some("Engines"));
    assert_eq!(entry.aliases, ["ada@work.example"]);
    assert!(entry.contact.vip);
}

#[test]
fn contact_attachments_received_only_newest_first_limited() {
    let s = store();
    let a = account(&s, ME);
    let old = with_files(
        received(a, "r1", "t1", "Ada <ada@x.example>", T0),
        vec![attachment("2", "old.pdf", 1)],
    );
    let new = with_files(
        received(a, "r2", "t2", "Ada <ada@work.example>", T0 + DAY),
        vec![
            attachment("2", "new.pdf", 2),
            attachment("3", "new2.pdf", 3),
        ],
    );
    let mine = with_files(
        sent_to(a, "s1", "t1", "ada@x.example", T0 + 2 * DAY),
        vec![attachment("2", "mine.pdf", 4)],
    );
    apply(&s, a, vec![old, new, mine]);
    s.merge_contacts("ada@x.example", "ada@work.example")
        .unwrap();
    let files = s
        .contact_attachments(AccountScope::All, "ada@x.example", 10)
        .unwrap();
    let names: Vec<&str> = files.iter().map(|f| f.filename.as_str()).collect();
    assert_eq!(names, ["new.pdf", "new2.pdf", "old.pdf"]);
    assert_eq!(files[0].thread_id, ThreadId::new("t2"));
    assert_eq!(files[0].message_id, MessageId::new("r2"));
    assert_eq!(files[0].account_id, a);
    assert_eq!(files[0].date, Timestamp(T0 + DAY));
    assert_eq!(
        s.contact_attachments(AccountScope::All, "ada@x.example", 2)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn people_context_resolves_aliases_and_caps() {
    let s = store();
    let mut m = meta("ada@x.example");
    m.display_name = Some("Ada".into());
    m.notes = "n".repeat(5_000);
    s.put_contact_meta(&m).unwrap();
    s.merge_contacts("ada@x.example", "ada@work.example")
        .unwrap();
    let out = s
        .people_context(
            &[
                "ada@work.example".into(),
                "ADA@x.example".into(),
                "nobody@x".into(),
            ],
            PERSON_CONTEXT_MAX_TOTAL,
        )
        .unwrap();
    assert_eq!(out.len(), 1, "one person, once");
    assert_eq!(out[0].email, "ada@x.example");
    assert!(out[0].chars() <= rumomail_core::contacts::PERSON_CONTEXT_MAX_PER);
}

#[test]
fn put_meta_queues_no_outbox_mutation() {
    let s = store();
    let a = account(&s, ME);
    apply(
        &s,
        a,
        vec![received(a, "r1", "t1", "Ada <ada@x.example>", T0)],
    );
    let mut m = meta("ada@x.example");
    m.notes = "x".into();
    s.put_contact_meta(&m).unwrap();
    s.set_suggestions_hidden("ada@x.example", true).unwrap();
    s.merge_contacts("ada@x.example", "ada@work.example")
        .unwrap();
    s.unmerge_contact("ada@work.example").unwrap();
    s.delete_contact_meta("ada@x.example").unwrap();
    assert!(s.list_mutations(AccountScope::All).unwrap().is_empty());
}

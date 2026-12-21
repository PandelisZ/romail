//! SQLite rows of the performance budget (ARCHITECTURE.md section 6) on a
//! seeded two-account, 100k-message database in a temp directory.
//!
//! `cargo bench -p rumomail-store` (set `RUMOMAIL_BENCH_MESSAGES` for a
//! different size). Budgets: label page (100 rows) <= 2 ms, `count_threads`
//! <= 1 ms, thread open <= 16 ms, search page <= 30 ms, optimistic local
//! mutation <= 3 ms.

use std::hint::black_box;
use std::time::{Duration, Instant};

use criterion::{Criterion, criterion_group, criterion_main};
use rumomail_core::backend::RemoteLabel;
use rumomail_core::ids::{AccountId, LabelId, ThreadId, ThreadKey};
use rumomail_core::model::{LabelKind, NewAccount};
use rumomail_core::mutation::{LabelDelta, Mutation};
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadCursor, ThreadQuery};
use rumomail_core::shared::SharedLabelSpec;
use rumomail_core::store::{MailStore, RemoteBatch};
use rumomail_core::time::Timestamp;
use rumomail_store::SqliteStore;
use rumomail_store::testkit::{self, COMMON_WORD, MailboxSpec, RARE_WORD, TYPICAL_WORD};

struct Fixture {
    _dir: tempfile::TempDir,
    store: SqliteStore,
    big: AccountId,
    small: AccountId,
}

fn fixture() -> Fixture {
    let total: usize = rumomail_core::config::env::var_result("RUMOMAIL_BENCH_MESSAGES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100_000);
    let dir = tempfile::tempdir().expect("temp dir");
    let store = SqliteStore::open(dir.path().join("bench.db")).expect("open");
    let mut accounts = Vec::new();
    let started = Instant::now();
    for (i, share) in [(0usize, 70usize), (1, 30)] {
        let account = store
            .insert_account(&NewAccount {
                connection: Default::default(),
                email: format!("bench{i}@example.com"),
                display_name: "Bench".into(),
            })
            .expect("account")
            .id;
        let mut labels: Vec<RemoteLabel> = [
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
        .map(|id| (id.to_string(), id.to_string(), LabelKind::System))
        .chain((1..=12).map(|n| {
            (
                format!("Label_{n}"),
                format!("Project {n}"),
                LabelKind::User,
            )
        }))
        .map(|(id, name, kind)| RemoteLabel {
            id: LabelId::new(id),
            name,
            kind,
            color: None,
            show_in_sidebar: true,
        })
        .collect();
        labels.sort_by(|a, b| a.id.cmp(&b.id));
        store.replace_labels(account, &labels).expect("labels");
        let spec = MailboxSpec::new(42 + i as u64, total * share / 100);
        testkit::seed_mailbox(&store, account, &spec).expect("seed");
        accounts.push(account);
    }
    let seed_time = started.elapsed();
    store.optimize().expect("optimize");
    let stats = store.stats().expect("stats");
    eprintln!(
        "seeded {} messages / {} threads / {} bodies in {:.1?} ({:.0} msg/s), db {:.1} MiB",
        stats.messages,
        stats.threads,
        stats.bodies,
        seed_time,
        stats.messages as f64 / seed_time.as_secs_f64(),
        stats.db_bytes as f64 / (1024.0 * 1024.0)
    );
    for (name, query) in [
        (
            "inbox (one)",
            ThreadQuery::inbox(AccountScope::One(accounts[0])),
        ),
        ("inbox (all)", ThreadQuery::inbox(AccountScope::All)),
        (
            "all mail (all)",
            ThreadQuery::new(AccountScope::All, MailboxView::label("ROMAIL_ALL")),
        ),
        ("search common", search(AccountScope::All, COMMON_WORD)),
        ("search typical", search(AccountScope::All, TYPICAL_WORD)),
        ("search rare", search(AccountScope::All, RARE_WORD)),
    ] {
        eprintln!(
            "  {name}: {} threads",
            store.count_threads(&query).expect("count")
        );
    }
    Fixture {
        _dir: dir,
        store,
        big: accounts[0],
        small: accounts[1],
    }
}

fn search(scope: AccountScope, text: &str) -> ThreadQuery {
    ThreadQuery::new(scope, MailboxView::Search(text.to_owned()))
}

/// The cursor after walking `pages` pages of 100.
fn cursor_after(store: &SqliteStore, query: &ThreadQuery, pages: usize) -> ThreadCursor {
    let mut request = PageRequest::top(100);
    let mut cursor = None;
    for _ in 0..pages {
        let page = store.list_threads(query, &request).expect("page");
        cursor = page.next.clone();
        request = PageRequest::after(cursor.clone().expect("enough rows"), 100);
    }
    cursor.expect("at least one page")
}

fn benches(c: &mut Criterion) {
    let f = fixture();
    let store = &f.store;
    let inbox_one = ThreadQuery::inbox(AccountScope::One(f.big));
    let inbox_all = ThreadQuery::inbox(AccountScope::All);
    let all_mail = ThreadQuery::new(AccountScope::All, MailboxView::label("ROMAIL_ALL"));

    let mut list = c.benchmark_group("list");
    list.bench_function("inbox_first_page_100/one_account", |b| {
        b.iter(|| {
            store
                .list_threads(black_box(&inbox_one), &PageRequest::top(100))
                .unwrap()
        })
    });
    list.bench_function("inbox_first_page_100/unified", |b| {
        b.iter(|| {
            store
                .list_threads(black_box(&inbox_all), &PageRequest::top(100))
                .unwrap()
        })
    });
    let second = cursor_after(store, &inbox_one, 1);
    list.bench_function("inbox_next_page_100/one_account", |b| {
        b.iter(|| {
            store
                .list_threads(&inbox_one, &PageRequest::after(second.clone(), 100))
                .unwrap()
        })
    });
    // Deep keyset paging: page 201 on the full-size database.
    let deep_pages = ((store.count_threads(&all_mail).unwrap() / 100) as usize)
        .saturating_sub(2)
        .clamp(1, 200);
    let deep = cursor_after(store, &all_mail, deep_pages);
    list.bench_function("all_mail_deep_page_keyset/unified", |b| {
        b.iter(|| {
            store
                .list_threads(&all_mail, &PageRequest::after(deep.clone(), 100))
                .unwrap()
        })
    });
    let deep_offset = (deep_pages as u64) * 100;
    list.bench_function("all_mail_deep_page_offset/unified", |b| {
        b.iter(|| {
            store
                .list_threads(&all_mail, &PageRequest::offset(deep_offset, 100))
                .unwrap()
        })
    });
    list.bench_function("count_threads/inbox_unified", |b| {
        b.iter(|| store.count_threads(black_box(&inbox_all)).unwrap())
    });
    list.bench_function("list_labels_with_counts", |b| {
        b.iter(|| store.list_labels(black_box(f.big)).unwrap())
    });
    let visible: Vec<ThreadKey> = store
        .list_threads(&inbox_one, &PageRequest::top(50))
        .unwrap()
        .threads
        .into_iter()
        .map(|t| t.key)
        .collect();
    list.bench_function("refresh_50_visible_summaries", |b| {
        b.iter(|| store.get_thread_summaries(black_box(&visible)).unwrap())
    });
    // A shared label linked to a (differently named) label in each account.
    let shared = store
        .create_shared_label(&SharedLabelSpec {
            name: "Shared bench".into(),
            color: None,
        })
        .expect("shared label");
    store
        .link_shared_label(shared.id, f.big, &LabelId::new("Label_3"))
        .expect("link");
    store
        .link_shared_label(shared.id, f.small, &LabelId::new("Label_7"))
        .expect("link");
    let shared_view = ThreadQuery::new(AccountScope::All, MailboxView::shared(shared.id));
    eprintln!(
        "  shared label: {} threads",
        store.count_threads(&shared_view).expect("count")
    );
    list.bench_function("shared_label_first_page_100/unified", |b| {
        b.iter(|| {
            store
                .list_threads(black_box(&shared_view), &PageRequest::top(100))
                .unwrap()
        })
    });
    let shared_second = cursor_after(store, &shared_view, 3);
    list.bench_function("shared_label_page_4_keyset/unified", |b| {
        b.iter(|| {
            store
                .list_threads(
                    &shared_view,
                    &PageRequest::after(shared_second.clone(), 100),
                )
                .unwrap()
        })
    });
    list.bench_function("count_threads/shared_label", |b| {
        b.iter(|| store.count_threads(black_box(&shared_view)).unwrap())
    });
    list.bench_function("list_shared_labels_with_counts", |b| {
        b.iter(|| store.list_shared_labels().unwrap())
    });
    list.finish();

    // Startup path: open the existing database (pragmas, migration check),
    // open a reader and fetch the first unified inbox page.
    let db_path = store.path().expect("file database").to_path_buf();
    let mut cold = c.benchmark_group("startup");
    cold.bench_function("open_database_and_first_inbox_page", |b| {
        b.iter(|| {
            let fresh = SqliteStore::open(&db_path).unwrap();
            let accounts = fresh.list_accounts().unwrap();
            let page = fresh
                .list_threads(&inbox_all, &PageRequest::top(100))
                .unwrap();
            (accounts, page)
        })
    });
    cold.finish();

    let mut open = c.benchmark_group("thread_open");
    // The longest thread on the first inbox pages, and a typical one.
    let candidates = store
        .list_threads(&inbox_all, &PageRequest::top(500))
        .unwrap()
        .threads;
    let longest = candidates
        .iter()
        .max_by_key(|t| t.message_count)
        .unwrap()
        .key
        .clone();
    let typical = candidates[0].key.clone();
    eprintln!(
        "  thread_open: longest has {} messages",
        store.get_thread(&longest).unwrap().unwrap().messages.len()
    );
    open.bench_function("get_thread/newest_inbox_thread", |b| {
        b.iter(|| store.get_thread(black_box(&typical)).unwrap().unwrap())
    });
    open.bench_function("get_thread/8_messages_with_bodies", |b| {
        b.iter(|| store.get_thread(black_box(&longest)).unwrap().unwrap())
    });
    open.finish();

    let mut find = c.benchmark_group("search");
    let cases = [
        ("rare_word", RARE_WORD.to_owned()),
        ("typical_word", TYPICAL_WORD.to_owned()),
        ("typical_prefix", TYPICAL_WORD[..4].to_owned()),
        ("two_words", format!("{TYPICAL_WORD} budget")),
        ("phrase", "\"project update\"".to_owned()),
        ("from_person", "from:person17".to_owned()),
        ("from_and_word", format!("from:person17 {TYPICAL_WORD}")),
        ("subject_and_flags", "subject:invoice is:unread".to_owned()),
        (
            "word_in_label_with_date",
            format!("{TYPICAL_WORD} label:project-3 after:2024/01/01"),
        ),
        (
            "is_unread_has_attachment",
            "is:unread has:attachment".to_owned(),
        ),
        ("label_and_unread", "label:project-3 is:unread".to_owned()),
        (
            "shared_label_and_unread",
            "label:shared-bench is:unread".to_owned(),
        ),
        ("shared_label_only", "label:shared-bench".to_owned()),
        ("filename", "filename:pdf in:inbox".to_owned()),
        ("worst_case_common_word", COMMON_WORD.to_owned()),
        // P2: what search-as-you-type sends first. One and two letters and
        // very common words match most of the mailbox.
        ("one_letter_most_mail", "w".to_owned()),
        ("one_letter", "p".to_owned()),
        ("two_letters_most_mail", "pe".to_owned()),
        ("two_letters_common", "th".to_owned()),
        ("two_letters_typical", "do".to_owned()),
        ("two_letters_rare", "zy".to_owned()),
        ("two_short_words", "w p".to_owned()),
        ("common_long_prefix", "person".to_owned()),
        ("common_word_and_letter", format!("{COMMON_WORD} m")),
        ("from_one_letter", "from:p".to_owned()),
        ("one_letter_in_inbox", "w in:inbox".to_owned()),
        ("one_letter_unread", "w is:unread".to_owned()),
    ];
    for (name, text) in &cases {
        let query = search(AccountScope::All, text);
        let hits = store.count_threads(&query).unwrap();
        eprintln!("  search {name} ({text:?}): {hits} threads");
        find.bench_function(format!("first_page_100/{name}"), |b| {
            b.iter(|| {
                store
                    .list_threads(black_box(&query), &PageRequest::top(100))
                    .unwrap()
            })
        });
    }
    let typical_query = search(AccountScope::All, TYPICAL_WORD);
    let third = cursor_after(
        store,
        &typical_query,
        2.min(((store.count_threads(&typical_query).unwrap() / 100) as usize).saturating_sub(1))
            .max(1),
    );
    find.bench_function("page_3_keyset/typical_word", |b| {
        b.iter(|| {
            store
                .list_threads(&typical_query, &PageRequest::after(third.clone(), 100))
                .unwrap()
        })
    });
    find.bench_function("count/typical_word", |b| {
        b.iter(|| store.count_threads(black_box(&typical_query)).unwrap())
    });
    find.finish();

    let mut write = c.benchmark_group("write");
    write.measurement_time(Duration::from_secs(3));
    // Archive then unarchive the same thread: every iteration is a real
    // membership change (two transactions, two outbox rows).
    let target = vec![ThreadId::new(candidates[1].key.thread_id.as_str())];
    let target_account = candidates[1].key.account_id;
    write.bench_function("local_mutation/archive_then_unarchive", |b| {
        b.iter(|| {
            for (add, remove) in [(&[][..], &["INBOX"][..]), (&["INBOX"][..], &[][..])] {
                let mutation = Mutation::ModifyThreads {
                    thread_ids: target.clone(),
                    delta: LabelDelta::new(add, remove),
                };
                let done = store
                    .apply_local_mutation(target_account, &mutation, Timestamp(0))
                    .unwrap();
                store.complete_mutation(done.mutation_id).unwrap();
            }
        })
    });
    // An incremental sync delivering one new thread per transaction.
    let incoming = testkit::synthetic_threads(f.small, &MailboxSpec::new(9_999, 40_000));
    let mut next = incoming.into_iter();
    write.bench_function("apply_remote_batch/one_new_thread", |b| {
        b.iter(|| {
            let thread = next
                .next()
                .expect("enough synthetic threads for the measurement");
            store
                .apply_remote_batch(
                    f.small,
                    &RemoteBatch {
                        threads: vec![thread],
                        ..RemoteBatch::default()
                    },
                )
                .unwrap()
        })
    });
    write.finish();
}

criterion_group! {
    name = store;
    config = Criterion::default()
        .sample_size(50)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2));
    targets = benches
}
criterion_main!(store);

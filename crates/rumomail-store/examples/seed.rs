//! Seed a database with synthetic mail, for profiling queries by hand and
//! for trying the app against a large cache:
//!
//! `cargo run --release -p rumomail-store --example seed -- /tmp/romail.db 100000`

use rumomail_core::model::NewAccount;
use rumomail_core::store::MailStore;
use rumomail_store::SqliteStore;
use rumomail_store::testkit::{self, MailboxSpec};

fn main() -> rumomail_core::Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: seed <database file> [messages]");
        std::process::exit(2);
    };
    let total: usize = args.next().and_then(|n| n.parse().ok()).unwrap_or(100_000);
    let store = SqliteStore::open(&path)?;
    for (i, share) in [(0usize, 70usize), (1, 30)] {
        let email = format!("seed{i}@example.com");
        let account = match store.find_account_by_email(&email)? {
            Some(account) => account,
            None => store.insert_account(&NewAccount {
                connection: Default::default(),
                email,
                display_name: "Seed".into(),
            })?,
        };
        let spec = MailboxSpec::new(42 + i as u64, total * share / 100);
        testkit::seed_mailbox(&store, account.id, &spec)?;
    }
    store.optimize()?;
    let stats = store.stats()?;
    println!(
        "{path}: {} messages, {} threads, {} bodies, {:.1} MiB",
        stats.messages,
        stats.threads,
        stats.bodies,
        stats.db_bytes as f64 / (1024.0 * 1024.0)
    );
    Ok(())
}

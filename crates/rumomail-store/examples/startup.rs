//! Time the store's share of a cold start in a fresh process: open the
//! database, read the accounts, fetch the first unified inbox page.
//!
//! `cargo run --release -p rumomail-store --example startup -- /tmp/romail.db [--warm]`
//!
//! `--warm` opens the first reader on a second thread while the caller does
//! other work, the way the app does (`SqliteStore::warm_reader`). Run it a
//! few times: the first run after the file was written also pays for the
//! operating system reading it from disk.

use std::time::Instant;

use rumomail_core::query::{AccountScope, PageRequest, ThreadQuery};
use rumomail_core::store::MailStore;
use rumomail_store::SqliteStore;

fn main() -> rumomail_core::Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: startup <database file> [--warm]");
        std::process::exit(2);
    };
    let warm = args.next().as_deref() == Some("--warm");
    let ms = |from: Instant| from.elapsed().as_secs_f64() * 1000.0;

    let start = Instant::now();
    let store = std::sync::Arc::new(SqliteStore::open(&path)?);
    let opened = ms(start);

    let warming = warm.then(|| {
        let store = store.clone();
        std::thread::spawn(move || store.warm_reader())
    });
    if let Some(handle) = warming {
        // The app builds its window here; the reader is ready long before.
        handle.join().expect("warm-up thread")?;
    }

    let step = Instant::now();
    let accounts = store.list_accounts()?;
    let listed = ms(step);

    let step = Instant::now();
    let inbox = ThreadQuery::inbox(AccountScope::All);
    let page = store.list_threads(&inbox, &PageRequest::top(100))?;
    let first_page = ms(step);

    let step = Instant::now();
    let again = store.list_threads(&inbox, &PageRequest::top(100))?;
    let second_page = ms(step);

    println!(
        "open {opened:.3} ms | accounts ({}) {listed:.3} ms | first page ({} rows) \
         {first_page:.3} ms | same page again ({} rows) {second_page:.3} ms | total to first \
         page {:.3} ms{}",
        accounts.len(),
        page.threads.len(),
        again.threads.len(),
        opened + listed + first_page,
        if warm {
            " (reader warmed off-thread, not counted)"
        } else {
            ""
        }
    );
    Ok(())
}

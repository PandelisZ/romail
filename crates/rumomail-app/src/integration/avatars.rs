//! Real avatars in the app (`rumomail-avatars`, ARCHITECTURE.md 21.4).
//!
//! * The app: [`DefaultResolver`] on `Paths::avatar_cache_dir()` with the
//!   production sources (Contacts in a bundle that declares it, remote
//!   lookups as `[avatars]` says: on by default). Opening it only starts its
//!   two threads; the disk cache is read on the resolver thread.
//! * `--demo`: no network at all. A [`rumomail_avatars::fake::demo_resolver`]
//!   that draws pictures for the demo correspondents (they are `.example`
//!   addresses with no real Gravatar or BIMI record), answering after a
//!   short delay so the late swap shows; installed once the demo mail has
//!   arrived, because the addresses come from it.
//! * Own accounts are told to the resolver whenever accounts change, so the
//!   user's own picture (Contacts "me" card, a chosen picture) is used.

use super::backend::Backend;
use crate::state::{AppState, MailboxEvent};
use crate::ui::components::avatar as avatar_store;
use gpui::{App, AppContext as _};
use rumomail_avatars::resolver::{DefaultResolver, ResolverOptions};
use rumomail_avatars::{AvatarResolver, fake};
use rumomail_core::query::{AccountScope, PageRequest, ThreadQuery};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// How long the demo resolver waits before answering (the late swap).
const DEMO_DELAY: Duration = Duration::from_millis(250);
/// Conversations whose correspondents get demo pictures.
const DEMO_THREADS: u32 = 600;

/// Install the resolver for this launch. Call once the window is up.
pub fn install(backend: Arc<Backend>, cx: &mut App) {
    if backend.demo.is_some() {
        install_demo(backend, cx);
        return;
    }
    let config = backend.config();
    match DefaultResolver::with_options(
        &config.paths.avatar_cache_dir(),
        config.avatars.clone(),
        ResolverOptions::production(None),
    ) {
        Ok(resolver) => {
            avatar_store::install(cx, Arc::new(resolver));
            follow_accounts(cx);
            // Settings > General > Sender pictures.
            crate::ui::settings::prefs::on_config_changed(cx, |config, cx| {
                avatar_store::set_config(cx, config.avatars.clone());
            });
        }
        Err(error) => tracing::warn!(%error, "avatars: the resolver could not start"),
    }
}

/// "Clear saved pictures": empty the resolver's disk and memory caches
/// (off the UI thread) and drop the textures, so pictures are looked up
/// again.
pub fn clear(cx: &mut App) {
    use crate::ui::components::toast::{self, Toast};
    let Some(resolver) = avatar_store::resolver(cx) else {
        toast::show(Toast::new("No pictures are saved"), cx);
        return;
    };
    cx.spawn(async move |cx| {
        let cleared = resolver.clone();
        let result = cx.background_spawn(async move { cleared.clear() }).await;
        cx.update(|cx| match result {
            Ok(()) => {
                // Reinstalling drops every texture made from the old cache.
                avatar_store::install(cx, resolver);
                cx.refresh_windows();
                toast::show(Toast::success("Saved pictures cleared"), cx);
            }
            Err(error) => {
                toast::show(
                    Toast::error(format!("Could not clear pictures: {error}")),
                    cx,
                );
            }
        });
    })
    .detach();
}

/// Tell the resolver which addresses are the user's own, now and whenever
/// the accounts change.
fn follow_accounts(cx: &mut App) {
    let mailbox = AppState::mailbox(cx);
    let tell = |cx: &mut App| {
        let Some(resolver) = avatar_store::resolver(cx) else {
            return;
        };
        let emails: Vec<String> = AppState::mailbox(cx)
            .read(cx)
            .accounts()
            .iter()
            .map(|account| account.email.clone())
            .collect();
        cx.background_spawn(async move { resolver.set_own_accounts(emails) })
            .detach();
    };
    tell(cx);
    cx.subscribe(&mailbox, move |_, event, cx| {
        if matches!(event, MailboxEvent::AccountsChanged) {
            tell(cx);
        }
    })
    .detach();
}

/// The demo's correspondents, read from the demo cache (blocking).
pub fn demo_addresses(store: &dyn rumomail_core::store::MailStore) -> Vec<String> {
    let mut emails = BTreeSet::new();
    if let Ok(accounts) = store.list_accounts() {
        emails.extend(accounts.into_iter().map(|a| a.email));
    }
    let all_mail = ThreadQuery::new(
        AccountScope::All,
        rumomail_core::query::MailboxView::Label(rumomail_core::LabelId::new(
            rumomail_core::system_labels::ALL_MAIL,
        )),
    );
    for view in [ThreadQuery::inbox(AccountScope::All), all_mail] {
        if let Ok(page) = store.list_threads(&view, &PageRequest::top(DEMO_THREADS)) {
            for thread in page.threads {
                emails.extend(thread.participants.into_iter().map(|p| p.email));
            }
        }
    }
    emails.into_iter().filter(|e| !e.is_empty()).collect()
}

fn install_demo(backend: Arc<Backend>, cx: &mut App) {
    cx.spawn(async move |cx| {
        let resolver = cx
            .background_spawn(async move {
                // The demo cache fills during the first sync (bounded wait).
                for _ in 0..300 {
                    if backend.is_settled() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                let emails = demo_addresses(backend.store.as_ref());
                let refs: Vec<&str> = emails.iter().map(String::as_str).collect();
                fake::demo_resolver(&refs, Some(DEMO_DELAY))
            })
            .await;
        cx.update(|cx| {
            avatar_store::install(cx, Arc::new(resolver) as Arc<dyn AvatarResolver>);
            cx.refresh_windows();
        });
    })
    .detach();
}

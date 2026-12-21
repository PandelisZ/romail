//! What the palette remembers between openings: the threads opened most
//! recently and the commands run most recently. In memory only.

use crate::state::{AppState, Mailbox, MailboxEvent};
use gpui::{App, AppContext as _, Context, Entity, Global, Subscription};
use rumomail_core::ThreadKey;
use std::collections::VecDeque;

/// How many recent threads are kept (the palette shows fewer).
pub const MAX_THREADS: usize = 12;
/// How many recent commands are kept.
pub const MAX_COMMANDS: usize = 5;

pub struct Recents {
    threads: VecDeque<ThreadKey>,
    /// Action names (`rumomail::Archive`), newest first.
    commands: VecDeque<&'static str>,
    _subscription: Subscription,
}

struct GlobalRecents(Entity<Recents>);
impl Global for GlobalRecents {}

impl Recents {
    fn new(mailbox: &Entity<Mailbox>, cx: &mut Context<Self>) -> Self {
        let subscription = cx.subscribe(mailbox, |this, mailbox, event: &MailboxEvent, cx| {
            if matches!(event, MailboxEvent::OpenThreadChanged)
                && let Some(key) = mailbox.read(cx).open_thread().cloned()
            {
                this.note_thread(key);
            }
        });
        let mut this = Self {
            threads: VecDeque::new(),
            commands: VecDeque::new(),
            _subscription: subscription,
        };
        if let Some(key) = mailbox.read(cx).open_thread().cloned() {
            this.note_thread(key);
        }
        this
    }

    pub fn note_thread(&mut self, key: ThreadKey) {
        self.threads.retain(|existing| existing != &key);
        self.threads.push_front(key);
        self.threads.truncate(MAX_THREADS);
    }

    pub fn note_command(&mut self, action_name: &'static str) {
        self.commands.retain(|existing| *existing != action_name);
        self.commands.push_front(action_name);
        self.commands.truncate(MAX_COMMANDS);
    }

    /// Most recently opened first.
    pub fn threads(&self) -> impl Iterator<Item = &ThreadKey> {
        self.threads.iter()
    }

    /// Most recently run first.
    pub fn commands(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.commands.iter().copied()
    }
}

/// Start recording (idempotent). Requires `AppState`. Called by the palette
/// when it first opens; call it at start-up so threads opened before that
/// are remembered too.
pub fn init(cx: &mut App) -> Entity<Recents> {
    if let Some(existing) = cx.try_global::<GlobalRecents>() {
        return existing.0.clone();
    }
    let mailbox = AppState::mailbox(cx);
    let recents = cx.new(|cx| Recents::new(&mailbox, cx));
    cx.set_global(GlobalRecents(recents.clone()));
    recents
}

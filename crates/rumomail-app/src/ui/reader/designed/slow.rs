//! Mail **too slow to lay out** as designed.
//!
//! litehtml's table layout is exponential in the nesting depth, so a few
//! kilobytes of deeply nested tables can keep it busy for hours (and, while
//! it holds the process-wide layout engine, every other mail waits). Each
//! layout therefore has a budget ([`rumomail_html::Budget`]):
//!
//! * **With the thread** ([`super::prelay`]): [`PRELAY_BUDGET`] for all its
//!   messages together, so opening a conversation never waits long on
//!   layout. A message that does not fit is left to the layout on demand.
//! * **On demand** ([`on_demand_budget`]): two seconds (more for very large
//!   mail, whose layout is slow but linear), and mail nesting tables deeper
//!   than [`rumomail_html::MAX_TABLE_DEPTH`] is not tried at all.
//! * A message that runs past it is shown readable with a one-line note,
//!   remembered for the session and saved (`ui-state.json`,
//!   [`SAVED_MAX`] at most) so the next launch does not spend the budget on
//!   it again. "Show designed anyway" (the note, or the toolbar's Designed
//!   switch) lays it out once more with [`FORCED_BUDGET`] and no depth
//!   limit.
//! * When the engine stays held past the wait (it should not: a layout
//!   stops at its deadline), the message is readable for now and tried
//!   again after [`BUSY_RETRY`], a few times.

use super::{LoadedThread, Reader};
use crate::theme::{Theme, space, text};
use crate::ui::a11y;
use crate::ui::components::{Button, Icon, IconName};
use gpui::{
    AnyElement, App, Context, InteractiveElement as _, IntoElement, ParentElement, Styled, div, px,
};
use rumomail_core::{AccountId, MessageId};
use rumomail_html::Budget;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// Laying out with the thread, all its messages together.
pub const PRELAY_BUDGET: Duration = Duration::from_millis(300);
/// "Show designed anyway": the user asked, so it may take longer, and
/// deep mail is tried too.
pub const FORCED_BUDGET: Budget = Budget {
    run: Duration::from_secs(10),
    max_depth: None,
    ..Budget::DEFAULT
};
/// Messages remembered as too slow across launches.
pub const SAVED_MAX: usize = 200;
/// A message that found the engine busy is tried again after this, up to
/// [`BUSY_RETRIES`] times a session.
pub const BUSY_RETRY: Duration = Duration::from_secs(2);
const BUSY_RETRIES: u8 = 3;

/// The budget of a layout on demand of an HTML document `bytes` long:
/// [`Budget::DEFAULT`], plus a second per MiB (a 4 MiB mail lays out in
/// about a second on Apple silicon: slow, but not stuck).
pub fn on_demand_budget(bytes: usize, forced: bool) -> Budget {
    if forced {
        return FORCED_BUDGET;
    }
    let extra = Duration::from_secs_f64(bytes as f64 / (1024. * 1024.));
    Budget {
        run: Budget::DEFAULT.run + extra,
        ..Budget::DEFAULT
    }
}

/// How a message is remembered (message ids are unique per account only).
pub fn key(account: AccountId, message: &MessageId) -> String {
    format!("{account}/{message}")
}

/// What the reader knows about slow layouts. Kept across conversations
/// (unlike the rest of [`super::DesignedState`]), for the session.
#[derive(Default)]
pub(in crate::ui::reader) struct SlowLayouts {
    /// Too slow: shown readable with the note ([`key`]s; this session's and
    /// the saved ones).
    keys: HashSet<String>,
    /// [`SlowLayouts::keys`] was read from the saved state.
    loaded: bool,
    /// "Show designed anyway": laid out with [`FORCED_BUDGET`].
    forced: HashSet<String>,
    /// Times a message found the engine busy.
    busy: HashMap<String, u8>,
}

impl SlowLayouts {
    /// Read the saved messages, once.
    pub(super) fn load(&mut self, cx: &App) {
        if !self.loaded {
            self.loaded = true;
            self.keys
                .extend(crate::persist::get(cx).slow_layouts.iter().cloned());
        }
    }

    pub(super) fn contains(&self, key: &str) -> bool {
        self.keys.contains(key)
    }

    pub(super) fn forced(&self, key: &str) -> bool {
        self.forced.contains(key)
    }

    /// The messages not laid out with the thread.
    pub(super) fn skipped(&self) -> HashSet<String> {
        self.keys.clone()
    }
}

impl Reader {
    fn message_key(thread: &LoadedThread, index: usize) -> Option<String> {
        let entry = thread.detail.messages.get(index)?;
        Some(key(entry.message.account_id, &entry.message.id))
    }

    /// Whether message `index` was too slow to lay out (this session or
    /// an earlier one), so it is shown readable.
    pub fn designed_too_slow(&self, index: usize) -> bool {
        self.thread
            .as_deref()
            .and_then(|thread| Self::message_key(thread, index))
            .is_some_and(|key| self.designed.slow.contains(&key))
    }

    /// `message` ran past its budget: readable from now on, here and after
    /// a relaunch.
    pub(super) fn designed_too_slow_now(
        &mut self,
        account: AccountId,
        message: &MessageId,
        error: &rumomail_html::Error,
        cx: &mut Context<Self>,
    ) {
        tracing::warn!(%error, "a message was too slow to lay out as designed; shown readable");
        let key = key(account, message);
        self.designed.slow.forced.remove(&key);
        self.designed.slow.keys.insert(key.clone());
        self.designed.failed.insert(message.clone());
        crate::persist::update(cx, |state| {
            state.slow_layouts.retain(|saved| *saved != key);
            state.slow_layouts.push(key);
            let over = state.slow_layouts.len().saturating_sub(SAVED_MAX);
            state.slow_layouts.drain(..over);
        });
        cx.notify();
    }

    /// The engine was busy past the wait: `message` is readable for now and
    /// tried again shortly (a few times).
    pub(super) fn designed_engine_busy(
        &mut self,
        account: AccountId,
        message: &MessageId,
        cx: &mut Context<Self>,
    ) {
        let key = key(account, message);
        let tries = self.designed.slow.busy.entry(key).or_default();
        *tries += 1;
        let retry = *tries <= BUSY_RETRIES;
        tracing::warn!(
            retry,
            "the layout engine was busy; a message is shown readable for now"
        );
        self.designed.failed.insert(message.clone());
        cx.notify();
        if !retry {
            return;
        }
        let message = message.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(BUSY_RETRY).await;
            this.update(cx, |this, cx| {
                if this.designed.failed.remove(&message) {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// "Show designed anyway" on message `index`: forget that it was too
    /// slow and lay it out again with [`FORCED_BUDGET`].
    pub fn show_designed_anyway(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(thread) = self.thread.clone() else {
            return;
        };
        let (Some(key), Some(entry)) = (
            Self::message_key(&thread, index),
            thread.detail.messages.get(index),
        ) else {
            return;
        };
        self.force_designed(key, cx);
        self.designed.failed.remove(&entry.message.id);
        self.designed.choice.insert(entry.message.id.clone(), true);
        self.message_cursor = index;
        cx.notify();
    }

    /// Lay `key` out with [`FORCED_BUDGET`] from now on (this session) and
    /// no longer remember it as too slow.
    pub(super) fn force_designed(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.designed.slow.keys.remove(&key) {
            return;
        }
        crate::persist::update(cx, |state| state.slow_layouts.retain(|saved| *saved != key));
        self.designed.slow.forced.insert(key);
    }

    /// The note on a message shown readable because its layout was too
    /// slow, with "Show designed anyway". Only when it would otherwise be
    /// shown as designed.
    pub(in crate::ui::reader) fn render_slow_note(
        &self,
        thread: &LoadedThread,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let display = thread.messages.get(index)?;
        let entry = thread.detail.messages.get(index)?;
        let key = Self::message_key(thread, index)?;
        let wanted = self
            .designed
            .choice
            .get(&entry.message.id)
            .copied()
            .unwrap_or(self.designed.by_default);
        if display.html.is_none() || !wanted || !self.designed.slow.contains(&key) {
            return None;
        }
        let theme = Theme::get(cx);
        Some(
            div()
                .debug_selector(move || format!("message-slow-layout-{index}"))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(space::S1_5)
                .text_size(text::XS)
                .text_color(theme.text_faint)
                .child(
                    Icon::new(IconName::Info)
                        .size(px(12.))
                        .color(theme.text_faint),
                )
                .child(a11y::text(
                    ("message-slow-layout", index),
                    "This email's layout was too slow, so it's shown as text.",
                ))
                .child(
                    div()
                        .debug_selector(move || format!("message-show-designed-anyway-{index}"))
                        .child(
                            Button::new(
                                ("message-show-designed-anyway", index),
                                "Show designed anyway",
                            )
                            .small()
                            .ghost()
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.show_designed_anyway(index, cx);
                                },
                            )),
                        ),
                )
                .into_any_element(),
        )
    }

    /// What laying out with the thread leaves out: the messages known to be
    /// too slow.
    pub(super) fn prelay_skipped(&mut self, cx: &App) -> HashSet<String> {
        self.designed.slow.load(cx);
        self.designed.slow.skipped()
    }
}

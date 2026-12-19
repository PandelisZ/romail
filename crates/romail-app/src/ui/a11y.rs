//! Accessibility: how Romail describes itself to VoiceOver and other
//! assistive clients.
//!
//! GPUI builds an AccessKit tree from the elements of a frame and hands it to
//! the macOS adapter, which serves `NSAccessibility`. An element is in that
//! tree only when it has **both** an id and a role; plain strings are not.
//! This module is the small vocabulary the views use so that they agree on
//! roles:
//!
//! * [`Accessible::a11y`] — give a `div` an id, a role and a name;
//! * [`Accessible::a11y_text`] / [`text`] — a piece of static text;
//! * [`Accessible::a11y_heading`] — a heading with a level;
//! * [`live`] — mark an element as a live region (its name is spoken when it
//!   appears or changes): toasts use it;
//! * [`announce`] — speak a sentence that has no element of its own (new
//!   mail). [`Announcer`] is the view that carries it.
//!
//! Cost when no assistive client is attached: GPUI skips node building
//! entirely (`Window::is_a11y_active` is false), so what remains is the
//! `SharedString` clones for the names. Names that need formatting per row
//! are therefore prepared with the row (see `thread_list::row`) or behind
//! `window.is_a11y_active()`.
//!
//! Ids matter: the id path of a node must be unique in a frame (GPUI panics
//! on a duplicate in debug builds while a client is attached, and drops the
//! second node in release builds) and stable across frames.

use gpui::{
    App, AppContext as _, Context, Div, ElementId, Entity, Global, IntoElement, Render, Role,
    SharedString, Stateful, StatefulInteractiveElement, Task, Text, Window, accesskit, div,
    prelude::*,
};
use std::time::Duration;

/// Shorthands on a bare `div()`.
pub trait Accessible {
    /// An element with a role and an accessible name.
    fn a11y(
        self,
        id: impl Into<ElementId>,
        role: Role,
        label: impl Into<SharedString>,
    ) -> Stateful<Div>;
    /// Static text whose visible string is drawn by the caller's children.
    fn a11y_text(self, id: impl Into<ElementId>, text: impl Into<SharedString>) -> Stateful<Div>;
    /// A heading (`level` 1 is the title of a pane or dialog).
    fn a11y_heading(
        self,
        id: impl Into<ElementId>,
        level: usize,
        text: impl Into<SharedString>,
    ) -> Stateful<Div>;
}

impl Accessible for Div {
    fn a11y(
        self,
        id: impl Into<ElementId>,
        role: Role,
        label: impl Into<SharedString>,
    ) -> Stateful<Div> {
        self.id(id).role(role).aria_label(label)
    }

    fn a11y_text(self, id: impl Into<ElementId>, text: impl Into<SharedString>) -> Stateful<Div> {
        self.a11y(id, Role::Label, text)
    }

    fn a11y_heading(
        self,
        id: impl Into<ElementId>,
        level: usize,
        text: impl Into<SharedString>,
    ) -> Stateful<Div> {
        self.a11y(id, Role::Heading, text).aria_level(level)
    }
}

/// A string that is drawn and also read: the accessible form of
/// `.child("…")`. `id` must be unique among the siblings under the nearest
/// ancestor with an id.
pub fn text(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Text {
    Text::new(id.into(), text.into())
}

/// Make `element` a live region: assistive technology speaks its name when
/// it appears and whenever the name changes. The element needs a role and an
/// `aria_label`. `assertive` interrupts what is being spoken (errors).
pub fn live<E: StatefulInteractiveElement>(element: E, assertive: bool) -> E {
    element.a11y_synthetic_children(move |builder| {
        builder.parent_node().set_live(if assertive {
            accesskit::Live::Assertive
        } else {
            accesskit::Live::Polite
        });
    })
}

/// How long a spoken sentence stays in the tree. Long enough for the
/// adapter to have delivered it, short enough not to be found again as
/// stale text by someone exploring the window.
const ANNOUNCEMENT_LIFETIME: Duration = Duration::from_secs(8);

/// The invisible live region behind [`announce`]. One per application; the
/// shell draws it.
pub struct Announcer {
    sequence: u64,
    current: Option<(SharedString, bool)>,
    last: Option<SharedString>,
    _clear: Option<Task<()>>,
}

struct GlobalAnnouncer(Entity<Announcer>);
impl Global for GlobalAnnouncer {}

impl Announcer {
    /// Create the announcer and make it the target of [`announce`].
    pub fn install(cx: &mut App) -> Entity<Announcer> {
        let announcer = cx.new(|_| Announcer {
            sequence: 0,
            current: None,
            last: None,
            _clear: None,
        });
        cx.set_global(GlobalAnnouncer(announcer.clone()));
        announcer
    }

    fn say(&mut self, text: SharedString, assertive: bool, cx: &mut Context<Self>) {
        // A new node every time, so the same sentence is spoken again.
        self.sequence += 1;
        self.last = Some(text.clone());
        self.current = Some((text, assertive));
        let sequence = self.sequence;
        self._clear = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ANNOUNCEMENT_LIFETIME).await;
            this.update(cx, |this, cx| {
                if this.sequence == sequence {
                    this.current = None;
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// The sentence in the live region right now.
    pub fn current(&self) -> Option<&SharedString> {
        self.current.as_ref().map(|(text, _)| text)
    }

    /// The most recent sentence, also after it left the tree.
    pub fn last(&self) -> Option<&SharedString> {
        self.last.as_ref()
    }
}

impl Render for Announcer {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        // No size and no paint: it exists for the accessibility tree only.
        div()
            .absolute()
            .size_0()
            .children(self.current.as_ref().map(|(text, assertive)| {
                live(
                    div().a11y(
                        ("announcement", self.sequence as usize),
                        Role::Status,
                        text.clone(),
                    ),
                    *assertive,
                )
            }))
    }
}

/// Have assistive technology speak `text` (politely: after what it is
/// saying). Does nothing visible, and nothing at all when no announcer is
/// installed. Never pass secrets: one-time codes are announced as "copied",
/// not by value.
pub fn announce(text: impl Into<SharedString>, cx: &mut App) {
    say(text.into(), false, cx);
}

/// Like [`announce`], interrupting current speech. For failures.
pub fn announce_now(text: impl Into<SharedString>, cx: &mut App) {
    say(text.into(), true, cx);
}

fn say(text: SharedString, assertive: bool, cx: &mut App) {
    let Some(announcer) = cx.try_global::<GlobalAnnouncer>().map(|g| g.0.clone()) else {
        return;
    };
    announcer.update(cx, |announcer, cx| announcer.say(text, assertive, cx));
}

/// The announcer installed by the shell, for tests.
pub fn announcer(cx: &App) -> Option<Entity<Announcer>> {
    cx.try_global::<GlobalAnnouncer>().map(|g| g.0.clone())
}

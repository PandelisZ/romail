//! The component kit. Owner: design. Usage guide: `crates/rumomail-app/UI_GUIDE.md`.
//!
//! Everything here is a stateless builder (`#[derive(IntoElement)]` +
//! `RenderOnce`) styled from [`crate::theme::Theme`], except the three
//! stateful pieces: [`toast::ToastStack`], [`split::SplitState`] and
//! [`perf::PerfMonitor`]. The text field lives in [`crate::ui::text_input`].
//!
//! | Need | Use |
//! |---|---|
//! | Push button | [`Button`] (`primary`/`secondary`/`ghost`/`danger`) |
//! | Toolbar icon | [`IconButton`] |
//! | Selectable row | [`ListRow`] |
//! | Person bubble | [`Avatar`] |
//! | Count / status pill | [`Badge`], label pill: [`Chip`] |
//! | Shortcut label | [`KeyHint`] |
//! | Hold-⌘ shortcut badges on a hand-built control | [`shortcut_hints::badge`] |
//! | Hover hint | [`tooltip::text`] / `.tooltip(..)` on `Button`/`IconButton` |
//! | Floating glass panel, card, well | [`glass::panel`], [`glass::card`], [`glass::well`] |
//! | Empty list / first-run message with a picture | [`EmptyState`] |
//! | Feature callout (picture, title, text, action) | [`Callout`] |
//! | Dialog | [`modal::modal_layer`] + [`ModalFrame`] |
//! | Menu / picker | [`modal::popover`] + [`modal::popover_panel`] |
//! | **(Round 4)** Right-click menu at the pointer | [`ContextMenu`] + [`MenuItem`] |
//! | Transient message | [`toast::show`] |
//! | Scrolling column | [`ScrollArea`], or [`scroll::scrollbar`] next to a list |
//! | Resizable panes | [`SplitPane`] |
//! | **(Round 4)** Springs, tweens, idle fades, effects, flourishes | [`motion`] |

pub mod avatar;
pub mod badge;
pub mod button;
pub mod context_menu;
pub mod empty_state;
pub mod glass;
pub mod icon;
pub mod key_hint;
pub mod list_row;
pub mod modal;
pub mod motion;
pub mod perf;
pub mod scroll;
pub mod shortcut_hints;
pub mod split;
pub mod toast;
pub mod toolbar_overflow;
pub mod tooltip;

pub use avatar::Avatar;
pub use badge::{Badge, BadgeTone, Chip};
pub use button::{Button, ButtonSize, ButtonStyle, IconButton};
pub use context_menu::{ContextMenu, MenuItem};
pub use empty_state::{Callout, EmptyState};
pub use icon::{Icon, IconName};
pub use key_hint::KeyHint;
pub use list_row::ListRow;
pub use modal::{ModalFrame, ModalPlacement};
pub use scroll::ScrollArea;
pub use split::{FixedSide, SplitPane, SplitState};
pub use toast::{Toast, ToastTone};

use gpui::{App, ClickEvent, Window};

/// Click callback shared by the interactive components.
pub type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

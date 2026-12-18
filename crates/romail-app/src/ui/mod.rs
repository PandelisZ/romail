//! Views. One module per pane/overlay; see `ARCHITECTURE.md` ("romail-app
//! module ownership") for who owns which file.
//!
//! Present today (foundation): [`shell`] (three-pane layout and focus
//! routing) and [`thread_list`] (virtualised list with keyboard navigation,
//! running on placeholder data). The remaining modules are added by their
//! owners: `components/`, `sidebar`, `reader`, `composer`, `text_input`,
//! `command_palette`, `search`, `settings`, `onboarding`, `ai_panel`, `help`.

pub mod shell;
pub mod thread_list;

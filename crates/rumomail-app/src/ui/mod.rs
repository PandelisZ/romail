//! Views. See `UI_GUIDE.md` for how the pieces fit together.
//!
//! | Module            | What                                   | Owner          |
//! |-------------------|----------------------------------------|----------------|
//! | `shell`           | root view, layout, focus, overlays     | shell          |
//! | `chrome`          | each pane's top row as the title bar   | shell          |
//! | `components`      | the reusable kit                       | shell          |
//! | `a11y`            | roles, names and announcements         | shell          |
//! | `text_input`      | single- and multi-line text editing    | shell          |
//! | `sidebar`         | accounts, mailboxes, labels            | accounts       |
//! | `thread_list`     | virtualised conversation list          | thread list    |
//! | `reader`          | conversation view                      | reader         |
//! | `composer`        | writing mail                           | composer       |
//! | `contact_sheet`   | one person's CRM record (any pane)     | contacts       |
//! | `command_palette` | `cmd-k`                                | palette        |
//! | `quick_prompt`    | `cmd-p`: search or ask the assistant   | AI             |
//! | `search`          | `/`                                    | search         |
//! | `ai_panel`        | `cmd-j`                                | AI             |
//! | `learn`           | activity log, heartbeat, suggestions   | AI             |
//! | `settings`, `onboarding`, `accounts` | settings and sign-in | accounts      |
//! | `help`            | `?`                                    | keymap         |

pub mod a11y;
pub mod accounts;
pub mod ai_panel;
pub mod assistant_setup;
pub mod block;
pub mod canvas;
pub mod channels;
pub mod chrome;
pub mod command_palette;
pub mod components;
pub mod composer;
pub mod contact_menu;
pub mod contact_sheet;
pub mod help;
pub mod learn;
pub mod onboarding;
pub mod quick_prompt;
pub mod reader;
pub mod search;
pub mod settings;
pub mod shell;
pub mod sidebar;
pub mod text_input;
pub mod thread_list;

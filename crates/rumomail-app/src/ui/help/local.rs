//! Shortcuts that belong to one overlay or panel rather than to the global
//! keymap in `keymap.rs`: token completion in search, moving through triage
//! suggestions in the AI panel, accepting or discarding an AI suggestion in
//! the composer.
//!
//! They are real GPUI bindings, registered once by [`ensure_bound`] (every
//! view that relies on them calls it from its constructor), and they are
//! listed by the `?` overlay next to the default keymap, so the reference
//! cannot drift from what the keys do.
//!
//! Also here: [`with_shell`], the one way these modules reach the shell
//! (opening an overlay, moving focus) without the shell having to know them.

use crate::keymap::{OpenSelected, SelectNext, SelectPrev};
use crate::ui::shell::Shell;
use gpui::{App, Context, Global, KeyBinding, Window, actions};

actions!(
    rumomail_local,
    [
        /// `tab` in search: complete the operator or value being typed.
        CompleteToken,
        /// `cmd-enter` in search: also ask Gmail (server-side search) now.
        SearchServer,
        /// `alt-enter`: keep the AI suggestion in the composer.
        AcceptSuggestion,
        /// `cmd-alt-r` in the composer: rewrite the selection with AI.
        RewriteSelection,
        /// `enter` in the quick prompt: search, ask or open (`ui::quick_prompt`).
        PromptSubmit,
        /// `cmd-enter` in the quick prompt: show the results in the list.
        PromptShowAll,
        /// `cmd-.` in the quick prompt: stop the assistant.
        PromptStop,
    ]
);

/// Key contexts set by the views in these modules.
pub mod context {
    pub const SEARCH_BAR: &str = "SearchBar";
    /// The composer wrapped with AI assistance (`ai_panel::compose`).
    pub const AI_ASSIST: &str = "AiAssist";
    /// The quick prompt (`cmd-p`).
    pub const QUICK_PROMPT: &str = "QuickPrompt";
    /// The quick prompt's result rows, when they have the keyboard.
    pub const QUICK_PROMPT_RESULTS: &str = "QuickPromptResults";
}

/// One overlay-local shortcut, for the help overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalShortcut {
    pub keys: &'static str,
    pub title: &'static str,
    /// Heading in the help overlay.
    pub group: &'static str,
}

pub const GROUP_SEARCH: &str = "In search";
pub const GROUP_PALETTE: &str = "In the command palette";
pub const GROUP_AI_PANEL: &str = "In the AI panel";
pub const GROUP_AI_COMPOSER: &str = "AI in the composer";
pub const GROUP_QUICK_PROMPT: &str = "In the quick prompt";

/// Every overlay-local shortcut. Rows whose keys are handled by an existing
/// global action in a narrower place (for example `escape`) are listed too,
/// because the user-visible behaviour differs there.
pub fn local_shortcuts() -> Vec<LocalShortcut> {
    let row = |keys, title, group| LocalShortcut { keys, title, group };
    vec![
        row(
            "enter",
            "Open the result, or show all results",
            GROUP_SEARCH,
        ),
        row("tab", "Complete operator or value", GROUP_SEARCH),
        row("cmd-enter", "Search on the server now", GROUP_SEARCH),
        row(
            "cmd-shift-k",
            "Describe the search in words (AI)",
            GROUP_SEARCH,
        ),
        row("escape", "Close and keep the previous view", GROUP_SEARCH),
        row(">", "Commands only", GROUP_PALETTE),
        row("#", "Labels only", GROUP_PALETTE),
        row("@", "Accounts only", GROUP_PALETTE),
        row(
            "enter",
            "Ask, or apply the selected suggestion",
            GROUP_AI_PANEL,
        ),
        row("down", "Next triage suggestion", GROUP_AI_PANEL),
        row("up", "Previous triage suggestion", GROUP_AI_PANEL),
        row("shift-enter", "Open the suggested thread", GROUP_AI_PANEL),
        row("escape", "Stop the running request", GROUP_AI_PANEL),
        row("alt-enter", "Keep the suggestion", GROUP_AI_COMPOSER),
        row("cmd-shift-r", "Write the reply again", GROUP_AI_COMPOSER),
        row(
            "alt-cmd-r",
            "Rewrite selection (then 1–6)",
            GROUP_AI_COMPOSER,
        ),
        row(
            "escape",
            "Stop, or discard the suggestion",
            GROUP_AI_COMPOSER,
        ),
        row(
            "enter",
            "Search, ask the assistant, or open the result",
            GROUP_QUICK_PROMPT,
        ),
        row("shift-enter", "New line", GROUP_QUICK_PROMPT),
        row("cmd-enter", "Show all in the list", GROUP_QUICK_PROMPT),
        row(
            "up",
            "Earlier prompt (in an empty field)",
            GROUP_QUICK_PROMPT,
        ),
        row("down", "To the results", GROUP_QUICK_PROMPT),
        row("j", "Next result", GROUP_QUICK_PROMPT),
        row("k", "Previous result", GROUP_QUICK_PROMPT),
        row("cmd-.", "Stop the assistant", GROUP_QUICK_PROMPT),
        row("escape", "Stop, or close", GROUP_QUICK_PROMPT),
    ]
}

/// The bindings behind [`local_shortcuts`] that are not already covered by a
/// default binding.
pub fn key_bindings() -> Vec<KeyBinding> {
    // A predicate ending in `> TextInput` matches at the depth of the text
    // field, so these win over the field's own `tab` / `enter` (same depth,
    // bound later).
    let search_field = Some("SearchBar > TextInput");
    let ai_field = Some("AiPanel > TextInput");
    let assist = Some(context::AI_ASSIST);
    let prompt_field = Some("QuickPrompt > TextInput");
    let prompt = Some(context::QUICK_PROMPT);
    let results = Some(context::QUICK_PROMPT_RESULTS);
    vec![
        KeyBinding::new("tab", CompleteToken, search_field),
        KeyBinding::new("cmd-enter", SearchServer, search_field),
        KeyBinding::new("down", SelectNext, ai_field),
        KeyBinding::new("up", SelectPrev, ai_field),
        KeyBinding::new("shift-enter", OpenSelected, ai_field),
        KeyBinding::new("alt-enter", AcceptSuggestion, assist),
        KeyBinding::new("alt-cmd-r", RewriteSelection, assist),
        KeyBinding::new("enter", PromptSubmit, prompt_field),
        KeyBinding::new("cmd-enter", PromptShowAll, prompt),
        KeyBinding::new("cmd-.", PromptStop, prompt),
        KeyBinding::new("j", SelectNext, results),
        KeyBinding::new("k", SelectPrev, results),
    ]
}

struct Bound;
impl Global for Bound {}

/// Register [`key_bindings`] once per app. Cheap to call again.
pub fn ensure_bound(cx: &mut App) {
    if cx.has_global::<Bound>() {
        return;
    }
    cx.set_global(Bound);
    crate::keymap::bind_local_keys(cx, key_bindings());
}

/// Run `f` on the window's [`Shell`] after the current dispatch has finished
/// (so it is safe from inside any view's handler). Does nothing when the
/// window's root is not a shell (a view mounted on its own in a test).
pub fn with_shell(
    window: &mut Window,
    cx: &mut App,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>) + 'static,
) {
    window.defer(cx, move |window, cx| {
        if let Some(Some(shell)) = window.root::<Shell>() {
            shell.update(cx, |shell, cx| f(shell, window, cx));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_local_binding_is_documented() {
        let documented: Vec<&str> = local_shortcuts().iter().map(|s| s.keys).collect();
        for binding in key_bindings() {
            let keys = binding
                .keystrokes()
                .iter()
                .map(|k| k.unparse(gpui::OperatingSystem::Mac))
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                documented.contains(&keys.as_str()),
                "`{keys}` is bound but not listed in the help overlay"
            );
        }
    }

    #[test]
    fn local_shortcuts_have_titles_and_groups() {
        for shortcut in local_shortcuts() {
            assert!(!shortcut.keys.is_empty());
            assert!(!shortcut.title.is_empty());
            assert!(!shortcut.group.is_empty());
        }
    }
}

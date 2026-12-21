//! Keyboard shortcut customisation: the persisted overrides and the pure
//! rules (keystroke syntax, conflicts) the settings screen, the help overlay
//! and the command palette share.
//!
//! * Every bindable action has a stable **action id**: its GPUI action name
//!   (`"rumomail::Archive"`), which is what `keymap::default_shortcuts()` in
//!   `rumomail-app` exposes per entry.
//! * `[keymap]` in `config.toml` ([`KeymapOverrides`]) maps an action id to
//!   the keystrokes that replace **all** of its default bindings; an empty
//!   list unbinds the action. Unknown ids are kept (a newer build may know
//!   them) and ignored.
//! * The app builds the effective keymap with [`effective_bindings`], checks
//!   it with [`find_conflicts`] before saving a change, rebinds GPUI
//!   (`cx.clear_key_bindings()` + `cx.bind_keys(..)`), and feeds the same
//!   list to the help overlay and the palette, so they always show the keys
//!   that actually work.
//!
//! Keystroke syntax is GPUI's: modifiers `cmd`, `ctrl`, `alt`, `shift`, `fn`
//! joined to a key with `-`; a sequence is space-separated (`"g i"`).

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `[keymap]` in `config.toml`.
///
/// Action ids written by Romail 0.2.x (`"romail::Archive"`, the actions'
/// namespace before the rename) are read as the same action under its
/// current id (`"rumomail::Archive"`), so a user's shortcuts survive the
/// update; the next save writes the current ids.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct KeymapOverrides {
    /// Action id -> keystrokes (normalised with [`normalize_keys`]).
    pub bindings: BTreeMap<String, Vec<String>>,
}

/// Namespace of the action ids before the rename to RumoMail.
pub const LEGACY_ACTION_NAMESPACE: &str = "romail::";
/// Namespace of the action ids.
pub const ACTION_NAMESPACE: &str = "rumomail::";

/// The current id of an action id read from `config.toml`.
pub fn current_action_id(id: &str) -> String {
    match id.strip_prefix(LEGACY_ACTION_NAMESPACE) {
        Some(rest) => format!("{ACTION_NAMESPACE}{rest}"),
        None => id.to_owned(),
    }
}

impl<'de> Deserialize<'de> for KeymapOverrides {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let raw = BTreeMap::<String, Vec<String>>::deserialize(deserializer)?;
        let mut bindings = BTreeMap::new();
        // Current ids first, so one written by RumoMail wins over a legacy
        // entry for the same action.
        let (legacy, current): (Vec<_>, Vec<_>) = raw
            .into_iter()
            .partition(|(id, _)| id.starts_with(LEGACY_ACTION_NAMESPACE));
        for (id, keys) in current.into_iter().chain(legacy) {
            bindings.entry(current_action_id(&id)).or_insert(keys);
        }
        Ok(KeymapOverrides { bindings })
    }
}

impl KeymapOverrides {
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// Replace the keys of `action` (empty = unbind).
    pub fn set(&mut self, action: &str, keys: Vec<String>) {
        self.bindings.insert(action.to_owned(), keys);
    }

    /// Back to the default keys for `action`. Returns whether there was an
    /// override.
    pub fn reset(&mut self, action: &str) -> bool {
        self.bindings.remove(action).is_some()
    }

    pub fn get(&self, action: &str) -> Option<&[String]> {
        self.bindings.get(action).map(Vec::as_slice)
    }
}

/// One binding: an action bound to keys in a key context.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BindingSpec {
    /// Stable action id (`"rumomail::Archive"`).
    pub action: String,
    /// Normalised keystrokes (`"cmd-shift-a"`, `"g i"`).
    pub keys: String,
    /// GPUI key-context predicate (`"MailNav"`, `"ThreadList || Reader"`);
    /// `None` = anywhere.
    pub context: Option<String>,
}

const MODIFIERS: [&str; 5] = ["ctrl", "alt", "shift", "cmd", "fn"];
const NAMED_KEYS: [&str; 30] = [
    "enter",
    "escape",
    "tab",
    "space",
    "backspace",
    "delete",
    "up",
    "down",
    "left",
    "right",
    "home",
    "end",
    "pageup",
    "pagedown",
    "f1",
    "f2",
    "f3",
    "f4",
    "f5",
    "f6",
    "f7",
    "f8",
    "f9",
    "f10",
    "f11",
    "f12",
    "insert",
    "menu",
    "capslock",
    "f13",
];
/// Longest key sequence accepted.
pub const MAX_SEQUENCE: usize = 3;

/// Validate and canonicalise user-entered keystrokes: lower-case, modifiers
/// in the order `ctrl-alt-shift-cmd-fn`, single spaces between the strokes
/// of a sequence. `Error::Invalid` (user-presentable) otherwise.
pub fn normalize_keys(input: &str) -> Result<String> {
    let strokes: Vec<&str> = input.split_whitespace().collect();
    if strokes.is_empty() {
        return Err(Error::Invalid("Press the keys for this shortcut.".into()));
    }
    if strokes.len() > MAX_SEQUENCE {
        return Err(Error::Invalid(format!(
            "A shortcut can be at most {MAX_SEQUENCE} keys in a row."
        )));
    }
    let mut out = Vec::with_capacity(strokes.len());
    for stroke in strokes {
        out.push(normalize_stroke(stroke)?);
    }
    Ok(out.join(" "))
}

fn normalize_stroke(stroke: &str) -> Result<String> {
    let lower = stroke.to_lowercase();
    // The key itself may be "-": "cmd--" or just "-".
    let (mods_part, key) = if lower == "-" {
        ("", "-")
    } else if let Some(mods) = lower.strip_suffix("--") {
        (mods, "-")
    } else {
        match lower.rsplit_once('-') {
            Some((mods, key)) => (mods, key),
            None => ("", lower.as_str()),
        }
    };
    let bad = || Error::Invalid(format!("\"{stroke}\" is not a key combination."));
    let mut present = [false; MODIFIERS.len()];
    for m in mods_part.split('-').filter(|m| !m.is_empty()) {
        let ix = MODIFIERS
            .iter()
            .position(|known| *known == m)
            .ok_or_else(bad)?;
        if std::mem::replace(&mut present[ix], true) {
            return Err(bad());
        }
    }
    let single_char = key.chars().count() == 1 && !key.chars().any(char::is_control);
    if !(single_char || NAMED_KEYS.contains(&key)) || MODIFIERS.contains(&key) {
        return Err(bad());
    }
    let mut out = String::new();
    for (ix, m) in MODIFIERS.iter().enumerate() {
        if present[ix] {
            out.push_str(m);
            out.push('-');
        }
    }
    out.push_str(key);
    Ok(out)
}

/// Whether a stroke would be typed into a text field: a printable key with
/// no `cmd`/`ctrl`/`alt`/`fn` (shift alone still types).
fn stroke_types_text(stroke: &str) -> bool {
    let key = if stroke == "-" || stroke.ends_with("--") {
        "-"
    } else {
        stroke.rsplit('-').next().unwrap_or(stroke)
    };
    let mods = &stroke[..stroke.len() - key.len()];
    let printable = key.chars().count() == 1 || key == "space";
    printable
        && !["cmd-", "ctrl-", "alt-", "fn-"]
            .iter()
            .any(|m| mods.contains(m))
}

/// Check that `keys` may be bound in `context`. A binding that is active
/// everywhere (`None`) or inside text fields must not start with a key that
/// types text, or the user could no longer type that character: such keys
/// are only allowed in the mail-navigation contexts (`MailNav`, `ThreadList`,
/// `Reader`, `Sidebar`), where no text field has focus.
pub fn validate_binding(keys: &str, context: Option<&str>) -> Result<()> {
    let first = keys.split(' ').next().unwrap_or("");
    let text_free = context.is_some_and(|c| {
        idents(Some(c)).iter().all(|i| {
            matches!(
                *i,
                "MailNav" | "ThreadList" | "Reader" | "Sidebar" | "Modal" | "Canvas"
            )
        })
    });
    if stroke_types_text(first) && !text_free {
        return Err(Error::Invalid(format!(
            "\"{keys}\" would stop you typing that character. Add cmd or ctrl."
        )));
    }
    Ok(())
}

/// The effective keymap: `defaults` with every action that has an override
/// rebound to the override's keys, in the context of its first default
/// binding. Overrides whose keys fail [`normalize_keys`] or
/// [`validate_binding`] are skipped (the default stays), so a hand-edited
/// config can never make the app unusable.
pub fn effective_bindings(
    defaults: &[BindingSpec],
    overrides: &KeymapOverrides,
) -> Vec<BindingSpec> {
    let mut out = Vec::with_capacity(defaults.len());
    let mut emitted: Vec<&str> = Vec::new();
    for spec in defaults {
        let Some(keys) = overrides.get(&spec.action) else {
            out.push(spec.clone());
            continue;
        };
        if emitted.contains(&spec.action.as_str()) {
            continue;
        }
        let valid: Option<Vec<String>> = keys
            .iter()
            .map(|k| {
                normalize_keys(k)
                    .ok()
                    .filter(|k| validate_binding(k, spec.context.as_deref()).is_ok())
            })
            .collect();
        match valid {
            Some(keys) => {
                emitted.push(&spec.action);
                out.extend(keys.into_iter().map(|keys| BindingSpec {
                    action: spec.action.clone(),
                    keys,
                    context: spec.context.clone(),
                }));
            }
            None => out.push(spec.clone()),
        }
    }
    out
}

/// How two bindings collide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    /// Same keys in the same (or an overlapping) context: only one of the
    /// two actions can ever run. Blocks saving.
    Same,
    /// One binding's keys are the beginning of the other's sequence in an
    /// overlapping context (`g` and `g i`): the shorter one would only fire
    /// after a delay. Blocks saving.
    Prefix,
    /// Same keys, but one context is more specific than the other (a pane
    /// inside `MailNav`, or anything versus "anywhere"): the specific one
    /// wins there. Allowed; shown as a note.
    Shadows,
}

impl ConflictKind {
    pub fn blocks(self) -> bool {
        !matches!(self, ConflictKind::Shadows)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyConflict {
    pub kind: ConflictKind,
    /// Indices into the slice given to [`find_conflicts`], `first < second`.
    pub first: usize,
    pub second: usize,
}

/// Panes nested inside the `MailNav` context (round 4: the Canvas block
/// list, which never contains a text field while it has focus).
const MAIL_NAV_CHILDREN: [&str; 4] = ["ThreadList", "Reader", "Sidebar", "Canvas"];

fn idents(context: Option<&str>) -> Vec<&str> {
    context
        .map(|c| {
            c.split("||")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

#[derive(PartialEq)]
enum Overlap {
    None,
    Same,
    Nested,
}

fn overlap(a: Option<&str>, b: Option<&str>) -> Overlap {
    match (a, b) {
        (None, None) => Overlap::Same,
        (None, Some(_)) | (Some(_), None) => Overlap::Nested,
        (Some(_), Some(_)) => {
            let (ia, ib) = (idents(a), idents(b));
            if ia.iter().any(|i| ib.contains(i)) {
                return Overlap::Same;
            }
            let nested = |outer: &[&str], inner: &[&str]| {
                outer.contains(&"MailNav") && inner.iter().any(|i| MAIL_NAV_CHILDREN.contains(i))
            };
            if nested(&ia, &ib) || nested(&ib, &ia) {
                Overlap::Nested
            } else {
                Overlap::None
            }
        }
    }
}

/// All collisions in a keymap. Two bindings of the **same action** never
/// conflict (aliases such as `j` and `down`). Predicates beyond `A || B`
/// (`&&`, `!`, `>`) are compared as opaque identifiers.
pub fn find_conflicts(bindings: &[BindingSpec]) -> Vec<KeyConflict> {
    let mut out = Vec::new();
    for (i, a) in bindings.iter().enumerate() {
        for (j, b) in bindings.iter().enumerate().skip(i + 1) {
            if a.action == b.action {
                continue;
            }
            let over = overlap(a.context.as_deref(), b.context.as_deref());
            if over == Overlap::None {
                continue;
            }
            let is_prefix = |short: &str, long: &str| {
                long.len() > short.len()
                    && long.starts_with(short)
                    && long.as_bytes()[short.len()] == b' '
            };
            let kind = if a.keys == b.keys {
                if over == Overlap::Same {
                    ConflictKind::Same
                } else {
                    ConflictKind::Shadows
                }
            } else if is_prefix(&a.keys, &b.keys) || is_prefix(&b.keys, &a.keys) {
                ConflictKind::Prefix
            } else {
                continue;
            };
            out.push(KeyConflict {
                kind,
                first: i,
                second: j,
            });
        }
    }
    out
}

/// The conflicts that binding `keys` to `action` in `context` would create
/// against `bindings` (the current effective keymap), ignoring the action's
/// own bindings. Indices refer to `bindings`.
pub fn conflicts_with(
    bindings: &[BindingSpec],
    action: &str,
    keys: &str,
    context: Option<&str>,
) -> Vec<(ConflictKind, usize)> {
    let mut all: Vec<BindingSpec> = bindings.to_vec();
    all.push(BindingSpec {
        action: action.to_owned(),
        keys: keys.to_owned(),
        context: context.map(str::to_owned),
    });
    let candidate = all.len() - 1;
    find_conflicts(&all)
        .into_iter()
        .filter(|c| c.second == candidate)
        .map(|c| (c.kind, c.first))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_saved_by_romail_0_2_keep_working() {
        let text = r#"
"romail::Archive" = ["y"]
"romail::Trash" = []
"rumomail::Reply" = ["shift-r"]
"romail::Reply" = ["x"]
"#;
        let overrides: KeymapOverrides = toml::from_str(text).unwrap();
        assert_eq!(
            overrides.get("rumomail::Archive"),
            Some(&["y".to_owned()][..])
        );
        assert_eq!(overrides.get("rumomail::Trash"), Some(&[][..]));
        // The entry under the current id wins.
        assert_eq!(
            overrides.get("rumomail::Reply"),
            Some(&["shift-r".to_owned()][..])
        );
        assert!(
            overrides
                .bindings
                .keys()
                .all(|id| id.starts_with(ACTION_NAMESPACE))
        );
        let saved = toml::to_string(&overrides).unwrap();
        assert!(!saved.contains("\"romail::"), "{saved}");
    }

    fn spec(action: &str, keys: &str, context: Option<&str>) -> BindingSpec {
        BindingSpec {
            action: action.into(),
            keys: keys.into(),
            context: context.map(Into::into),
        }
    }

    #[test]
    fn keystrokes_are_canonicalised() {
        for (input, expected) in [
            ("Cmd-Shift-A", "shift-cmd-a"),
            ("shift-cmd-a", "shift-cmd-a"),
            ("  g   i ", "g i"),
            ("cmd-ENTER", "cmd-enter"),
            ("#", "#"),
            ("-", "-"),
            ("cmd--", "cmd--"),
            ("ctrl-alt-shift-cmd-fn-f5", "ctrl-alt-shift-cmd-fn-f5"),
            ("é", "é"),
        ] {
            assert_eq!(normalize_keys(input).unwrap(), expected, "{input}");
        }
        for bad in [
            "",
            "   ",
            "cmd",
            "cmd-",
            "cmd-cmd-a",
            "hyper-a",
            "cmd-enterr",
            "a b c d",
            "shift",
        ] {
            assert!(normalize_keys(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn typing_keys_cannot_be_bound_globally() {
        assert!(validate_binding("e", Some("ThreadList || Reader")).is_ok());
        assert!(validate_binding("g i", Some("MailNav")).is_ok());
        assert!(validate_binding("shift-u", Some("MailNav")).is_ok());
        assert!(validate_binding("e", None).is_err());
        assert!(validate_binding("shift-e", None).is_err());
        assert!(validate_binding("space", Some("Composer")).is_err());
        assert!(validate_binding("e", Some("MailNav || Composer")).is_err());
        assert!(validate_binding("-", None).is_err());
        assert!(validate_binding("cmd-e", None).is_ok());
        assert!(validate_binding("cmd--", None).is_ok());
        assert!(validate_binding("escape", None).is_ok());
        assert!(validate_binding("f5", None).is_ok());
        assert!(validate_binding("cmd-b", Some("Composer")).is_ok());
    }

    #[test]
    fn overrides_replace_all_default_keys_of_an_action() {
        let defaults = vec![
            spec("rumomail::Next", "j", Some("MailNav")),
            spec("rumomail::Next", "down", Some("MailNav")),
            spec("rumomail::Archive", "e", Some("ThreadList || Reader")),
            spec("rumomail::Quit", "cmd-q", None),
        ];
        let mut overrides = KeymapOverrides::default();
        assert_eq!(effective_bindings(&defaults, &overrides), defaults);

        overrides.set("rumomail::Next", vec!["N".into(), "ctrl-n".into()]);
        overrides.set("rumomail::Archive", vec![]);
        overrides.set("rumomail::Unknown", vec!["x".into()]);
        // Invalid: a bare letter everywhere. The default survives.
        overrides.set("rumomail::Quit", vec!["q".into()]);
        let effective = effective_bindings(&defaults, &overrides);
        assert_eq!(
            effective,
            vec![
                spec("rumomail::Next", "n", Some("MailNav")),
                spec("rumomail::Next", "ctrl-n", Some("MailNav")),
                spec("rumomail::Quit", "cmd-q", None),
            ]
        );
        assert!(overrides.reset("rumomail::Archive"));
        assert!(!overrides.reset("rumomail::Archive"));
        assert_eq!(effective_bindings(&defaults, &overrides).len(), 4);

        // TOML shape: a plain table of arrays.
        let toml = toml::to_string(&overrides).unwrap();
        assert!(
            toml.contains("\"rumomail::Next\" = [\"N\", \"ctrl-n\"]"),
            "{toml}"
        );
        assert_eq!(toml::from_str::<KeymapOverrides>(&toml).unwrap(), overrides);
    }

    #[test]
    fn conflicts() {
        let map = vec![
            spec("Next", "j", Some("MailNav")),                 // 0
            spec("Next", "down", Some("MailNav")),              // 1
            spec("Archive", "e", Some("ThreadList || Reader")), // 2
            spec("GoInbox", "g i", Some("MailNav")),            // 3
            spec("Send", "cmd-enter", Some("Composer")),        // 4
            spec("Approve", "cmd-enter", Some("Modal")),        // 5
            spec("Palette", "cmd-k", None),                     // 6
        ];
        assert_eq!(find_conflicts(&map), vec![], "the base map is clean");

        // Same keys, same context.
        assert_eq!(
            conflicts_with(&map, "Star", "e", Some("Reader")),
            vec![(ConflictKind::Same, 2)]
        );
        // Same keys in a pane nested in MailNav: allowed, reported as a note.
        assert_eq!(
            conflicts_with(&map, "Star", "j", Some("ThreadList")),
            vec![(ConflictKind::Shadows, 0)]
        );
        // A prefix of an existing sequence.
        assert_eq!(
            conflicts_with(&map, "Grow", "g", Some("Sidebar")),
            vec![(ConflictKind::Prefix, 3)]
        );
        assert_eq!(
            conflicts_with(&map, "GoX", "g i x", Some("MailNav")),
            vec![(ConflictKind::Prefix, 3)]
        );
        // "g" is not a prefix of "gi" style keys or of unrelated ones.
        assert_eq!(conflicts_with(&map, "X", "g", Some("Composer")), vec![]);
        // Global versus specific is a shadow; global versus global blocks.
        assert_eq!(
            conflicts_with(&map, "Other", "cmd-enter", None),
            vec![(ConflictKind::Shadows, 4), (ConflictKind::Shadows, 5)]
        );
        assert_eq!(
            conflicts_with(&map, "Other", "cmd-k", None),
            vec![(ConflictKind::Same, 6)]
        );
        // Unrelated contexts do not collide; an action never collides with
        // itself.
        assert_eq!(conflicts_with(&map, "Bold", "e", Some("Composer")), vec![]);
        assert_eq!(conflicts_with(&map, "Next", "j", Some("MailNav")), vec![]);
        assert!(ConflictKind::Same.blocks() && ConflictKind::Prefix.blocks());
        assert!(!ConflictKind::Shadows.blocks());
    }
}

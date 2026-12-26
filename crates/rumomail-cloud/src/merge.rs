//! Merging two edits of one item, field by field.

use serde_json::{Map, Value};

/// How far into an item its fields are merged one by one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    /// Levels of objects to look into; what is below is replaced as a whole.
    pub depth: usize,
    /// Values are filings: one the user made beats one the sorter made.
    pub user_first: bool,
}

/// `local` and `remote` were both made from `base`. A field changed on one
/// side has that side's value; changed on both, it keeps the local one.
///
/// Without a `base` (this device meets the item for the first time) the
/// remote value of a field wins, and fields only one side has are kept.
pub fn merge(base: Option<&Value>, local: &Value, remote: &Value, rule: Rule) -> Value {
    if local == remote || base == Some(local) {
        return remote.clone();
    }
    if base == Some(remote) {
        return local.clone();
    }
    if let (Value::Object(l), Value::Object(r), true) = (local, remote, rule.depth > 0) {
        let base = base.map(|b| b.as_object().cloned().unwrap_or_default());
        return Value::Object(merge_fields(base.as_ref(), l, r, rule));
    }
    let local_wins = match (rule.user_first, by_user(local), by_user(remote)) {
        (true, true, false) => true,
        (true, false, true) => false,
        _ => base.is_some(),
    };
    if local_wins { local } else { remote }.clone()
}

fn by_user(filing: &Value) -> bool {
    filing["by_user"] == Value::Bool(true)
}

fn merge_fields(
    base: Option<&Map<String, Value>>,
    local: &Map<String, Value>,
    remote: &Map<String, Value>,
    rule: Rule,
) -> Map<String, Value> {
    let inner = Rule {
        depth: rule.depth - 1,
        ..rule
    };
    let mut out = Map::new();
    for key in local
        .keys()
        .chain(remote.keys().filter(|k| !local.contains_key(*k)))
    {
        let before = base.map(|b| b.get(key));
        let value = match (local.get(key), remote.get(key)) {
            (Some(l), Some(r)) => Some(merge(before.flatten(), l, r, inner)),
            // Gone on the other side: deleted there, unless it is new here
            // or was changed here since.
            (Some(l), None) => (before != Some(Some(l))).then(|| l.clone()),
            (None, Some(r)) => match before {
                // Deleted here.
                Some(Some(_)) => None,
                _ => Some(r.clone()),
            },
            (None, None) => None,
        };
        if let Some(value) = value {
            out.insert(key.clone(), value);
        }
    }
    out
}

/// `after` without the fields `local` had and `remote` did not: what this
/// device's copy would be if it had nothing left to send.
pub fn without_added(after: &Value, local: &Value, remote: &Value) -> Value {
    let (Value::Object(after), Value::Object(l), Value::Object(r)) = (after, local, remote) else {
        return after.clone();
    };
    let kept = after
        .iter()
        .filter(|(key, _)| !l.contains_key(*key) || r.contains_key(*key))
        .map(|(key, value)| {
            let value = match (l.get(key), r.get(key)) {
                (Some(l), Some(r)) => without_added(value, l, r),
                _ => value.clone(),
            };
            (key.clone(), value)
        });
    Value::Object(kept.collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DEEP: Rule = Rule {
        depth: usize::MAX,
        user_first: false,
    };

    #[test]
    fn changes_to_different_fields_are_both_kept() {
        let base = json!({"theme": "dark", "size": 14, "quiet": {"on": false, "from": 1320}});
        let local = json!({"theme": "light", "size": 14, "quiet": {"on": false, "from": 1200}});
        let remote = json!({"theme": "dark", "size": 16, "quiet": {"on": true, "from": 1320}});
        assert_eq!(
            merge(Some(&base), &local, &remote, DEEP),
            json!({"theme": "light", "size": 16, "quiet": {"on": true, "from": 1200}})
        );
    }

    #[test]
    fn the_same_field_keeps_the_edit_made_here() {
        let (base, local, remote) = (json!({"a": 1}), json!({"a": 2}), json!({"a": 3}));
        assert_eq!(merge(Some(&base), &local, &remote, DEEP), local);
    }

    #[test]
    fn deletions_travel_but_never_take_a_newer_edit_with_them() {
        let base = json!({"gone here": 1, "gone there": 1, "edited here": 1, "edited there": 1});
        let local = json!({"gone there": 1, "edited here": 2, "edited there": 1});
        let remote = json!({"gone here": 1, "edited there": 2});
        assert_eq!(
            merge(Some(&base), &local, &remote, DEEP),
            json!({"edited here": 2, "edited there": 2})
        );
    }

    #[test]
    fn a_first_meeting_takes_the_remote_values_and_loses_nothing() {
        let (local, remote) = (json!({"a": 1, "mine": 1}), json!({"a": 2, "theirs": 2}));
        let merged = merge(None, &local, &remote, DEEP);
        assert_eq!(merged, json!({"a": 2, "mine": 1, "theirs": 2}));
        // Only `mine` is still to be sent.
        assert_eq!(without_added(&merged, &local, &remote), remote);
    }

    #[test]
    fn what_the_user_filed_beats_the_sorter_on_either_side() {
        let rule = Rule {
            depth: 1,
            user_first: true,
        };
        let filing = |channel: &str, by_user: bool| json!({"t": {"channel": channel, "by_user": by_user, "at": 1}});
        let (user, sorter) = (filing("receipts", true), filing("general", false));
        let base = json!({});
        for base in [None, Some(&base)] {
            assert_eq!(merge(base, &user, &sorter, rule), user);
            assert_eq!(merge(base, &sorter, &user, rule), user);
        }
    }

    #[test]
    fn below_the_depth_a_value_is_one_piece() {
        let rule = Rule {
            depth: 1,
            user_first: false,
        };
        let base = json!({"c": {"bg": 1, "fg": 1}});
        let local = json!({"c": {"bg": 2, "fg": 1}});
        let remote = json!({"c": {"bg": 1, "fg": 3}});
        assert_eq!(merge(Some(&base), &local, &remote, rule), local);
    }
}

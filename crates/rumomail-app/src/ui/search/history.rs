//! Search history: the last queries the user ran, newest first, kept in the
//! store's settings table so they survive a restart.

use rumomail_core::store::MailStore;

/// Settings key holding a JSON array of strings.
pub const SETTING_KEY: &str = "ui.search.history";
pub const MAX_ENTRIES: usize = 20;
/// Longer queries are not worth remembering (and may be a paste accident).
const MAX_QUERY_CHARS: usize = 200;

/// Put `query` at the front, dropping an earlier copy (compared without
/// case or surrounding space). Returns whether the list changed.
pub fn push(history: &mut Vec<String>, query: &str) -> bool {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > MAX_QUERY_CHARS {
        return false;
    }
    if history.first().is_some_and(|first| first == query) {
        return false;
    }
    let folded = query.to_lowercase();
    history.retain(|existing| existing.to_lowercase() != folded);
    history.insert(0, query.to_owned());
    history.truncate(MAX_ENTRIES);
    true
}

fn decode(raw: &str) -> Vec<String> {
    let mut entries: Vec<String> = serde_json::from_str(raw).unwrap_or_default();
    entries.retain(|entry| !entry.trim().is_empty());
    entries.truncate(MAX_ENTRIES);
    entries
}

/// Blocking; background executor only. A missing or damaged value is an
/// empty history.
pub fn load(store: &dyn MailStore) -> Vec<String> {
    match store.get_setting(SETTING_KEY) {
        Ok(Some(raw)) => decode(&raw),
        _ => Vec::new(),
    }
}

/// Blocking; background executor only.
pub fn save(store: &dyn MailStore, history: &[String]) -> rumomail_core::Result<()> {
    let raw = serde_json::to_string(history)
        .map_err(|error| rumomail_core::Error::Invalid(error.to_string()))?;
    store.set_setting(SETTING_KEY, &raw)
}

/// Load, add `query`, save. Blocking; background executor only. Reading the
/// stored list first keeps entries added by another window.
pub fn record(store: &dyn MailStore, query: &str) -> rumomail_core::Result<Vec<String>> {
    let mut history = load(store);
    if push(&mut history, query) {
        save(store, &history)?;
    }
    Ok(history)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::DemoProvider;

    #[test]
    fn push_moves_repeats_to_the_front_and_bounds_the_list() {
        let mut history = Vec::new();
        assert!(push(&mut history, "from:sam invoices"));
        assert!(push(&mut history, "  is:unread "));
        assert_eq!(history, vec!["is:unread", "from:sam invoices"]);
        // Same query, different case: one entry, newest spelling, in front.
        assert!(push(&mut history, "FROM:sam invoices"));
        assert_eq!(history, vec!["FROM:sam invoices", "is:unread"]);
        // Re-running the newest query changes nothing.
        assert!(!push(&mut history, "FROM:sam invoices"));
        assert!(!push(&mut history, "   "));
        assert!(!push(&mut history, &"x".repeat(500)));
        for i in 0..40 {
            push(&mut history, &format!("query {i}"));
        }
        assert_eq!(history.len(), MAX_ENTRIES);
        assert_eq!(history[0], "query 39");
    }

    #[test]
    fn history_round_trips_through_the_store() {
        let provider = DemoProvider::with_size(5);
        let store = provider.store();
        assert!(load(store.as_ref()).is_empty());
        record(store.as_ref(), "label:travel").unwrap();
        record(store.as_ref(), "has:attachment budget").unwrap();
        assert_eq!(
            load(store.as_ref()),
            vec!["has:attachment budget", "label:travel"]
        );
        save(store.as_ref(), &[]).unwrap();
        assert!(load(store.as_ref()).is_empty());
    }

    #[test]
    fn a_damaged_value_is_an_empty_history() {
        let provider = DemoProvider::with_size(5);
        let store = provider.store();
        store.set_setting(SETTING_KEY, "{not json").unwrap();
        assert!(load(store.as_ref()).is_empty());
        store.set_setting(SETTING_KEY, r#"["a","  ","b"]"#).unwrap();
        assert_eq!(load(store.as_ref()), vec!["a", "b"]);
    }
}

//! An in-memory [`LearningStore`] for tests (here and in the app's view
//! tests). Same semantics as the SQLite one: newest first, `after_id`
//! oldest first, run history capped.

use parking_lot::Mutex;
use rumomail_core::Result;
use rumomail_core::learn::{
    ActivityFilter, ActivityRecord, HeartbeatRun, LearnedRule, LearningStore, RUN_HISTORY_KEEP,
    Suggestion,
};
use rumomail_core::time::Timestamp;
use std::collections::BTreeMap;

#[derive(Default)]
struct Inner {
    activity: Vec<ActivityRecord>,
    next_id: i64,
    state: BTreeMap<String, String>,
    suggestions: BTreeMap<String, Suggestion>,
    rules: Vec<LearnedRule>,
    runs: Vec<HeartbeatRun>,
}

#[derive(Default)]
pub struct MemoryLearningStore {
    inner: Mutex<Inner>,
}

impl MemoryLearningStore {
    pub fn new() -> Self {
        Self::default()
    }
}

fn matches(r: &ActivityRecord, f: &ActivityFilter) -> bool {
    let sender = f
        .sender
        .as_deref()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    f.kind.is_none_or(|k| r.kind == k)
        && f.source.is_none_or(|s| r.source == s)
        && sender.as_deref().is_none_or(|s| {
            r.sender.as_deref().is_some_and(|x| x.contains(s))
                || r.domain.as_deref().is_some_and(|x| x.contains(s))
        })
        && f.since.is_none_or(|t| r.ts >= t)
        && f.after_id.is_none_or(|id| r.id > id)
}

impl LearningStore for MemoryLearningStore {
    fn append_activity(&self, records: &[ActivityRecord]) -> Result<usize> {
        let mut inner = self.inner.lock();
        for r in records {
            inner.next_id += 1;
            let mut r = r.clone();
            r.id = inner.next_id;
            inner.activity.push(r);
        }
        Ok(records.len())
    }

    fn list_activity(&self, f: &ActivityFilter) -> Result<Vec<ActivityRecord>> {
        let inner = self.inner.lock();
        let limit = f.limit.clamp(1, 50_000) as usize;
        let hits = inner.activity.iter().filter(|r| matches(r, f)).cloned();
        Ok(if f.after_id.is_some() {
            hits.take(limit).collect()
        } else {
            let mut all: Vec<_> = hits.collect();
            all.sort_by(|a, b| b.ts.cmp(&a.ts).then(b.id.cmp(&a.id)));
            all.truncate(limit);
            all
        })
    }

    fn prune_activity(&self, before: Timestamp) -> Result<u64> {
        let mut inner = self.inner.lock();
        let n = inner.activity.len();
        inner.activity.retain(|r| r.ts >= before);
        Ok((n - inner.activity.len()) as u64)
    }

    fn clear_activity(&self) -> Result<u64> {
        let mut inner = self.inner.lock();
        let n = inner.activity.len() as u64;
        inner.activity.clear();
        Ok(n)
    }

    fn learn_state(&self, key: &str) -> Result<Option<String>> {
        Ok(self.inner.lock().state.get(key).cloned())
    }

    fn set_learn_state(&self, key: &str, value: &str) -> Result<()> {
        self.inner
            .lock()
            .state
            .insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    fn list_suggestions(&self) -> Result<Vec<Suggestion>> {
        let mut out: Vec<_> = self.inner.lock().suggestions.values().cloned().collect();
        out.sort_by(|a, b| {
            b.confidence
                .total_cmp(&a.confidence)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    fn upsert_suggestion(&self, s: &Suggestion) -> Result<()> {
        let mut inner = self.inner.lock();
        let mut s = s.clone();
        if let Some(old) = inner.suggestions.get(&s.id) {
            s.created_at = old.created_at;
        }
        inner.suggestions.insert(s.id.clone(), s);
        Ok(())
    }

    fn delete_suggestion(&self, id: &str) -> Result<bool> {
        Ok(self.inner.lock().suggestions.remove(id).is_some())
    }

    fn list_rules(&self) -> Result<Vec<LearnedRule>> {
        Ok(self.inner.lock().rules.clone())
    }

    fn add_rule(&self, rule: &LearnedRule) -> Result<i64> {
        rule.validate()?;
        let mut inner = self.inner.lock();
        let id = inner.rules.iter().map(|r| r.id).max().unwrap_or(0) + 1;
        let mut rule = rule.clone();
        rule.id = id;
        inner.rules.push(rule);
        Ok(id)
    }

    fn delete_rule(&self, id: i64) -> Result<bool> {
        let mut inner = self.inner.lock();
        let n = inner.rules.len();
        inner.rules.retain(|r| r.id != id);
        Ok(inner.rules.len() != n)
    }

    fn append_run(&self, run: &HeartbeatRun) -> Result<i64> {
        let mut inner = self.inner.lock();
        let id = inner.runs.last().map_or(0, |r| r.id) + 1;
        let mut run = run.clone();
        run.id = id;
        inner.runs.push(run);
        let keep = RUN_HISTORY_KEEP as usize;
        if inner.runs.len() > keep {
            let excess = inner.runs.len() - keep;
            inner.runs.drain(..excess);
        }
        Ok(id)
    }

    fn list_runs(&self, limit: u32) -> Result<Vec<HeartbeatRun>> {
        let inner = self.inner.lock();
        Ok(inner
            .runs
            .iter()
            .rev()
            .take(limit as usize)
            .cloned()
            .collect())
    }
}

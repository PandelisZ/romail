//! Bringing this device and the account to the same state.
//!
//! Nothing records edits as they are made. For every item the engine keeps
//! what the server last had and what this device's copy looked like then
//! ([`Known`]); whatever differs now was edited here. So a crash, a week
//! offline or a setting changed by hand in `config.toml` all sync the same way.

use crate::merge::{Rule, merge, without_added};
use rumomail_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Changes in one request (the server takes 100, and 2 MB).
const PUSH_ITEMS: usize = 50;
const PUSH_BYTES: usize = 1024 * 1024;
/// Rounds of merging with a device that keeps writing the same items.
const ROUNDS: usize = 6;

/// Kinds of items, in the order they are applied and sent: what others refer
/// to comes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Collection {
    Account,
    Theme,
    Settings,
    Label,
    SharedLabel,
    Channel,
    Filing,
}

impl Collection {
    fn rule(self) -> Rule {
        let depth = match self {
            Collection::Settings => usize::MAX,
            // Into a shared label's accounts.
            Collection::SharedLabel => 2,
            Collection::Theme => 0,
            _ => 1,
        };
        Rule {
            depth,
            user_first: self == Collection::Filing,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Key {
    pub collection: Collection,
    pub id: String,
}

impl Key {
    pub fn new(collection: Collection, id: impl Into<String>) -> Self {
        Self {
            collection,
            id: id.into(),
        }
    }
}

pub type Items = BTreeMap<Key, Value>;

/// An item as the server has it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct RemoteItem {
    #[serde(flatten)]
    pub key: Key,
    pub rev: u64,
    /// `None`: deleted.
    pub data: Option<Value>,
}

/// One edit to send.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Change {
    #[serde(flatten)]
    pub key: Key,
    pub base_rev: u64,
    pub data: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Pushed {
    Applied { rev: u64 },
    Conflict { current: Option<RemoteItem> },
    Rejected { reason: String },
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Page {
    /// Raw, so that an item of a kind this version does not know is skipped
    /// rather than failing the page.
    pub items: Vec<Value>,
    pub cursor: u64,
    pub has_more: bool,
}

/// The account's side.
pub trait Remote {
    fn pull(&self, since: u64) -> Result<Page>;
    /// One answer per change, in order.
    fn push(&self, changes: &[Change]) -> Result<Vec<Pushed>>;
}

/// An item to change on this device.
#[derive(Clone, Debug, PartialEq)]
pub struct Edit {
    pub key: Key,
    /// This device's copy in the snapshot the edit was made from.
    pub was: Option<Value>,
    /// `None`: delete.
    pub to: Option<Value>,
}

/// What became of an [`Edit`].
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    /// This device's copy with what was applied, and without what the user
    /// changed meanwhile: that is an edit still to be sent.
    pub value: Option<Value>,
    /// False when part of it has to wait (a label that is not here yet, or an
    /// item the user changed meanwhile): it is applied again next time.
    pub complete: bool,
}

/// This device's side.
pub trait Local {
    /// Every item, as it is now. An error rather than a partial answer: an
    /// item that is missing here counts as deleted. `null` for one that is
    /// here and can't be synced now: it is left alone.
    fn snapshot(&self) -> Result<Items>;
    /// Make the edits. One outcome each, in order.
    fn apply(&self, edits: &[Edit]) -> Result<Vec<Outcome>>;
    /// The account deleted this item before this device first signed in. True
    /// if it can go here too without losing anything the user made.
    fn expendable(&self, _key: &Key, _copy: &Value) -> Result<bool> {
        Ok(false)
    }
}

/// What is known about one item.
#[derive(Clone, Debug, Default, PartialEq)]
struct Known {
    rev: u64,
    /// The server's value at `rev`, with fields this version does not know.
    data: Option<Value>,
    /// This device's copy at that time, without edits still to be sent.
    base: Option<Value>,
    /// Not all of `data` could be applied yet.
    pending: bool,
    /// What the server refused: not sent again until it changes.
    refused: Option<Value>,
}

/// [`Known`] as it is stored.
#[derive(Serialize, Deserialize)]
struct Stored {
    rev: u64,
    data: Option<Value>,
    /// `base` is `data`, as it mostly is, and not written twice.
    same: bool,
    base: Option<Value>,
    pending: bool,
    refused: Option<Value>,
}

impl From<Known> for Stored {
    fn from(known: Known) -> Self {
        let same = known.base == known.data;
        Self {
            rev: known.rev,
            data: known.data,
            same,
            base: if same { None } else { known.base },
            pending: known.pending,
            refused: known.refused,
        }
    }
}

impl From<Stored> for Known {
    fn from(stored: Stored) -> Self {
        Self {
            rev: stored.rev,
            base: if stored.same {
                stored.data.clone()
            } else {
                stored.base
            },
            data: stored.data,
            pending: stored.pending,
            refused: stored.refused,
        }
    }
}

/// Everything remembered between syncs. Belongs in the same database as the
/// mail accounts, so that losing one loses both.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    cursor: u64,
    items: BTreeMap<Key, Known>,
}

const CURSOR: &str = "cursor";

impl State {
    /// Meet the items of a kind anew. For when this device lost its copies:
    /// they must not count as deleted.
    pub fn forget(&mut self, collection: Collection) {
        let before = self.items.len();
        self.items.retain(|key, _| key.collection != collection);
        if self.items.len() != before {
            // They come again only from the start.
            self.cursor = 0;
        }
    }

    /// Whether this device had items of this kind.
    pub fn has(&self, collection: Collection) -> bool {
        self.items
            .iter()
            .any(|(key, known)| key.collection == collection && known.base.is_some())
    }

    /// The state from the rows [`Self::rows_since`] made.
    pub fn from_rows(rows: Vec<(String, String)>) -> Result<Self> {
        let bad = |e: serde_json::Error| Error::Invalid(format!("sync state: {e}"));
        let mut state = Self::default();
        for (key, value) in rows {
            if key == CURSOR {
                state.cursor = serde_json::from_str(&value).map_err(bad)?;
                continue;
            }
            let (collection, id) = key
                .split_once('/')
                .ok_or_else(|| Error::Invalid("sync state: a row without a kind".into()))?;
            let collection: Collection =
                serde_json::from_value(Value::String(collection.into())).map_err(bad)?;
            let stored: Stored = serde_json::from_str(&value).map_err(bad)?;
            state.items.insert(Key::new(collection, id), stored.into());
        }
        Ok(state)
    }

    /// The rows that differ from those of `before` (`None`: gone).
    pub fn rows_since(&self, before: &Self) -> Result<Vec<(String, Option<String>)>> {
        let mut rows = Vec::new();
        let name = |key: &Key| -> Result<String> {
            let collection = serde_json::to_value(key.collection).map_err(Error::internal)?;
            Ok(format!(
                "{}/{}",
                collection.as_str().unwrap_or_default(),
                key.id
            ))
        };
        if self.cursor != before.cursor {
            rows.push((CURSOR.to_owned(), Some(self.cursor.to_string())));
        }
        for (key, known) in &self.items {
            if before.items.get(key) != Some(known) {
                let json =
                    serde_json::to_string(&Stored::from(known.clone())).map_err(Error::internal)?;
                rows.push((name(key)?, Some(json)));
            }
        }
        for key in before.items.keys().filter(|k| !self.items.contains_key(*k)) {
            rows.push((name(key)?, None));
        }
        Ok(rows)
    }
}

/// What a sync did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Items changed on this device.
    pub received: usize,
    /// Items changed in the account.
    pub sent: usize,
}

/// Whether anything here is still to be sent (no network).
pub fn has_edits(state: &State, local: &Items) -> bool {
    let known = &state.items;
    local.iter().any(|(key, value)| {
        !value.is_null()
            && known
                .get(key)
                .is_none_or(|k| k.base.as_ref() != Some(value) && k.refused.as_ref() != Some(value))
    }) || known
        .iter()
        .any(|(key, k)| k.base.is_some() && !local.contains_key(key))
}

/// Whether something received is waiting to be applied.
pub fn has_pending(state: &State) -> bool {
    state.items.values().any(|known| known.pending)
}

/// Pull, merge, apply, push. `save` stores the state; it runs before anything
/// is sent and after every answer, so stopping anywhere is safe.
pub fn sync(
    local: &dyn Local,
    remote: &dyn Remote,
    state: &mut State,
    save: &dyn Fn(&State) -> Result<()>,
) -> Result<Report> {
    let mut report = Report::default();
    let mut conflicts: BTreeMap<Key, RemoteItem> = BTreeMap::new();
    for _ in 0..ROUNDS {
        let (mut fresh, cursor) = pull(remote, state.cursor)?;
        for (key, item) in std::mem::take(&mut conflicts) {
            if fresh.get(&key).is_none_or(|f| f.rev < item.rev) {
                fresh.insert(key, item);
            }
        }
        let changes = reconcile(local, state, fresh, &mut report)?;
        state.cursor = cursor;
        save(state)?;
        if changes.is_empty() {
            return Ok(report);
        }
        conflicts = push(remote, state, changes, save, &mut report)?;
        if conflicts.is_empty() {
            return Ok(report);
        }
    }
    Err(Error::Network(
        "another device keeps changing the same settings".into(),
    ))
}

fn pull(remote: &dyn Remote, since: u64) -> Result<(BTreeMap<Key, RemoteItem>, u64)> {
    let mut cursor = since;
    let mut fresh = BTreeMap::new();
    loop {
        let page = remote.pull(cursor)?;
        for item in page.items {
            match serde_json::from_value::<RemoteItem>(item) {
                Ok(item) => {
                    fresh.insert(item.key.clone(), item);
                }
                Err(error) => tracing::debug!(%error, "account sync: skipped an unknown item"),
            }
        }
        if page.has_more && page.cursor <= cursor {
            return Err(Error::Invalid("the sync cursor did not advance".into()));
        }
        cursor = page.cursor.max(cursor);
        if !page.has_more {
            return Ok((fresh, cursor));
        }
    }
}

/// What to send, with this device's copy of it.
struct Outgoing {
    change: Change,
    copy: Option<Value>,
}

/// Merge what is new in the account with what was edited here, apply the
/// result here and return what has to be sent.
fn reconcile(
    local: &dyn Local,
    state: &mut State,
    fresh: BTreeMap<Key, RemoteItem>,
    report: &mut Report,
) -> Result<Vec<Outgoing>> {
    struct Plan {
        key: Key,
        known: Option<Known>,
        rev: u64,
        server: Option<Value>,
        copy: Option<Value>,
        target: Option<Value>,
        apply: bool,
    }

    let mut known = std::mem::take(&mut state.items);
    // On any error the state is as it was.
    let before = known.clone();
    let result = (|| {
        let mut copies = local.snapshot()?;
        let mut keys: Vec<Key> = known.keys().chain(fresh.keys()).cloned().collect();
        keys.extend(copies.keys().cloned());
        keys.sort_unstable();
        keys.dedup();

        let mut plans: Vec<Plan> = Vec::new();
        for key in keys {
            let was = known.get(&key).cloned();
            let copy = copies.remove(&key);
            // Our own writes come back in the next pull.
            let news = fresh
                .get(&key)
                .filter(|f| was.as_ref().is_none_or(|k| f.rev > k.rev));
            if copy.as_ref().is_some_and(Value::is_null) {
                if let Some(news) = news {
                    let known = known.entry(key).or_default();
                    known.rev = news.rev;
                    known.data = news.data.clone();
                    known.pending = true;
                }
                continue;
            }
            let (rev, server) = match (news, &was) {
                (Some(news), _) => (news.rev, news.data.clone()),
                (None, Some(was)) => (was.rev, was.data.clone()),
                (None, None) => (0, None),
            };
            let deleted_first = was.is_none() && news.is_some_and(|n| n.data.is_none());
            let target = match (&was, &copy, &server) {
                (_, None, None) => None,
                (None, Some(copy), Some(server)) => {
                    Some(merge(None, copy, server, key.collection.rule()))
                }
                (None, Some(copy), None) if deleted_first && local.expendable(&key, copy)? => None,
                (Some(was), copy, server) if was.base == *copy => server.clone(),
                // Deleted here.
                (Some(_), None, Some(_)) => None,
                (Some(was), Some(copy), Some(server)) => Some(merge(
                    was.base.as_ref(),
                    copy,
                    server,
                    key.collection.rule(),
                )),
                (_, copy, server) => copy.clone().or_else(|| server.clone()),
            };
            let pending = was.as_ref().is_some_and(|k| k.pending);
            plans.push(Plan {
                apply: (news.is_some() || pending) && target != copy,
                known: was,
                rev,
                server,
                copy,
                target,
                key,
            });
        }

        let (mut apply, rest): (Vec<Plan>, Vec<Plan>) = plans.into_iter().partition(|p| p.apply);
        // Deleting a channel goes after moving its mail out of it.
        apply.sort_by_key(|p| p.target.is_none());
        let edits: Vec<Edit> = apply
            .iter()
            .map(|p| Edit {
                key: p.key.clone(),
                was: p.copy.clone(),
                to: p.target.clone(),
            })
            .collect();
        let outcomes = if edits.is_empty() {
            Vec::new()
        } else {
            local.apply(&edits)?
        };
        if outcomes.len() != apply.len() {
            return Err(Error::internal("apply answered for other items"));
        }
        report.received += apply
            .iter()
            .zip(&outcomes)
            .filter(|(plan, outcome)| plan.copy != outcome.value)
            .count();

        let mut outgoing = Vec::new();
        let settled = rest.into_iter().map(|plan| {
            let value = plan.copy.clone();
            (plan, value, true)
        });
        let applied = apply
            .into_iter()
            .zip(outcomes)
            .map(|(plan, outcome)| (plan, outcome.value, outcome.complete));
        for (plan, after, complete) in applied.chain(settled) {
            let Plan {
                key,
                known: was,
                rev,
                server,
                copy,
                target,
                ..
            } = plan;
            let unsent = target != server;
            let base = match (unsent, &was, &copy, &server) {
                (false, ..) => after.clone(),
                // Never seen: only what this device adds is unsent.
                (true, None, Some(copy), Some(server)) => after
                    .as_ref()
                    .map(|after| without_added(after, copy, server)),
                (true, None, ..) => None,
                // Take this device's edits back out of its copy.
                (true, Some(was), Some(copy), _) => match (&was.base, &after) {
                    (Some(base), Some(after)) => {
                        Some(merge(Some(copy), base, after, key.collection.rule()))
                    }
                    _ => was.base.clone(),
                },
                (true, Some(was), None, _) => was.base.clone(),
            };
            let refused = was.as_ref().and_then(|k| k.refused.clone());
            let refused = refused.filter(|r| unsent && after.as_ref() == Some(r));
            if unsent && refused.is_none() {
                outgoing.push(Outgoing {
                    change: Change {
                        key: key.clone(),
                        base_rev: rev,
                        data: target,
                    },
                    copy: after,
                });
            }
            known.insert(
                key,
                Known {
                    rev,
                    data: server,
                    base,
                    pending: !complete,
                    refused,
                },
            );
        }
        outgoing.sort_by(|a, b| {
            let order = |o: &Outgoing| (o.change.data.is_none(), o.change.key.clone());
            order(a).cmp(&order(b))
        });
        Ok(outgoing)
    })();
    state.items = if result.is_ok() { known } else { before };
    result
}

/// Send the changes; the server's version of those somebody else changed.
fn push(
    remote: &dyn Remote,
    state: &mut State,
    changes: Vec<Outgoing>,
    save: &dyn Fn(&State) -> Result<()>,
    report: &mut Report,
) -> Result<BTreeMap<Key, RemoteItem>> {
    let mut conflicts = BTreeMap::new();
    let mut rest = changes.into_iter().peekable();
    while rest.peek().is_some() {
        let (mut batch, mut copies, mut bytes) = (Vec::new(), Vec::new(), 0);
        while let Some(next) = rest.peek() {
            let size = next.change.data.as_ref().map_or(0, |d| d.to_string().len());
            if batch.len() == PUSH_ITEMS || (!batch.is_empty() && bytes + size > PUSH_BYTES) {
                break;
            }
            bytes += size;
            if let Some(next) = rest.next() {
                batch.push(next.change);
                copies.push(next.copy);
            }
        }
        let answers = remote.push(&batch)?;
        if answers.len() != batch.len() {
            return Err(Error::Invalid(
                "the server did not answer every change".into(),
            ));
        }
        for ((change, copy), answer) in batch.into_iter().zip(copies).zip(answers) {
            let Some(known) = state.items.get_mut(&change.key) else {
                continue;
            };
            match answer {
                Pushed::Applied { rev } => {
                    known.rev = rev;
                    known.data = change.data;
                    known.base = copy;
                    report.sent += 1;
                }
                Pushed::Conflict { current } => {
                    // Without `current` the item vanished: start it anew.
                    let current = current.unwrap_or(RemoteItem {
                        key: change.key.clone(),
                        rev: known.rev + 1,
                        data: None,
                    });
                    conflicts.insert(change.key, current);
                }
                Pushed::Rejected { reason } => {
                    tracing::warn!(collection = ?change.key.collection, %reason, "account sync: an item stays on this device");
                    known.refused = copy;
                }
            }
        }
        save(state)?;
    }
    Ok(conflicts)
}

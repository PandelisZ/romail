//! Thread-list reads: label views, the unified view, and search.
//!
//! Every list query has two steps: (1) find the keys of the page in display
//! order from an index, (2) fetch the denormalised `threads` rows by primary
//! key. Step 1 has two shapes:
//!
//! * **Label scan** ([`Source::Labels`]): a range scan of `thread_labels`
//!   in index order (no sort, stops after `limit` rows). Used for label
//!   views and for searches without free text, where the message-level
//!   filters become an `EXISTS` probe per candidate thread.
//! * **FTS scan** ([`Source::Fts`]): FTS5 `MATCH` drives; hits are joined to
//!   `messages` by rowid, filtered, de-duplicated per thread and ordered by
//!   `messages.thread_date`.
//!
//! * **Pair merge** ([`Source::Pairs`]): a shared label is one label per
//!   account. Each `(account, label)` pair is its own `thread_labels` range
//!   scan limited to one page; the few pages are merged in display order.
//!   Also used for `label:name` searches that resolve to different label ids
//!   in different accounts.
//!
//! A text search whose words match a large share of the mailbox switches
//! from the FTS scan to a label scan / pair merge that probes the FTS hits
//! ([`prefer_dense`]); both produce the same rows in the same order.
//!
//! Search is message-level, like Gmail: a thread matches when one of its
//! messages satisfies *all* terms.

use romail_core::ids::{AccountId, ThreadId, ThreadKey};
use romail_core::model::{ThreadSummary, system_labels};
use romail_core::query::{
    AccountScope, MailboxView, PageRequest, PageStart, ThreadCursor, ThreadPage, ThreadQuery,
};
use romail_core::search::{Filter, Flag, Mailbox, SearchQuery};
use romail_core::time::Timestamp;
use rusqlite::types::Value;
use rusqlite::{Connection, params_from_iter};

use crate::codec::{flag_for_label, flags, get_summary, label_needle};
use crate::db::R;

const DAY_MS: i64 = 86_400_000;

/// SQL text plus its positional parameters, built together so they cannot
/// get out of step.
#[derive(Default, Clone)]
struct Sql {
    text: String,
    params: Vec<Value>,
}

impl Sql {
    fn push(&mut self, text: &str) -> &mut Self {
        self.text.push_str(text);
        self
    }
    fn bind(&mut self, value: impl Into<Value>) -> &mut Self {
        self.text.push('?');
        self.params.push(value.into());
        self
    }
    fn append(&mut self, other: &Sql) -> &mut Self {
        self.text.push_str(&other.text);
        self.params.extend(other.params.iter().cloned());
        self
    }
}

/// Where the candidate threads of a query come from.
enum Source {
    /// Nothing can match (empty search, unknown label).
    Nothing,
    /// Threads listed under any of these labels, optionally restricted to
    /// those with a message satisfying `filter` (a predicate over `m`).
    Labels {
        labels: Vec<String>,
        filter: Option<Sql>,
    },
    /// Threads listed under any of these per-account labels, optionally
    /// restricted like [`Source::Labels`]. Never empty.
    Pairs {
        pairs: Vec<(AccountId, String)>,
        filter: Option<Sql>,
    },
    /// Messages matching the FTS expression and `filter`.
    Fts {
        expr: String,
        filter: Sql,
        /// The same search as a label scan / pair merge that probes the FTS
        /// hits per candidate thread. Cheaper when the text matches a large
        /// share of the mailbox (the scan stops after one page, the FTS scan
        /// has to visit every hit); see [`prefer_dense`]. `None` when no
        /// label bounds the walk tightly enough to be safe.
        dense: Option<Box<Source>>,
    },
}

struct Plan {
    scope: AccountScope,
    source: Source,
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

fn plan(conn: &Connection, query: &ThreadQuery) -> R<Plan> {
    let source = match &query.view {
        MailboxView::Label(label) => Source::Labels {
            labels: vec![label.as_str().to_owned()],
            filter: None,
        },
        MailboxView::Search(text) => plan_search(conn, query.scope, &SearchQuery::parse(text))?,
        MailboxView::SharedLabel(id) => {
            let pairs = crate::shared::links_in_scope(conn, *id, scope_account(query.scope))?;
            if pairs.is_empty() {
                Source::Nothing
            } else {
                Source::Pairs {
                    pairs,
                    filter: None,
                }
            }
        }
        // STUB (store owner): `Romail/Snoozed` / `Romail/Muted` resolved per
        // account by name, and the per-contact conversation list.
        MailboxView::Reserved(_) => {
            return Err(romail_core::Error::unimplemented(
                "MailStore::list_threads(MailboxView::Reserved)",
            )
            .into());
        }
        MailboxView::Contact(_) => {
            return Err(romail_core::Error::unimplemented(
                "MailStore::list_threads(MailboxView::Contact)",
            )
            .into());
        }
    };
    Ok(Plan {
        scope: query.scope,
        source,
    })
}

fn scope_account(scope: AccountScope) -> Option<AccountId> {
    match scope {
        AccountScope::All => None,
        AccountScope::One(id) => Some(id),
    }
}

/// One label a `label:` filter resolved to.
struct ResolvedLabel {
    /// `None`: the id means the same thing in every account (system label).
    account: Option<AccountId>,
    id: String,
}

fn system_alias(name: &str) -> Option<&'static str> {
    use system_labels::*;
    Some(match name {
        "inbox" => INBOX,
        "sent" => SENT,
        "draft" | "drafts" => DRAFT,
        "trash" | "bin" => TRASH,
        "spam" => SPAM,
        "starred" => STARRED,
        "unread" => UNREAD,
        "important" => IMPORTANT,
        "chat" | "chats" => CHAT,
        "personal" | "category_personal" => CATEGORY_PERSONAL,
        "social" | "category_social" => CATEGORY_SOCIAL,
        "promotions" | "category_promotions" => CATEGORY_PROMOTIONS,
        "updates" | "category_updates" => CATEGORY_UPDATES,
        "forums" | "category_forums" => CATEGORY_FORUMS,
        _ => return None,
    })
}

/// Gmail convention: case-insensitive, and `-` in the query matches a space
/// or a `-` in the label name.
fn normalize_label_name(name: &str) -> String {
    name.trim()
        .chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

fn resolve_label(conn: &Connection, scope: AccountScope, name: &str) -> R<Vec<ResolvedLabel>> {
    let wanted = normalize_label_name(name);
    if let Some(id) = system_alias(&wanted) {
        return Ok(vec![ResolvedLabel {
            account: None,
            id: id.to_owned(),
        }]);
    }
    let mut stmt = conn.prepare_cached(
        "SELECT account_id, id, name FROM labels WHERE ?1 IS NULL OR account_id = ?1",
    )?;
    let account = match scope {
        AccountScope::All => None,
        AccountScope::One(id) => Some(id.0),
    };
    let rows = stmt.query_map([account], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (account_id, id, label_name) = row?;
        if normalize_label_name(&label_name) == wanted || id.eq_ignore_ascii_case(name.trim()) {
            out.push(ResolvedLabel {
                account: Some(AccountId(account_id)),
                id,
            });
        }
    }
    // A shared label's name always resolves to its links, even where the
    // linked Gmail label has a different name by now.
    let linked = crate::shared::links_by_name(conn, scope_account(scope), |shared| {
        normalize_label_name(shared) == wanted
    })?;
    for (account, id) in linked {
        if !out.iter().any(|l| l.account == Some(account) && l.id == id) {
            out.push(ResolvedLabel {
                account: Some(account),
                id,
            });
        }
    }
    Ok(out)
}

/// `m` carries label `id` (a predicate over the `messages` alias `m`).
fn label_predicate(sql: &mut Sql, label: &ResolvedLabel) {
    if let Some(bit) = flag_for_label(&label.id) {
        sql.push("(m.flags & ").bind(bit).push(") <> 0");
        return;
    }
    sql.push("(");
    if let Some(account) = label.account {
        sql.push("m.account_id = ").bind(account.0).push(" AND ");
    }
    sql.push("instr(m.label_ids, ")
        .bind(label_needle(&label.id))
        .push(") > 0)");
}

/// An FTS5 string literal: everything inside is data for the tokenizer, so
/// user input cannot inject query syntax. `None` if the text has no
/// searchable characters (the term is then ignored, like Gmail does).
fn fts_string(text: &str) -> Option<String> {
    if !text.chars().any(char::is_alphanumeric) {
        return None;
    }
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\"\""),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out.push('"');
    Some(out)
}

/// The FTS5 expression for one text-like filter, if it has one.
fn fts_expr(filter: &Filter) -> Option<Option<String>> {
    let column =
        |columns: &str, text: &str| fts_string(text).map(|s| format!("{{{columns}}} : {s} *"));
    Some(match filter {
        Filter::Text(text) => fts_string(text).map(|s| format!("{s} *")),
        Filter::Phrase(text) => fts_string(text),
        Filter::Subject(text) => {
            let words: Vec<String> = text
                .split_whitespace()
                .filter_map(fts_string)
                .map(|s| format!("{s} *"))
                .collect();
            if words.is_empty() {
                None
            } else {
                Some(format!("{{subject}} : ({})", words.join(" AND ")))
            }
        }
        Filter::From(text) => column("sender", text),
        Filter::To(text) => column("recipients cc", text),
        Filter::Cc(text) | Filter::Bcc(text) => column("cc", text),
        Filter::Filename(text) => column("filenames", text),
        _ => return None,
    })
}

fn plan_search(conn: &Connection, scope: AccountScope, query: &SearchQuery) -> R<Source> {
    if query.is_empty() {
        return Ok(Source::Nothing);
    }
    let now = Timestamp::now().0;
    let include_hidden = query.includes_spam_trash();

    let mut fts_terms: Vec<String> = Vec::new();
    // Predicates over `m`, ANDed.
    let mut filter = Sql::default();
    filter.push("1");
    // Labels that could drive a label scan (same id in every account in scope).
    let mut drivers: Vec<String> = Vec::new();
    // Per-account labels a `label:` term resolved to; they can drive a pair
    // merge.
    let mut pair_driver: Option<Vec<(AccountId, String)>> = None;
    let mut meaningful = false;
    // Structured predicates in `filter` (they make a walk over all mail
    // arbitrarily long when few threads satisfy them).
    let mut predicates = 0usize;

    for term in &query.terms {
        if let Some(expr) = fts_expr(&term.filter) {
            let Some(expr) = expr else { continue };
            meaningful = true;
            if term.negated {
                predicates += 1;
                filter
                    .push(" AND m.rowid NOT IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ")
                    .bind(expr)
                    .push(")");
            } else {
                fts_terms.push(format!("({expr})"));
            }
            continue;
        }
        meaningful = true;
        predicates += 1;
        let mut pred = Sql::default();
        let mut driver: Option<String> = None;
        let mut pairs: Option<Vec<(AccountId, String)>> = None;
        match &term.filter {
            Filter::Label(name) => {
                let labels = resolve_label(conn, scope, name)?;
                if labels.is_empty() {
                    pred.push("0");
                } else {
                    pred.push("(");
                    for (i, label) in labels.iter().enumerate() {
                        if i > 0 {
                            pred.push(" OR ");
                        }
                        label_predicate(&mut pred, label);
                    }
                    pred.push(")");
                    if let [only] = labels.as_slice()
                        && (only.account.is_none() || matches!(scope, AccountScope::One(_)))
                    {
                        driver = Some(only.id.clone());
                    } else if labels
                        .iter()
                        .all(|l| l.account.is_some() && flag_for_label(&l.id).is_none())
                    {
                        pairs = Some(
                            labels
                                .iter()
                                .filter_map(|l| Some((l.account?, l.id.clone())))
                                .collect(),
                        );
                    }
                }
            }
            Filter::In(Mailbox::Anywhere) => {
                pred.push("1");
            }
            Filter::In(mailbox) => {
                let id = mailbox.label_id().unwrap_or(system_labels::INBOX);
                label_predicate(
                    &mut pred,
                    &ResolvedLabel {
                        account: None,
                        id: id.to_owned(),
                    },
                );
                driver = Some(id.to_owned());
            }
            Filter::Is(flag) => {
                let (bit, id, wanted) = match flag {
                    Flag::Unread => (flags::UNREAD, Some(system_labels::UNREAD), true),
                    Flag::Read => (flags::UNREAD, None, false),
                    Flag::Starred => (flags::STARRED, Some(system_labels::STARRED), true),
                    Flag::Important => (flags::IMPORTANT, Some(system_labels::IMPORTANT), true),
                };
                pred.push("(m.flags & ")
                    .bind(bit)
                    .push(if wanted { ") <> 0" } else { ") = 0" });
                driver = id.map(str::to_owned);
            }
            Filter::HasAttachment => {
                pred.push("(m.flags & ")
                    .bind(flags::ATTACHMENT)
                    .push(") <> 0");
            }
            Filter::Before(t) => {
                pred.push("m.date < ").bind(t.0);
            }
            Filter::After(t) => {
                pred.push("m.date >= ").bind(t.0);
            }
            Filter::OlderThanDays(days) => {
                pred.push("m.date < ").bind(now - i64::from(*days) * DAY_MS);
            }
            Filter::NewerThanDays(days) => {
                pred.push("m.date >= ")
                    .bind(now - i64::from(*days) * DAY_MS);
            }
            // Text-like filters were handled above.
            Filter::Text(_)
            | Filter::Phrase(_)
            | Filter::From(_)
            | Filter::To(_)
            | Filter::Cc(_)
            | Filter::Bcc(_)
            | Filter::Subject(_)
            | Filter::Filename(_) => continue,
        }
        if term.negated {
            filter.push(" AND NOT (").append(&pred).push(")");
        } else {
            filter.push(" AND ").append(&pred);
            if let Some(driver) = driver {
                drivers.push(driver);
            }
            if pair_driver.is_none() {
                pair_driver = pairs;
            }
        }
    }

    if !meaningful {
        // Only unsearchable punctuation: nothing to match on.
        return Ok(Source::Nothing);
    }
    if !include_hidden {
        filter
            .push(" AND (m.flags & ")
            .bind(flags::TRASH | flags::SPAM)
            .push(") = 0");
    }

    if !fts_terms.is_empty() {
        let expr = fts_terms.join(" AND ");
        // Trash/Spam threads are listed only under TRASH/SPAM, so there is
        // no single ordered label to walk when the query reaches into them.
        let dense = if include_hidden {
            None
        } else {
            let mut probing = filter.clone();
            probing
                .push(" AND m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ")
                .bind(expr.clone())
                .push(")");
            if let Some(pairs) = pair_driver {
                Some(Source::Pairs {
                    pairs,
                    filter: Some(probing),
                })
            } else if let Some(label) = drivers.first() {
                Some(Source::Labels {
                    labels: vec![label.clone()],
                    filter: Some(probing),
                })
            } else if predicates == 0 {
                Some(Source::Labels {
                    labels: vec![system_labels::ALL_MAIL.to_owned()],
                    filter: Some(probing),
                })
            } else {
                None
            }
        };
        return Ok(Source::Fts {
            expr,
            filter,
            dense: dense.map(Box::new),
        });
    }

    // No free text: walk a label in display order and probe messages.
    // A trashed/spam message is listed only under TRASH/SPAM, so when the
    // query reaches into those, only they are safe to drive from.
    let labels = if include_hidden {
        let hidden: Vec<String> = drivers
            .iter()
            .filter(|d| *d == system_labels::TRASH || *d == system_labels::SPAM)
            .cloned()
            .collect();
        if hidden.is_empty() {
            vec![
                system_labels::ALL_MAIL.to_owned(),
                system_labels::TRASH.to_owned(),
                system_labels::SPAM.to_owned(),
            ]
        } else {
            hidden[..1].to_vec()
        }
    } else {
        // A user label is usually far more selective than a system label.
        if let Some(pairs) = pair_driver {
            return Ok(Source::Pairs {
                pairs,
                filter: Some(filter),
            });
        }
        vec![
            drivers
                .into_iter()
                .next()
                .unwrap_or_else(|| system_labels::ALL_MAIL.to_owned()),
        ]
    };
    Ok(Source::Labels {
        labels,
        filter: Some(filter),
    })
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

/// `FROM .. WHERE ..` selecting candidate threads. Exposes the sort key as
/// `(k_date, k_account, k_thread)` through the returned column expressions.
struct Candidates {
    from_where: Sql,
    date: &'static str,
    account: &'static str,
    thread: &'static str,
    /// Rows may repeat a thread (several matching messages / labels).
    needs_distinct: bool,
}

/// Restrict `tl` rows to threads with a message satisfying `filter`.
fn push_exists(sql: &mut Sql, filter: Option<&Sql>) {
    if let Some(filter) = filter {
        sql.push(
            " AND EXISTS (SELECT 1 FROM messages m WHERE m.account_id = tl.account_id \
             AND m.thread_id = tl.thread_id AND ",
        )
        .append(filter)
        .push(")");
    }
}

/// Whether one thread can be listed under two of the pairs (two labels of
/// the same account). Never the case for a shared label's own links.
fn pairs_may_repeat(pairs: &[(AccountId, String)]) -> bool {
    pairs
        .iter()
        .enumerate()
        .any(|(i, (account, _))| pairs[..i].iter().any(|(other, _)| other == account))
}

/// One page of keys from a merge of per-pair `thread_labels` scans.
///
/// Every pair contributes at most one page (plus the offset) straight from
/// the primary key, already in display order; the outer query merges those
/// few rows. The keyset cursor becomes a plain range on each scan because
/// the account is fixed per pair.
fn pairs_page_sql(
    scope: AccountScope,
    pairs: &[(AccountId, String)],
    filter: Option<&Sql>,
    page: &PageRequest,
) -> Sql {
    let limit = i64::from(page.clamped_limit()) + 1;
    let offset = match page.start {
        PageStart::Offset(offset) => offset.min((i64::MAX / 2) as u64) as i64,
        _ => 0,
    };
    let mut sql = Sql::default();
    sql.push(if pairs_may_repeat(pairs) {
        "SELECT DISTINCT d, a, t FROM ("
    } else {
        "SELECT d, a, t FROM ("
    });
    for (i, (account, label)) in pairs.iter().enumerate() {
        if i > 0 {
            sql.push(" UNION ALL ");
        }
        sql.push(
            "SELECT * FROM (SELECT tl.last_date AS d, tl.account_id AS a, tl.thread_id AS t \
             FROM thread_labels tl WHERE tl.account_id = ",
        )
        .bind(account.0)
        .push(" AND tl.label_id = ")
        .bind(label.clone());
        if let PageStart::After(cursor) = &page.start {
            // (date, account, thread) < cursor, with the account known.
            let order = match scope {
                AccountScope::One(_) => std::cmp::Ordering::Equal,
                AccountScope::All => account.0.cmp(&cursor.account_id.0),
            };
            match order {
                std::cmp::Ordering::Less => {
                    sql.push(" AND tl.last_date <= ").bind(cursor.last_date.0);
                }
                std::cmp::Ordering::Greater => {
                    sql.push(" AND tl.last_date < ").bind(cursor.last_date.0);
                }
                std::cmp::Ordering::Equal => {
                    sql.push(" AND (tl.last_date, tl.thread_id) < (")
                        .bind(cursor.last_date.0)
                        .push(", ")
                        .bind(cursor.thread_id.0.clone())
                        .push(")");
                }
            }
        }
        push_exists(&mut sql, filter);
        sql.push(" ORDER BY tl.last_date DESC, tl.thread_id DESC LIMIT ")
            .bind(limit + offset)
            .push(")");
    }
    sql.push(") ORDER BY d DESC, a DESC, t DESC LIMIT ")
        .bind(limit);
    if offset > 0 {
        sql.push(" OFFSET ").bind(offset);
    }
    sql
}

fn candidates(plan: &Plan) -> Option<Candidates> {
    let mut sql = Sql::default();
    match &plan.source {
        Source::Nothing => None,
        Source::Labels { labels, filter } => {
            // Pin the index that already has the display order for the scope.
            sql.push(match plan.scope {
                AccountScope::All => " FROM thread_labels tl INDEXED BY thread_labels_all WHERE ",
                AccountScope::One(_) => " FROM thread_labels tl WHERE ",
            });
            if let AccountScope::One(account) = plan.scope {
                sql.push("tl.account_id = ").bind(account.0).push(" AND ");
            }
            if let [label] = labels.as_slice() {
                sql.push("tl.label_id = ").bind(label.clone());
            } else {
                sql.push("tl.label_id IN (");
                for (i, label) in labels.iter().enumerate() {
                    if i > 0 {
                        sql.push(", ");
                    }
                    sql.bind(label.clone());
                }
                sql.push(")");
            }
            push_exists(&mut sql, filter.as_ref());
            Some(Candidates {
                from_where: sql,
                date: "tl.last_date",
                account: "tl.account_id",
                thread: "tl.thread_id",
                needs_distinct: labels.len() > 1,
            })
        }
        Source::Pairs { pairs, filter } => {
            // Only `count_threads` uses this form; pages are a merge of
            // per-pair scans (`pairs_page_sql`).
            sql.push(" FROM thread_labels tl WHERE (");
            for (i, (account, label)) in pairs.iter().enumerate() {
                if i > 0 {
                    sql.push(" OR ");
                }
                sql.push("(tl.account_id = ")
                    .bind(account.0)
                    .push(" AND tl.label_id = ")
                    .bind(label.clone())
                    .push(")");
            }
            sql.push(")");
            push_exists(&mut sql, filter.as_ref());
            Some(Candidates {
                from_where: sql,
                date: "tl.last_date",
                account: "tl.account_id",
                thread: "tl.thread_id",
                needs_distinct: pairs_may_repeat(pairs),
            })
        }
        Source::Fts { expr, filter, .. } => {
            // CROSS JOIN pins the join order: FTS drives, messages are
            // fetched by rowid.
            sql.push(
                " FROM messages_fts CROSS JOIN messages m ON m.rowid = messages_fts.rowid \
                 WHERE messages_fts MATCH ",
            )
            .bind(expr.clone());
            if let AccountScope::One(account) = plan.scope {
                sql.push(" AND m.account_id = ").bind(account.0);
            }
            sql.push(" AND ").append(filter);
            Some(Candidates {
                from_where: sql,
                date: "m.thread_date",
                account: "m.account_id",
                thread: "m.thread_id",
                needs_distinct: true,
            })
        }
    }
}

/// The SQL for one page of keys; tests inspect its query plan.
/// Below this many FTS hits the FTS scan is always used.
pub(crate) const DENSE_MIN_HITS: i64 = 2_000;

/// Whether the text of a search matches so much of the mailbox that walking
/// a label in display order and probing each thread beats visiting every
/// hit. Measured on the 100k-message benchmark database: the FTS scan costs
/// about 0.9 us per hit, the walk about 1 us per thread visited and visits
/// about `page / hit density` threads, which puts the break-even near
/// `11 * sqrt(messages)` hits; the threshold keeps a margin above that.
fn prefer_dense(conn: &Connection, expr: &str) -> R<bool> {
    let messages: i64 = conn
        .prepare_cached("SELECT COALESCE(MAX(rowid), 0) FROM messages")?
        .query_row([], |r| r.get(0))?;
    let threshold = DENSE_MIN_HITS.max((16.0 * (messages.max(0) as f64).sqrt()) as i64);
    // Counting stops at the threshold, so this is cheap for rare text.
    let hits: i64 = conn
        .prepare_cached(
            "SELECT COUNT(*) FROM
                 (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?1 LIMIT ?2)",
        )?
        .query_row((expr, threshold), |r| r.get(0))?;
    Ok(hits >= threshold)
}

/// How a text search is executed (tests force each to compare them).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Strategy {
    /// Pick by hit density.
    Auto,
    #[cfg_attr(not(test), allow(dead_code))]
    FtsScan,
    #[cfg_attr(not(test), allow(dead_code))]
    Probe,
}

#[cfg(test)]
pub(crate) fn page_sql(
    conn: &Connection,
    query: &ThreadQuery,
    page: &PageRequest,
) -> R<Option<(String, Vec<Value>)>> {
    page_sql_with(conn, query, page, Strategy::Auto)
}

pub(crate) fn page_sql_with(
    conn: &Connection,
    query: &ThreadQuery,
    page: &PageRequest,
    strategy: Strategy,
) -> R<Option<(String, Vec<Value>)>> {
    let mut plan = plan(conn, query)?;
    if let Source::Fts {
        expr,
        dense: Some(dense),
        ..
    } = &mut plan.source
    {
        let probe = match strategy {
            Strategy::Auto => prefer_dense(conn, expr)?,
            Strategy::FtsScan => false,
            Strategy::Probe => true,
        };
        if probe {
            plan.source = std::mem::replace(&mut **dense, Source::Nothing);
        }
    }
    if let Source::Pairs { pairs, filter } = &plan.source {
        let sql = pairs_page_sql(plan.scope, pairs, filter.as_ref(), page);
        return Ok(Some((sql.text, sql.params)));
    }
    let Some(c) = candidates(&plan) else {
        return Ok(None);
    };
    let unified = matches!(plan.scope, AccountScope::All);
    let mut sql = Sql::default();
    sql.push(if c.needs_distinct {
        "SELECT DISTINCT "
    } else {
        "SELECT "
    });
    sql.push(&format!("{}, {}, {}", c.date, c.account, c.thread));
    sql.append(&c.from_where);
    if let PageStart::After(cursor) = &page.start {
        // Row-value comparison: a single index range constraint.
        if unified {
            sql.push(&format!(
                " AND ({}, {}, {}) < (",
                c.date, c.account, c.thread
            ))
            .bind(cursor.last_date.0)
            .push(", ")
            .bind(cursor.account_id.0)
            .push(", ")
            .bind(cursor.thread_id.0.clone())
            .push(")");
        } else {
            sql.push(&format!(" AND ({}, {}) < (", c.date, c.thread))
                .bind(cursor.last_date.0)
                .push(", ")
                .bind(cursor.thread_id.0.clone())
                .push(")");
        }
    }
    if unified {
        sql.push(&format!(
            " ORDER BY {} DESC, {} DESC, {} DESC",
            c.date, c.account, c.thread
        ));
    } else {
        sql.push(&format!(" ORDER BY {} DESC, {} DESC", c.date, c.thread));
    }
    // One extra row tells us whether there is a next page.
    sql.push(" LIMIT ")
        .bind(i64::from(page.clamped_limit()) + 1);
    if let PageStart::Offset(offset) = page.start {
        sql.push(" OFFSET ")
            .bind(offset.min(i64::MAX as u64) as i64);
    }
    Ok(Some((sql.text, sql.params)))
}

pub(crate) fn list_threads(
    conn: &Connection,
    query: &ThreadQuery,
    page: &PageRequest,
) -> R<ThreadPage> {
    list_threads_with(conn, query, page, Strategy::Auto)
}

pub(crate) fn list_threads_with(
    conn: &Connection,
    query: &ThreadQuery,
    page: &PageRequest,
    strategy: Strategy,
) -> R<ThreadPage> {
    let Some((sql, params)) = page_sql_with(conn, query, page, strategy)? else {
        return Ok(ThreadPage::default());
    };
    let limit = page.clamped_limit() as usize;
    let mut keys: Vec<(i64, i64, String)> = {
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let has_more = keys.len() > limit;
    keys.truncate(limit);
    let next = match (has_more, keys.last()) {
        (true, Some((date, account, thread))) => Some(ThreadCursor {
            last_date: Timestamp(*date),
            account_id: AccountId(*account),
            thread_id: ThreadId::new(thread.as_str()),
        }),
        _ => None,
    };
    let mut threads: Vec<ThreadSummary> = Vec::with_capacity(keys.len());
    for (_, account, thread) in &keys {
        if let Some(summary) = get_summary(conn, AccountId(*account), thread)? {
            threads.push(summary);
        }
    }
    Ok(ThreadPage { threads, next })
}

pub(crate) fn count_threads(conn: &Connection, query: &ThreadQuery) -> R<u64> {
    // Label views: the maintained counter.
    if let MailboxView::Label(label) = &query.view {
        let total: i64 = match query.scope {
            AccountScope::One(account) => conn
                .prepare_cached(
                    "SELECT COALESCE(SUM(total), 0) FROM label_counts
                     WHERE account_id = ?1 AND label_id = ?2",
                )?
                .query_row((account.0, label.as_str()), |r| r.get(0))?,
            AccountScope::All => conn
                .prepare_cached(
                    "SELECT COALESCE(SUM(total), 0) FROM label_counts WHERE label_id = ?1",
                )?
                .query_row([label.as_str()], |r| r.get(0))?,
        };
        return Ok(total.max(0) as u64);
    }
    let plan = plan(conn, query)?;
    if let Source::Pairs {
        pairs,
        filter: None,
    } = &plan.source
        && !pairs_may_repeat(pairs)
    {
        // A shared label: the sum of its links' maintained counters.
        let mut stmt = conn.prepare_cached(
            "SELECT COALESCE(SUM(total), 0) FROM label_counts
             WHERE account_id = ?1 AND label_id = ?2",
        )?;
        let mut total = 0i64;
        for (account, label) in pairs {
            total += stmt.query_row((account.0, label.as_str()), |r| r.get::<_, i64>(0))?;
        }
        return Ok(total.max(0) as u64);
    }
    let Some(c) = candidates(&plan) else {
        return Ok(0);
    };
    let mut sql = Sql::default();
    sql.push(&format!(
        "SELECT COUNT(*) FROM (SELECT DISTINCT {}, {}",
        c.account, c.thread
    ));
    sql.append(&c.from_where).push(")");
    let total: i64 = conn
        .prepare_cached(&sql.text)?
        .query_row(params_from_iter(sql.params), |r| r.get(0))?;
    Ok(total.max(0) as u64)
}

pub(crate) fn get_thread_summaries(conn: &Connection, keys: &[ThreadKey]) -> R<Vec<ThreadSummary>> {
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        if let Some(summary) = get_summary(conn, key.account_id, key.thread_id.as_str())? {
            out.push(summary);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_strings_are_quoted_literals() {
        assert_eq!(fts_string("invoice").as_deref(), Some("\"invoice\""));
        assert_eq!(
            fts_string("say \"hi\" OR x*").as_deref(),
            Some("\"say \"\"hi\"\" OR x*\"")
        );
        assert_eq!(fts_string("a\u{0}b").as_deref(), Some("\"a b\""));
        assert_eq!(fts_string("!!! --- ***"), None);
        assert_eq!(fts_string(""), None);
    }

    #[test]
    fn filters_map_to_column_scoped_expressions() {
        let expr = |f: Filter| fts_expr(&f).flatten();
        assert_eq!(
            expr(Filter::Text("inv".into())).as_deref(),
            Some("\"inv\" *")
        );
        assert_eq!(
            expr(Filter::Phrase("q3 plan".into())).as_deref(),
            Some("\"q3 plan\"")
        );
        assert_eq!(
            expr(Filter::From("ada@example.com".into())).as_deref(),
            Some("{sender} : \"ada@example.com\" *")
        );
        assert_eq!(
            expr(Filter::Subject("q3 plan".into())).as_deref(),
            Some("{subject} : (\"q3\" * AND \"plan\" *)")
        );
        assert_eq!(expr(Filter::Subject("--".into())), None);
        assert!(fts_expr(&Filter::HasAttachment).is_none());
    }

    #[test]
    fn label_names_normalise_like_gmail() {
        assert_eq!(normalize_label_name(" Work Stuff "), "work-stuff");
        assert_eq!(normalize_label_name("work-stuff"), "work-stuff");
        assert_eq!(system_alias("drafts"), Some("DRAFT"));
        assert_eq!(system_alias("promotions"), Some("CATEGORY_PROMOTIONS"));
        assert_eq!(system_alias("receipts"), None);
    }
}

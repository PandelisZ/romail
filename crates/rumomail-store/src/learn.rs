//! The learning tables (`rumomail_core::learn`): the activity log, the
//! heartbeat's suggestions, learned rules and run history. Local only; no
//! message bodies. Small named values (the heartbeat's checkpoint, the day
//! of the last deep pass) live in `settings` under a `learn.` prefix.

use rumomail_core::error::{Error, Result};
use rumomail_core::ids::{AccountId, LabelId, MessageId, ThreadId, ThreadKey};
use rumomail_core::learn::{
    ActivityFilter, ActivityKind, ActivityRecord, ActivitySource, HeartbeatRun, LearnedRule,
    LearningStore, RUN_HISTORY_KEEP, RuleConditions, RuleMatch, RuleOrigin, Suggestion,
    SuggestionKind, SuggestionOrigin, SuggestionState,
};
use rumomail_core::time::Timestamp;
use rusqlite::{Connection, Row, params};

use crate::db::{R, SqliteStore};

fn labels_json(labels: &[LabelId]) -> String {
    serde_json::to_string(&labels.iter().map(LabelId::as_str).collect::<Vec<_>>())
        .unwrap_or_else(|_| "[]".to_owned())
}

fn labels_from_json(text: &str) -> Vec<LabelId> {
    serde_json::from_str::<Vec<String>>(text)
        .unwrap_or_default()
        .into_iter()
        .map(LabelId::new)
        .collect()
}

fn append(conn: &Connection, records: &[ActivityRecord]) -> R<usize> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO activity (ts, account_id, thread_id, message_id, sender, domain, list,
                               newsletter, subject, labels, kind, value, source, msg_date)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
    )?;
    let mut written = 0;
    for r in records {
        written += stmt.execute(params![
            r.ts.0,
            r.account.map(|a| a.0),
            r.thread.as_ref().map(ThreadId::as_str),
            r.message.as_ref().map(MessageId::as_str),
            r.sender,
            r.domain,
            r.list,
            r.newsletter,
            r.subject,
            labels_json(&r.labels),
            r.kind.as_str(),
            r.value,
            r.source.as_str(),
            r.msg_date.map(|t| t.0),
        ])?;
    }
    Ok(written)
}

fn record_from_row(r: &Row<'_>) -> rusqlite::Result<Option<ActivityRecord>> {
    let kind: String = r.get(11)?;
    let source: String = r.get(13)?;
    // A row written by a newer build with a kind this one does not know is
    // skipped rather than misread.
    let (Some(kind), Some(source)) = (ActivityKind::parse(&kind), ActivitySource::parse(&source))
    else {
        return Ok(None);
    };
    Ok(Some(ActivityRecord {
        id: r.get(0)?,
        ts: Timestamp(r.get(1)?),
        account: r.get::<_, Option<i64>>(2)?.map(AccountId),
        thread: r.get::<_, Option<String>>(3)?.map(ThreadId::new),
        message: r.get::<_, Option<String>>(4)?.map(MessageId::new),
        sender: r.get(5)?,
        domain: r.get(6)?,
        list: r.get(7)?,
        newsletter: r.get(8)?,
        subject: r.get(9)?,
        labels: labels_from_json(&r.get::<_, String>(10)?),
        kind,
        value: r.get(12)?,
        source,
        msg_date: r.get::<_, Option<i64>>(14)?.map(Timestamp),
    }))
}

fn list(conn: &Connection, f: &ActivityFilter) -> R<Vec<ActivityRecord>> {
    // The heartbeat reads forward from its checkpoint (by id); everyone
    // else wants the newest moments first.
    let order = if f.after_id.is_some() {
        "id ASC"
    } else {
        "ts DESC, id DESC"
    };
    let sql = format!(
        "SELECT id, ts, account_id, thread_id, message_id, sender, domain, list, newsletter,
                subject, labels, kind, value, source, msg_date
         FROM activity
         WHERE (?1 IS NULL OR kind = ?1)
           AND (?2 IS NULL OR source = ?2)
           AND (?3 IS NULL OR instr(lower(coalesce(sender, '')), ?3) > 0
                           OR instr(lower(coalesce(domain, '')), ?3) > 0)
           AND (?4 IS NULL OR ts >= ?4)
           AND (?5 IS NULL OR id > ?5)
         ORDER BY {order} LIMIT ?6"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let sender = f
        .sender
        .as_deref()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    let rows = stmt.query_map(
        params![
            f.kind.map(ActivityKind::as_str),
            f.source.map(ActivitySource::as_str),
            sender,
            f.since.map(|t| t.0),
            f.after_id,
            i64::from(f.limit.clamp(1, 50_000)),
        ],
        record_from_row,
    )?;
    let mut out = Vec::new();
    for row in rows {
        if let Some(record) = row? {
            out.push(record);
        }
    }
    Ok(out)
}

fn state_key(key: &str) -> String {
    format!("learn.{key}")
}

fn example_json(example: &Option<(ThreadKey, MessageId)>) -> Option<String> {
    example.as_ref().map(|(key, message)| {
        serde_json::json!({
            "account": key.account_id.0,
            "thread": key.thread_id.as_str(),
            "message": message.as_str(),
        })
        .to_string()
    })
}

fn example_from_json(text: Option<String>) -> Option<(ThreadKey, MessageId)> {
    let value: serde_json::Value = serde_json::from_str(&text?).ok()?;
    let key = ThreadKey::new(
        AccountId(value.get("account")?.as_i64()?),
        value.get("thread")?.as_str()?,
    );
    Some((key, MessageId::new(value.get("message")?.as_str()?)))
}

fn origin_name(origin: SuggestionOrigin) -> &'static str {
    match origin {
        SuggestionOrigin::Patterns => "patterns",
        SuggestionOrigin::Ai => "ai",
        SuggestionOrigin::User => "user",
    }
}

fn suggestion_from_row(r: &Row<'_>) -> rusqlite::Result<Option<Suggestion>> {
    let kind: String = r.get(1)?;
    let state: String = r.get(9)?;
    let (Some(kind), Some(state)) = (SuggestionKind::parse(&kind), SuggestionState::parse(&state))
    else {
        return Ok(None);
    };
    Ok(Some(Suggestion {
        id: r.get(0)?,
        kind,
        account: r.get::<_, Option<i64>>(2)?.map(AccountId),
        target: r.get(3)?,
        label: r.get::<_, Option<String>>(4)?.map(LabelId::new),
        label_name: r.get(5)?,
        reason: r.get(6)?,
        confidence: r.get(7)?,
        evidence: r.get::<_, i64>(8)?.clamp(0, i64::from(u32::MAX)) as u32,
        state,
        origin: match r.get::<_, String>(10)?.as_str() {
            "ai" => SuggestionOrigin::Ai,
            "user" => SuggestionOrigin::User,
            _ => SuggestionOrigin::Patterns,
        },
        created_at: Timestamp(r.get(11)?),
        updated_at: Timestamp(r.get(12)?),
        example: example_from_json(r.get(13)?),
    }))
}

fn rule_origin_name(origin: RuleOrigin) -> &'static str {
    match origin {
        RuleOrigin::Accepted => "accepted",
        RuleOrigin::Auto => "auto",
    }
}

fn json_err(e: serde_json::Error) -> Error {
    Error::Storage(format!("learned rule: {e}"))
}

/// The `matcher` column. A rule without conditions is stored exactly as
/// before narrowing existed (`{"match":"sender","value":"a@b.c"}`); a
/// narrowed one as `{"match":"narrowed","value":{"base":…,"conditions":…}}`,
/// which an older build cannot read and therefore leaves alone (rather
/// than applying it to every message from the sender).
fn matcher_json(matcher: &RuleMatch, conditions: &RuleConditions) -> Result<String> {
    if conditions.is_empty() {
        return serde_json::to_string(matcher).map_err(json_err);
    }
    serde_json::to_string(&serde_json::json!({
        "match": "narrowed",
        "value": { "base": matcher, "conditions": conditions },
    }))
    .map_err(json_err)
}

fn matcher_from_json(text: &str) -> Option<(RuleMatch, RuleConditions)> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("match").and_then(|m| m.as_str()) == Some("narrowed") {
        let inner = value.get("value")?;
        let base = serde_json::from_value(inner.get("base")?.clone()).ok()?;
        let conditions = serde_json::from_value(inner.get("conditions")?.clone()).ok()?;
        return Some((base, conditions));
    }
    Some((
        serde_json::from_value(value).ok()?,
        RuleConditions::default(),
    ))
}

/// id, account, matcher, action, origin, suggestion, created_at.
type RuleRow = (i64, i64, String, String, String, Option<String>, i64);

impl LearningStore for SqliteStore {
    fn append_activity(&self, records: &[ActivityRecord]) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        self.write(|c| append(c, records))
    }

    fn list_activity(&self, filter: &ActivityFilter) -> Result<Vec<ActivityRecord>> {
        self.read(|c| list(c, filter))
    }

    fn prune_activity(&self, before: Timestamp) -> Result<u64> {
        self.write(|c| {
            Ok(c.prepare_cached("DELETE FROM activity WHERE ts < ?1")?
                .execute([before.0])? as u64)
        })
    }

    fn clear_activity(&self) -> Result<u64> {
        self.write(|c| Ok(c.execute("DELETE FROM activity", [])? as u64))
    }

    fn learn_state(&self, key: &str) -> Result<Option<String>> {
        self.get_setting(&state_key(key))
    }

    fn set_learn_state(&self, key: &str, value: &str) -> Result<()> {
        self.set_setting(&state_key(key), value)
    }

    fn list_suggestions(&self) -> Result<Vec<Suggestion>> {
        self.read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT id, kind, account_id, target, label, label_name, reason, confidence,
                        evidence, state, origin, created_at, updated_at, example
                 FROM learn_suggestions ORDER BY confidence DESC, id",
            )?;
            let rows = stmt.query_map([], suggestion_from_row)?;
            let mut out = Vec::new();
            for row in rows {
                if let Some(s) = row? {
                    out.push(s);
                }
            }
            Ok(out)
        })
    }

    fn upsert_suggestion(&self, s: &Suggestion) -> Result<()> {
        self.write(|c| {
            c.prepare_cached(
                "INSERT INTO learn_suggestions (id, kind, account_id, target, label, label_name,
                     reason, confidence, evidence, state, origin, created_at, updated_at, example)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 ON CONFLICT(id) DO UPDATE SET
                     kind = excluded.kind, account_id = excluded.account_id,
                     target = excluded.target, label = excluded.label,
                     label_name = excluded.label_name, reason = excluded.reason,
                     confidence = excluded.confidence, evidence = excluded.evidence,
                     state = excluded.state, origin = excluded.origin,
                     updated_at = excluded.updated_at, example = excluded.example",
            )?
            .execute(params![
                s.id,
                s.kind.as_str(),
                s.account.map(|a| a.0),
                s.target,
                s.label.as_ref().map(LabelId::as_str),
                s.label_name,
                s.reason,
                s.confidence,
                i64::from(s.evidence),
                s.state.as_str(),
                origin_name(s.origin),
                s.created_at.0,
                s.updated_at.0,
                example_json(&s.example),
            ])?;
            Ok(())
        })
    }

    fn delete_suggestion(&self, id: &str) -> Result<bool> {
        self.write(|c| Ok(c.execute("DELETE FROM learn_suggestions WHERE id = ?1", [id])? > 0))
    }

    fn list_rules(&self) -> Result<Vec<LearnedRule>> {
        let rows: Vec<RuleRow> = self.read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT id, account_id, matcher, action, origin, suggestion, created_at
                     FROM learn_rules ORDER BY id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let mut out = Vec::new();
        for (id, account, matcher, action, origin, suggestion, created_at) in rows {
            // A rule this build cannot read is left alone, not misapplied.
            let (Some((matcher, conditions)), Ok(action)) =
                (matcher_from_json(&matcher), serde_json::from_str(&action))
            else {
                continue;
            };
            out.push(LearnedRule {
                id,
                account: AccountId(account),
                matcher,
                conditions,
                action,
                origin: if origin == "auto" {
                    RuleOrigin::Auto
                } else {
                    RuleOrigin::Accepted
                },
                suggestion,
                created_at: Timestamp(created_at),
            });
        }
        Ok(out)
    }

    fn add_rule(&self, rule: &LearnedRule) -> Result<i64> {
        rule.validate()?;
        let matcher = matcher_json(&rule.matcher, &rule.conditions)?;
        let action = serde_json::to_string(&rule.action).map_err(json_err)?;
        self.write(|c| {
            c.prepare_cached(
                "INSERT INTO learn_rules (account_id, matcher, action, origin, suggestion, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                rule.account.0,
                matcher,
                action,
                rule_origin_name(rule.origin),
                rule.suggestion,
                rule.created_at.0,
            ])?;
            Ok(c.last_insert_rowid())
        })
    }

    fn delete_rule(&self, id: i64) -> Result<bool> {
        self.write(|c| Ok(c.execute("DELETE FROM learn_rules WHERE id = ?1", [id])? > 0))
    }

    fn append_run(&self, run: &HeartbeatRun) -> Result<i64> {
        self.write(|c| {
            c.prepare_cached(
                "INSERT INTO learn_runs (started_at, duration_ms, deep, ai, notified, summary)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                run.started_at.0,
                run.duration_ms.min(i64::MAX as u64) as i64,
                run.deep,
                run.ai,
                run.notified,
                run.summary,
            ])?;
            let id = c.last_insert_rowid();
            c.prepare_cached(
                "DELETE FROM learn_runs WHERE id NOT IN
                     (SELECT id FROM learn_runs ORDER BY id DESC LIMIT ?1)",
            )?
            .execute([i64::from(RUN_HISTORY_KEEP)])?;
            Ok(id)
        })
    }

    fn list_runs(&self, limit: u32) -> Result<Vec<HeartbeatRun>> {
        self.read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT id, started_at, duration_ms, deep, ai, notified, summary
                 FROM learn_runs ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map([i64::from(limit.clamp(1, 1000))], |r| {
                Ok(HeartbeatRun {
                    id: r.get(0)?,
                    started_at: Timestamp(r.get(1)?),
                    duration_ms: r.get::<_, i64>(2)?.max(0) as u64,
                    deep: r.get(3)?,
                    ai: r.get(4)?,
                    notified: r.get(5)?,
                    summary: r.get(6)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::filters::FilterAction;
    use rumomail_core::model::NewAccount;
    use rumomail_core::store::MailStore;

    fn store_with_account() -> (SqliteStore, AccountId) {
        let s = SqliteStore::open_in_memory().unwrap();
        let a = s
            .insert_account(&NewAccount::gmail_api("me@example.com", "Me"))
            .unwrap()
            .id;
        (s, a)
    }

    fn record(a: AccountId, ts: i64, kind: ActivityKind, sender: &str) -> ActivityRecord {
        let mut r = ActivityRecord::new(Timestamp(ts), kind, ActivitySource::Keyboard);
        r.account = Some(a);
        r.thread = Some(ThreadId::new(format!("t{ts}")));
        r.sender = Some(sender.into());
        r.domain = sender.split_once('@').map(|(_, d)| d.to_owned());
        r.subject = "Hello".into();
        r.labels = vec![LabelId::new("INBOX"), LabelId::new("UNREAD")];
        r
    }

    #[test]
    fn the_viewer_sees_newest_moments_first_and_the_heartbeat_reads_forward() {
        let (s, a) = store_with_account();
        s.append_activity(&[record(a, 5_000, ActivityKind::Seen, "a@x.io")])
            .unwrap();
        // Derived later, describing an earlier moment.
        let mut ignored = record(a, 1_000, ActivityKind::Ignored, "b@x.io");
        ignored.source = ActivitySource::Derived;
        s.append_activity(&[ignored]).unwrap();
        let newest = s
            .list_activity(&ActivityFilter {
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            newest.iter().map(|r| r.ts.0).collect::<Vec<_>>(),
            vec![5_000, 1_000]
        );
        let forward = s
            .list_activity(&ActivityFilter {
                after_id: Some(0),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            forward.iter().map(|r| r.kind).collect::<Vec<_>>(),
            vec![ActivityKind::Seen, ActivityKind::Ignored]
        );
    }

    #[test]
    fn activity_round_trips_filters_and_prunes() {
        let (s, a) = store_with_account();
        let mut seen = record(a, 1_000, ActivityKind::Seen, "news@letter.io");
        seen.value = Some("4200".into());
        seen.newsletter = true;
        seen.list = Some("letter.io".into());
        let mut mcp = record(a, 2_000, ActivityKind::Archived, "boss@work.com");
        mcp.source = ActivitySource::Mcp;
        let rows = [
            seen.clone(),
            mcp,
            record(a, 3_000, ActivityKind::Trashed, "news@letter.io"),
        ];
        assert_eq!(s.append_activity(&rows).unwrap(), 3);
        let all = s
            .list_activity(&ActivityFilter {
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].kind, ActivityKind::Trashed, "newest first");
        let back = all.iter().find(|r| r.kind == ActivityKind::Seen).unwrap();
        assert_eq!(back.dwell_ms(), Some(4200));
        assert!(back.newsletter && back.was_unread());
        assert_eq!(back.labels, seen.labels);
        assert_eq!(back.list.as_deref(), Some("letter.io"));

        let by = |f: ActivityFilter| s.list_activity(&f).unwrap().len();
        assert_eq!(
            by(ActivityFilter {
                source: Some(ActivitySource::Mcp),
                limit: 10,
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            by(ActivityFilter {
                sender: Some("LETTER".into()),
                limit: 10,
                ..Default::default()
            }),
            2
        );
        let first = all.last().unwrap().id;
        let after = s
            .list_activity(&ActivityFilter {
                after_id: Some(first),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(after.len(), 2);
        assert!(after[0].id < after[1].id, "oldest first after a checkpoint");

        assert_eq!(s.prune_activity(Timestamp(2_500)).unwrap(), 2);
        assert_eq!(
            by(ActivityFilter {
                limit: 10,
                ..Default::default()
            }),
            1
        );
        assert_eq!(s.clear_activity().unwrap(), 1);
        assert_eq!(
            by(ActivityFilter {
                limit: 10,
                ..Default::default()
            }),
            0
        );
    }

    #[test]
    fn removing_an_account_removes_its_activity_and_rules() {
        let (s, a) = store_with_account();
        s.append_activity(&[record(a, 1, ActivityKind::Archived, "x@y.z")])
            .unwrap();
        let rule = LearnedRule {
            id: 0,
            account: a,
            matcher: RuleMatch::Sender("x@y.z".into()),
            conditions: RuleConditions::default(),
            action: FilterAction {
                add_label_ids: vec![LabelId::new("Label_1")],
                ..Default::default()
            },
            origin: RuleOrigin::Auto,
            suggestion: Some("auto_label:1:x@y.z:Label_1".into()),
            created_at: Timestamp(5),
        };
        let id = s.add_rule(&rule).unwrap();
        let rules = s.list_rules().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].id, id);
        assert_eq!(rules[0].matcher, rule.matcher);
        assert_eq!(rules[0].origin, RuleOrigin::Auto);
        s.delete_account(a).unwrap();
        assert!(s.list_rules().unwrap().is_empty());
        assert!(
            s.list_activity(&ActivityFilter {
                limit: 5,
                ..Default::default()
            })
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn rules_written_before_narrowing_still_load_and_narrowed_ones_round_trip() {
        let (s, a) = store_with_account();
        // Rows exactly as the previous build wrote them.
        s.write(|c| {
            c.execute(
                "INSERT INTO learn_rules (account_id, matcher, action, origin, suggestion, created_at)
                 VALUES (?1, '{\"match\":\"domain\",\"value\":\"ci.dev\"}',
                         '{\"remove_label_ids\":[\"INBOX\"]}', 'accepted', 'skip_inbox:1:ci.dev', 7)",
                [a.0],
            )?;
            Ok(())
        })
        .unwrap();
        let old = s.list_rules().unwrap();
        assert_eq!(old.len(), 1, "{old:?}");
        assert_eq!(old[0].matcher, RuleMatch::Domain("ci.dev".into()));
        assert!(old[0].conditions.is_empty());
        assert_eq!(old[0].action.remove_label_ids, vec![LabelId::new("INBOX")]);

        // A plain rule is still written in the old shape.
        let mut rule = old[0].clone();
        rule.id = 0;
        let plain = matcher_json(&rule.matcher, &rule.conditions).unwrap();
        assert_eq!(plain, r#"{"match":"domain","value":"ci.dev"}"#);

        // A narrowed one round-trips, and an older build (which reads the
        // column as a bare RuleMatch) refuses it instead of misapplying it.
        rule.matcher = RuleMatch::Domain("uber.com".into());
        rule.conditions = RuleConditions {
            subject_any: vec!["receipt".into()],
            to: Some("me+rides@example.com".into()),
        };
        let id = s.add_rule(&rule).unwrap();
        let back = s.list_rules().unwrap();
        let narrowed = back.iter().find(|r| r.id == id).unwrap();
        assert_eq!(narrowed.conditions, rule.conditions);
        assert_eq!(narrowed.matcher, rule.matcher);
        let stored = matcher_json(&rule.matcher, &rule.conditions).unwrap();
        assert!(
            serde_json::from_str::<RuleMatch>(&stored).is_err(),
            "{stored}"
        );
        // Unreadable rows are skipped, not misread.
        assert!(matcher_from_json(r#"{"match":"subject","value":"x"}"#).is_none());
    }

    #[test]
    fn suggestions_runs_and_state_persist() {
        let (s, a) = store_with_account();
        let mut sug = Suggestion {
            id: Suggestion::key(SuggestionKind::Unsubscribe, Some(a), "n@l.io", None),
            kind: SuggestionKind::Unsubscribe,
            account: Some(a),
            target: "n@l.io".into(),
            label: None,
            label_name: None,
            reason: "You ignored 14 of 14 emails".into(),
            confidence: 0.9,
            evidence: 14,
            state: SuggestionState::Open,
            origin: SuggestionOrigin::Patterns,
            created_at: Timestamp(1),
            updated_at: Timestamp(1),
            example: Some((ThreadKey::new(a, "t1"), MessageId::new("m1"))),
        };
        s.upsert_suggestion(&sug).unwrap();
        sug.state = SuggestionState::Dismissed;
        sug.updated_at = Timestamp(9);
        s.upsert_suggestion(&sug).unwrap();
        let back = s.list_suggestions().unwrap();
        assert_eq!(back, vec![sug.clone()]);
        assert!(s.delete_suggestion(&sug.id).unwrap());
        // "Tell RumoMail": a revised original and the user's own mark-read
        // rule, in the same columns (no migration).
        let mut original = sug.clone();
        original.state = SuggestionState::Revised;
        let mut typed = sug.clone();
        typed.id = Suggestion::key(SuggestionKind::MarkRead, Some(a), "n@l.io", None);
        typed.kind = SuggestionKind::MarkRead;
        typed.state = SuggestionState::Accepted;
        typed.origin = SuggestionOrigin::User;
        s.upsert_suggestion(&original).unwrap();
        s.upsert_suggestion(&typed).unwrap();
        let mut back = s.list_suggestions().unwrap();
        back.sort_by(|x, y| x.id.cmp(&y.id));
        assert_eq!(back, vec![typed.clone(), original.clone()]);
        s.delete_suggestion(&typed.id).unwrap();
        s.delete_suggestion(&original.id).unwrap();

        for i in 0..(RUN_HISTORY_KEEP + 5) {
            s.append_run(&HeartbeatRun {
                id: 0,
                started_at: Timestamp(i64::from(i)),
                duration_ms: 3,
                deep: i == 0,
                ai: false,
                notified: false,
                summary: format!("run {i}"),
            })
            .unwrap();
        }
        let runs = s.list_runs(1000).unwrap();
        assert_eq!(runs.len(), RUN_HISTORY_KEEP as usize);
        assert_eq!(runs[0].summary, format!("run {}", RUN_HISTORY_KEEP + 4));

        assert_eq!(s.learn_state("checkpoint").unwrap(), None);
        s.set_learn_state("checkpoint", "42").unwrap();
        assert_eq!(s.learn_state("checkpoint").unwrap().as_deref(), Some("42"));
    }

    #[test]
    fn a_v8_database_upgrades_to_v9_and_keeps_its_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("romail.db");
        {
            let s = SqliteStore::open(&path).unwrap();
            s.set_setting("ui.theme", "dark").unwrap();
        }
        {
            // Rewind to v8 as an older build left it: no learning tables.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "DROP TABLE activity; DROP TABLE learn_suggestions; DROP TABLE learn_rules;
                 DROP TABLE learn_runs; PRAGMA user_version = 8;",
            )
            .unwrap();
        }
        let s = SqliteStore::open(&path).unwrap();
        assert_eq!(s.schema_version().unwrap(), crate::SCHEMA_VERSION);
        assert_eq!(s.get_setting("ui.theme").unwrap().as_deref(), Some("dark"));
        let a = s
            .insert_account(&NewAccount::gmail_api("me@example.com", "Me"))
            .unwrap()
            .id;
        s.append_activity(&[record(a, 1, ActivityKind::Seen, "a@b.c")])
            .unwrap();
        assert_eq!(
            s.list_activity(&ActivityFilter {
                limit: 5,
                ..Default::default()
            })
            .unwrap()
            .len(),
            1
        );
    }
}

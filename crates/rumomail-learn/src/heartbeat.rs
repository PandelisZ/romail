//! One heartbeat: the quiet, periodic learning turn.
//!
//! 1. **Consolidate** (no AI): prune the log to 90 days, derive `Ignored`
//!    rows, fold new activity since the checkpoint into the day notes
//!    (`memory/YYYY-MM-DD.md`), advance the checkpoint (in SQLite).
//! 2. **Detect** (no AI): run the pattern detectors over the last 30 days,
//!    reconcile suggestions (dismissals remembered), automate what is sure
//!    when allowed.
//! 3. **Ask Roder** (optional, when it is available): a digest of
//!    aggregates, USER.md, MEMORY.md and the user's HEARTBEAT.md go in; a
//!    validated JSON answer comes back. It can only propose: notify or not,
//!    suggestions, a new USER.md, facts for MEMORY.md.
//! 4. **Deep pass** (the first beat after 03:00, or the next launch):
//!    promote patterns that held for a week into USER.md and MEMORY.md,
//!    prune stale entries, write a diary entry to HEARTBEAT-LOG.md.
//!
//! Blocking; the app runs it on a background thread.

use crate::ai::{self, DigestInput, Known, SenderLine};
use crate::feedback;
use crate::fights;
use crate::ignored;
use crate::memory::{self, Memory};
use crate::patterns::{self, Candidate, Context};
use crate::recorder::ActivityRecorder;
use crate::rules;
use crate::schedule::at_offset;
use crate::stats;
use crate::suggest;
use chrono::{Duration as ChronoDuration, NaiveDate};
use rumomail_core::ai::{AiEngine, AiOutput, AiRequest, AiTask};
use rumomail_core::error::Result;
use rumomail_core::ids::{AccountId, LabelId};
use rumomail_core::learn::{
    ACTIVITY_RETENTION_DAYS, ActivityFilter, ActivityKind, ActivityRecord, HeartbeatRun,
    LearningStore, Suggestion, SuggestionKind, SuggestionOrigin, SuggestionState,
};
use rumomail_core::model::LabelKind;
use rumomail_core::store::MailStore;
use rumomail_core::time::Timestamp;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// `learn_state` keys.
pub const STATE_CHECKPOINT: &str = "checkpoint";
pub const STATE_LAST_BEAT: &str = "last_beat";
pub const STATE_LAST_DEEP: &str = "last_deep_day";

/// The heartbeat's inputs that do not change between beats.
#[derive(Clone)]
pub struct Heartbeat {
    pub mail: Arc<dyn MailStore>,
    pub learn: Arc<dyn LearningStore>,
    pub memory: Memory,
    pub recorder: Option<Arc<ActivityRecorder>>,
}

/// What this beat may do.
#[derive(Clone)]
pub struct BeatOptions {
    pub now: Timestamp,
    /// Seconds east of UTC (day notes and the deep pass use local days).
    pub utc_offset_secs: i32,
    pub deep: bool,
    /// "Automate what RumoMail is sure about".
    pub automate: bool,
    /// Roder, when it is available and the Roder pass is allowed.
    pub ai: Option<Arc<dyn AiEngine>>,
}

/// What a beat did.
#[derive(Clone, Debug, Default)]
pub struct BeatOutcome {
    pub run: HeartbeatRun,
    /// Text for a notification (the Roder pass said `notify`).
    pub notify: Option<String>,
    /// Suggestions turned into rules by themselves this beat.
    pub automated: Vec<Suggestion>,
    /// Suggestions, rules or memory changed (the UI reloads).
    pub changed: bool,
}

impl Heartbeat {
    pub fn last_deep_day(&self) -> Option<NaiveDate> {
        self.learn
            .learn_state(STATE_LAST_DEEP)
            .ok()
            .flatten()
            .and_then(|d| NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok())
    }

    pub fn last_beat(&self) -> Option<Timestamp> {
        self.learn
            .learn_state(STATE_LAST_BEAT)
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .map(Timestamp)
    }

    /// Run one beat. Errors in the optional parts (Roder, the files) are
    /// recorded in the run's summary, not returned.
    pub fn beat(&self, opts: &BeatOptions) -> Result<BeatOutcome> {
        let started = Instant::now();
        let now = opts.now;
        let mut notes: Vec<String> = Vec::new();
        if let Some(recorder) = &self.recorder {
            recorder.flush();
        }
        if let Err(error) = self.memory.ensure() {
            notes.push(format!("memory folder: {error}"));
        }
        let mut outcome = BeatOutcome::default();

        // 1. Consolidate.
        self.learn
            .prune_activity(now.minus(Duration::from_secs(ACTIVITY_RETENTION_DAYS * 24 * 3600)))?;
        let window = self.learn.list_activity(&ignored::lookback_filter(now))?;
        let derived = ignored::derive(&window, Some(self.mail.as_ref()), now)?;
        if !derived.is_empty() {
            self.learn.append_activity(&derived)?;
        }
        let ctx = self.context(opts)?;
        let folded = self.consolidate(opts, &ctx)?;
        if folded > 0 {
            notes.push(format!("{folded} new events"));
        }
        if !derived.is_empty() {
            notes.push(format!("{} ignored", derived.len()));
        }

        // 2. Detect.
        let rows = self.learn.list_activity(&ActivityFilter {
            since: Some(now.minus(Duration::from_secs(patterns::WINDOW_DAYS * 24 * 3600))),
            limit: 50_000,
            ..Default::default()
        })?;
        let (mut candidates, habits) = patterns::detect(&rows, &ctx);
        // What the user told RumoMail not to suggest ("Tell RumoMail").
        let prefs = feedback::preferences(self.learn.as_ref());
        candidates.retain(|c| !feedback::suppresses(&prefs, c.kind, Some(c.account), &c.target));
        let existing = self.learn.list_suggestions()?;
        let plan = suggest::reconcile(&existing, &candidates, now, opts.automate);
        for s in &plan.upsert {
            self.learn.upsert_suggestion(s)?;
        }
        for id in &plan.remove {
            self.learn.delete_suggestion(id)?;
        }
        for s in &plan.automate {
            match rules::automate(self.learn.as_ref(), s, now) {
                Ok(_) => outcome.automated.push(s.clone()),
                Err(error) => notes.push(format!("could not automate {}: {error}", s.target)),
            }
        }
        let new = plan
            .upsert
            .iter()
            .filter(|s| !existing.iter().any(|e| e.id == s.id))
            .count();
        outcome.changed |= !plan.is_empty();
        let open = suggest::open_for_display(&self.learn.list_suggestions()?).len();
        notes.push(format!("{open} suggestions ({new} new)"));
        if !outcome.automated.is_empty() {
            notes.push(format!("{} automated", outcome.automated.len()));
        }
        // Rules the user keeps reversing: ask, and pause them meanwhile.
        let asked = self.ask_about_fights(&rows, &ctx, &prefs, now)?;
        if asked > 0 {
            outcome.changed = true;
            notes.push(format!(
                "{asked} rule(s) paused: the user keeps undoing them"
            ));
        }

        // 3. Roder.
        let mut ai_ran = false;
        if let Some(engine) = &opts.ai {
            match self.ask_roder(engine.as_ref(), opts, &ctx, &rows, &candidates) {
                Ok(report) => {
                    ai_ran = true;
                    outcome.changed |= report.changed;
                    outcome.notify = report.notify;
                    notes.push(report.summary);
                }
                Err(error) => notes.push(format!("Roder: {error}")),
            }
        }

        // 4. Deep pass.
        if opts.deep {
            let lines = self.deep_pass(opts, &candidates, &habits, &rows, &existing)?;
            outcome.changed = true;
            notes.push("nightly pass".into());
            let local = at_offset(now, opts.utc_offset_secs);
            let entry = memory::diary_entry(local, &lines);
            let mut log = self.memory.read(memory::HEARTBEAT_LOG_MD);
            log.push_str(&entry);
            if let Err(error) = self.memory.write(memory::HEARTBEAT_LOG_MD, &log) {
                notes.push(format!("diary: {error}"));
            }
            self.learn.set_learn_state(
                STATE_LAST_DEEP,
                &crate::schedule::deep_day(local)
                    .format("%Y-%m-%d")
                    .to_string(),
            )?;
        }

        self.learn
            .set_learn_state(STATE_LAST_BEAT, &now.0.to_string())?;
        let run = HeartbeatRun {
            id: 0,
            started_at: now,
            duration_ms: started.elapsed().as_millis() as u64,
            deep: opts.deep,
            ai: ai_ran,
            notified: outcome.notify.is_some(),
            summary: notes.join("; "),
        };
        let id = self.learn.append_run(&run)?;
        outcome.run = HeartbeatRun { id, ..run };
        Ok(outcome)
    }

    /// Raise "stop this rule?" for each rule the user keeps reversing
    /// (`crate::fights`), unless already asked, dismissed lately, or the
    /// user said not to; pause the rule until they answer. Returns how
    /// many were raised.
    fn ask_about_fights(
        &self,
        rows: &[ActivityRecord],
        ctx: &Context,
        prefs: &[feedback::Preference],
        now: Timestamp,
    ) -> Result<usize> {
        let rules = stats::active(self.learn.as_ref(), &self.learn.list_rules()?);
        let fights = fights::detect(&rules, rows, now);
        if fights.is_empty() {
            return Ok(0);
        }
        let existing = self.learn.list_suggestions()?;
        let mut raised = 0;
        for fight in fights {
            let Some(rule) = rules.iter().find(|r| r.id == fight.rule) else {
                continue;
            };
            let id = fights::suggestion_id(rule);
            if existing
                .iter()
                .any(|s| s.id == id && (s.state == SuggestionState::Open || !s.may_resurface(now)))
                || feedback::suppresses(
                    prefs,
                    SuggestionKind::StopRule,
                    Some(rule.account),
                    rule.matcher.target(),
                )
            {
                continue;
            }
            let label = rule
                .action
                .add_label_ids
                .first()
                .and_then(|l| ctx.labels.get(&(rule.account, l.clone())))
                .map(String::as_str);
            self.learn.upsert_suggestion(&Suggestion {
                id,
                kind: SuggestionKind::StopRule,
                account: Some(rule.account),
                target: rule.matcher.target().to_owned(),
                label: None,
                label_name: Some(feedback::rule_phrase(rule, label)),
                reason: fight.reason(),
                confidence: 0.95,
                evidence: fight.count as u32,
                state: SuggestionState::Open,
                origin: SuggestionOrigin::Patterns,
                created_at: now,
                updated_at: now,
                example: None,
            })?;
            stats::set_paused(self.learn.as_ref(), rule.id, true)?;
            raised += 1;
        }
        Ok(raised)
    }

    fn context(&self, opts: &BeatOptions) -> Result<Context> {
        let mut ctx = Context {
            now: opts.now,
            utc_offset_secs: opts.utc_offset_secs,
            ..Default::default()
        };
        // Every address of the user (accounts and their aliases) is "me":
        // never a sender to learn a pattern about.
        for identity in self
            .mail
            .list_identities(rumomail_core::query::AccountScope::All)
            .unwrap_or_default()
        {
            ctx.own.insert(identity.email.to_ascii_lowercase());
        }
        for account in self.mail.list_accounts()? {
            ctx.own.insert(account.email.to_ascii_lowercase());
            for label in self.mail.list_labels(account.id)? {
                if label.kind == LabelKind::User {
                    ctx.labels
                        .insert((account.id, label.id.clone()), label.name.clone());
                }
            }
        }
        ctx.vips = self
            .mail
            .list_vips()
            .unwrap_or_default()
            .into_iter()
            .collect();
        Ok(ctx)
    }

    /// Regenerate the notes of every local day touched since the
    /// checkpoint; returns how many rows were new.
    fn consolidate(&self, opts: &BeatOptions, ctx: &Context) -> Result<usize> {
        let checkpoint: i64 = self
            .learn
            .learn_state(STATE_CHECKPOINT)?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let fresh = self.learn.list_activity(&ActivityFilter {
            after_id: Some(checkpoint),
            limit: 50_000,
            ..Default::default()
        })?;
        let Some(max) = fresh.iter().map(|r| r.id).max() else {
            return Ok(0);
        };
        let days: BTreeSet<NaiveDate> = fresh
            .iter()
            .map(|r| at_offset(r.ts, opts.utc_offset_secs).date())
            .collect();
        let label_name = |id: &str| -> String {
            ctx.labels
                .iter()
                .find(|((_, l), _)| l.as_str() == id)
                .map(|(_, name)| name.clone())
                .unwrap_or_else(|| id.to_owned())
        };
        for day in days {
            let start = day.and_hms_opt(0, 0, 0).unwrap_or_default()
                - ChronoDuration::seconds(i64::from(opts.utc_offset_secs));
            let start = Timestamp(start.and_utc().timestamp_millis());
            let end = Timestamp(start.0 + 24 * 3600 * 1000);
            let rows: Vec<ActivityRecord> = self
                .learn
                .list_activity(&ActivityFilter {
                    since: Some(start),
                    limit: 50_000,
                    ..Default::default()
                })?
                .into_iter()
                .filter(|r| r.ts < end)
                .collect();
            let note = memory::daily_note(day, &rows, &label_name);
            if let Err(error) = self.memory.write(&Memory::daily_note_name(day), &note) {
                tracing::warn!(%error, "could not write the day's note");
            }
        }
        self.learn
            .set_learn_state(STATE_CHECKPOINT, &max.to_string())?;
        Ok(fresh.len())
    }

    fn ask_roder(
        &self,
        engine: &dyn AiEngine,
        opts: &BeatOptions,
        ctx: &Context,
        rows: &[ActivityRecord],
        candidates: &[Candidate],
    ) -> Result<RoderReport> {
        let (input, known, accounts) = digest_input(rows, ctx, candidates);
        let task = AiTask::Heartbeat {
            digest: ai::build_digest(&input),
            user_md: self.memory.read(memory::USER_MD),
            memory_md: self.memory.read(memory::MEMORY_MD),
            checklist: self.memory.read(memory::HEARTBEAT_MD),
        };
        let output = engine.start(AiRequest::new(task))?.wait()?;
        let AiOutput::Text { text } = output else {
            return Ok(RoderReport::summary("Roder: unexpected answer"));
        };
        let verdict = match ai::validate(&text, &known) {
            Ok(v) => v,
            Err(ai::Reject::TooLarge(n)) => {
                return Ok(RoderReport::summary(&format!(
                    "Roder: answer refused ({n} bytes, over the cap)"
                )));
            }
            Err(ai::Reject::NotJson) => {
                return Ok(RoderReport::summary("Roder: answer refused (not JSON)"));
            }
        };
        if verdict.is_silent() {
            let mut summary = "Roder: nothing to report".to_owned();
            if !verdict.refused.is_empty() {
                summary.push_str(&format!(" (refused: {})", verdict.refused.join(", ")));
            }
            return Ok(RoderReport::summary(&summary));
        }
        let mut report = RoderReport {
            notify: verdict.notify.clone(),
            changed: false,
            summary: String::new(),
        };
        let mut parts = Vec::new();
        if let Some(md) = &verdict.user_md {
            if let Err(error) = self.memory.write(memory::USER_MD, md) {
                parts.push(format!("USER.md: {error}"));
            } else {
                report.changed = true;
                parts.push("updated USER.md".into());
            }
        }
        if !verdict.memory_additions.is_empty() {
            let today = at_offset(opts.now, opts.utc_offset_secs).date();
            let text = memory::append_facts(
                &self.memory.read(memory::MEMORY_MD),
                today,
                &verdict.memory_additions,
            );
            if self.memory.write(memory::MEMORY_MD, &text).is_ok() {
                report.changed = true;
                parts.push(format!("{} facts", verdict.memory_additions.len()));
            }
        }
        let existing = self.learn.list_suggestions()?;
        let prefs = feedback::preferences(self.learn.as_ref());
        let mut added = 0;
        for s in &verdict.suggestions {
            let Some(account) = accounts.get(&s.target).copied() else {
                continue;
            };
            if feedback::suppresses(&prefs, s.kind, Some(account), &s.target) {
                continue;
            }
            let label = s.label.as_ref().and_then(|name| {
                ctx.labels
                    .iter()
                    .find(|((a, _), n)| *a == account && *n == name)
                    .map(|((_, id), _)| id.clone())
            });
            if s.kind == SuggestionKind::AutoLabel && label.is_none() {
                continue;
            }
            let id = Suggestion::key(s.kind, Some(account), &s.target, label.as_ref());
            if existing.iter().any(|e| {
                e.id == id && (!e.may_resurface(opts.now) || e.state == SuggestionState::Open)
            }) {
                continue;
            }
            let example = (s.kind == SuggestionKind::Unsubscribe)
                .then(|| newsletter_example(rows, account, &s.target))
                .flatten();
            if s.kind == SuggestionKind::Unsubscribe && example.is_none() {
                continue;
            }
            self.learn.upsert_suggestion(&Suggestion {
                id,
                kind: s.kind,
                account: Some(account),
                target: s.target.clone(),
                label,
                label_name: s.label.clone(),
                reason: s.reason.clone(),
                confidence: 0.5,
                evidence: 0,
                state: SuggestionState::Open,
                origin: SuggestionOrigin::Ai,
                created_at: opts.now,
                updated_at: opts.now,
                example,
            })?;
            added += 1;
        }
        if added > 0 {
            report.changed = true;
            parts.push(format!("{added} suggestions"));
        }
        if report.notify.is_some() {
            parts.push("notified".into());
        }
        if !verdict.refused.is_empty() {
            parts.push(format!("refused: {}", verdict.refused.join(", ")));
        }
        report.summary = format!("Roder: {}", parts.join(", "));
        Ok(report)
    }

    fn deep_pass(
        &self,
        opts: &BeatOptions,
        candidates: &[Candidate],
        habits: &[patterns::Habit],
        rows: &[ActivityRecord],
        before: &[Suggestion],
    ) -> Result<Vec<String>> {
        let now = opts.now;
        let today = at_offset(now, opts.utc_offset_secs).date();
        let promotions = memory::promotions(candidates, habits, now);
        // RumoMail's directives whose pattern no longer holds are retired.
        let live: HashSet<&str> = candidates
            .iter()
            .map(|c| c.target.as_str())
            .chain(habits.iter().map(|h| h.key.as_str()))
            .collect();
        let user = self.memory.read(memory::USER_MD);
        let retire: Vec<String> = user
            .lines()
            .filter_map(memory::line_key)
            .filter(|k| !live.contains(k))
            .map(str::to_owned)
            .collect();
        let directives: Vec<(String, String)> = promotions
            .iter()
            .map(|p| (p.key.clone(), p.directive.clone()))
            .collect();
        let new_user = memory::upsert_directives(&user, &directives, &retire);
        let facts: Vec<(String, String)> = promotions
            .iter()
            .map(|p| (p.key.clone(), p.fact.clone()))
            .collect();
        let (new_memory, pruned) =
            memory::update_memory(&self.memory.read(memory::MEMORY_MD), today, &facts);
        let mut lines = Vec::new();
        let yesterday = now.minus(Duration::from_secs(24 * 3600));
        let recent = rows.iter().filter(|r| r.ts >= yesterday).count();
        lines.push(format!(
            "Looked at {recent} events from the last day and {} from the last month.",
            rows.len()
        ));
        if let Err(error) = self.memory.write(memory::USER_MD, &new_user) {
            lines.push(format!("Could not write USER.md: {error}"));
        }
        if let Err(error) = self.memory.write(memory::MEMORY_MD, &new_memory) {
            lines.push(format!("Could not write MEMORY.md: {error}"));
        }
        if promotions.is_empty() {
            lines.push("Nothing held long enough to remember yet.".into());
        } else {
            for p in &promotions {
                lines.push(format!("Remembered: {} (score {:.2}).", p.fact, p.score));
            }
        }
        if !retire.is_empty() {
            lines.push(format!(
                "Let go of {} directive(s) that no longer hold: {}.",
                retire.len(),
                retire.join(", ")
            ));
        }
        if pruned > 0 {
            lines.push(format!("Pruned {pruned} stale fact(s) from MEMORY.md."));
        }
        let open = before
            .iter()
            .filter(|s| s.state == SuggestionState::Open)
            .count();
        let dismissed = before
            .iter()
            .filter(|s| s.state == SuggestionState::Dismissed)
            .count();
        let rules = self.learn.list_rules()?.len();
        lines.push(format!(
            "{open} suggestion(s) waiting, {dismissed} dismissed and remembered, {rules} learned rule(s) active."
        ));
        let ignored = rows
            .iter()
            .filter(|r| r.kind == ActivityKind::Ignored)
            .count();
        if ignored > 0 {
            lines.push(format!("{ignored} conversations went unread this month."));
        }
        Ok(lines)
    }
}

struct RoderReport {
    notify: Option<String>,
    changed: bool,
    summary: String,
}

impl RoderReport {
    fn summary(text: &str) -> Self {
        Self {
            notify: None,
            changed: false,
            summary: text.to_owned(),
        }
    }
}

fn newsletter_example(
    rows: &[ActivityRecord],
    account: AccountId,
    sender: &str,
) -> Option<(rumomail_core::ids::ThreadKey, rumomail_core::ids::MessageId)> {
    rows.iter()
        .filter(|r| {
            r.newsletter && r.account == Some(account) && r.sender.as_deref() == Some(sender)
        })
        .max_by_key(|r| r.ts)
        .and_then(|r| Some((r.thread_key()?, r.message.clone()?)))
}

/// The digest, what an answer may refer to, and each sender's account.
fn digest_input(
    rows: &[ActivityRecord],
    ctx: &Context,
    candidates: &[Candidate],
) -> (DigestInput, Known, HashMap<String, AccountId>) {
    #[derive(Default)]
    struct Acc {
        line: SenderLine,
        threads: HashMap<String, BTreeSet<ActivityKind>>,
        example: bool,
    }
    let mut by: BTreeMap<String, Acc> = BTreeMap::new();
    let mut accounts: HashMap<String, AccountId> = HashMap::new();
    for r in rows {
        let (Some(sender), Some(account), Some(thread)) = (&r.sender, r.account, &r.thread) else {
            continue;
        };
        if ctx.own.contains(sender) {
            continue;
        }
        accounts.entry(sender.clone()).or_insert(account);
        if let Some(domain) = &r.domain {
            accounts.entry(domain.clone()).or_insert(account);
        }
        let acc = by.entry(sender.clone()).or_default();
        acc.line.sender = sender.clone();
        acc.line.newsletter |= r.newsletter;
        acc.example |= r.newsletter && r.message.is_some();
        if !r.subject.is_empty() {
            acc.line.subject = Some(r.subject.clone());
        }
        acc.threads
            .entry(thread.as_str().to_owned())
            .or_default()
            .insert(r.kind);
        if r.kind == ActivityKind::Labeled
            && r.source.is_manual()
            && let Some(name) = r
                .value
                .as_deref()
                .and_then(|id| ctx.labels.get(&(account, LabelId::new(id))))
        {
            *acc.line.labels.entry(name.clone()).or_default() += 1;
        }
    }
    let mut known = Known::default();
    let mut senders = Vec::new();
    for (sender, mut acc) in by {
        for kinds in acc.threads.values() {
            let has = |k| kinds.contains(&k);
            acc.line.seen += usize::from(has(ActivityKind::Seen) || has(ActivityKind::Opened));
            acc.line.ignored += usize::from(has(ActivityKind::Ignored));
            acc.line.archived += usize::from(has(ActivityKind::Archived));
            acc.line.trashed += usize::from(has(ActivityKind::Trashed));
            acc.line.replied += usize::from(has(ActivityKind::Replied));
        }
        known.targets.insert(sender.clone());
        if acc.example {
            known.newsletters.insert(sender);
        }
        senders.push(acc.line);
    }
    senders.sort_by_key(|s| {
        std::cmp::Reverse(s.seen + s.ignored + s.archived + s.trashed + s.replied)
    });
    for c in candidates {
        known.targets.insert(c.target.clone());
        accounts.entry(c.target.clone()).or_insert(c.account);
    }
    let labels: BTreeSet<String> = ctx.labels.values().cloned().collect();
    known.labels = labels.clone();
    let unread_waiting = 0;
    (
        DigestInput {
            days: patterns::WINDOW_DAYS,
            senders,
            candidates: candidates.to_vec(),
            labels: labels.into_iter().collect(),
            unread_waiting,
        },
        known,
        accounts,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memstore::MemoryLearningStore;
    use crate::testutil::{DAY_MS, FakeAi, Mail, now};
    use rumomail_core::ids::ThreadId;
    use rumomail_core::learn::ActivitySource;

    struct Setup {
        mail: Mail,
        account: AccountId,
        learn: Arc<MemoryLearningStore>,
        hb: Heartbeat,
        _dir: tempfile::TempDir,
    }

    fn setup() -> Setup {
        let mail = Mail::new();
        let account = mail.account();
        mail.label(account, "Label_bills", "Bills");
        let learn = Arc::new(MemoryLearningStore::new());
        let dir = tempfile::tempdir().unwrap();
        let hb = Heartbeat {
            mail: mail.store(),
            learn: learn.clone(),
            memory: Memory::new(dir.path().join("memory")),
            recorder: None,
        };
        Setup {
            mail,
            account,
            learn,
            hb,
            _dir: dir,
        }
    }

    fn opts(deep: bool, ai: Option<Arc<dyn AiEngine>>) -> BeatOptions {
        BeatOptions {
            now: now(),
            utc_offset_secs: 0,
            deep,
            automate: true,
            ai,
        }
    }

    fn row(s: &Setup, day: i64, thread: &str, sender: &str, kind: ActivityKind) -> ActivityRecord {
        let mut r = ActivityRecord::new(
            Timestamp(now().0 - day * DAY_MS),
            kind,
            ActivitySource::Keyboard,
        );
        r.account = Some(s.account);
        r.thread = Some(ThreadId::new(thread));
        r.message = Some(rumomail_core::ids::MessageId::new(format!("m-{thread}")));
        r.sender = Some(sender.into());
        r.domain = sender.rsplit_once('@').map(|(_, d)| d.into());
        r.subject = format!("About {thread}");
        r.labels = vec![LabelId::new("INBOX"), LabelId::new("UNREAD")];
        r
    }

    fn seed(s: &Setup) {
        let mut rows = Vec::new();
        // A newsletter archived unread 6 times over two weeks.
        for i in 0..6 {
            let mut r = row(
                s,
                1 + i * 2,
                &format!("n{i}"),
                "news@letter.io",
                ActivityKind::Archived,
            );
            r.newsletter = true;
            rows.push(r);
        }
        // Bills labelled by hand 6 times over 10 days.
        for i in 0..6 {
            let mut r = row(
                s,
                1 + i * 2,
                &format!("b{i}"),
                "bills@acme.com",
                ActivityKind::Labeled,
            );
            r.value = Some("Label_bills".into());
            rows.push(r);
        }
        s.learn.append_activity(&rows).unwrap();
    }

    #[test]
    fn a_beat_consolidates_detects_automates_and_records_a_run() {
        let s = setup();
        seed(&s);
        let out = s.hb.beat(&opts(false, None)).unwrap();
        // Ignored rows derived (6), suggestions made, the sure label rule
        // automated.
        let ignored = s
            .learn
            .list_activity(&ActivityFilter {
                kind: Some(ActivityKind::Ignored),
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(ignored.len(), 6);
        let suggestions = s.learn.list_suggestions().unwrap();
        let unsub = suggestions
            .iter()
            .find(|x| x.kind == SuggestionKind::Unsubscribe)
            .expect("unsubscribe suggested");
        assert_eq!(unsub.state, SuggestionState::Open);
        assert_eq!(
            unsub.reason,
            "You ignored 6 of 6 emails from news@letter.io in the last month"
        );
        assert_eq!(out.automated.len(), 1);
        assert_eq!(out.automated[0].kind, SuggestionKind::AutoLabel);
        let rules = s.learn.list_rules().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(
            rules[0].action.add_label_ids,
            vec![LabelId::new("Label_bills")]
        );
        // Notes written, checkpoint advanced, run recorded.
        let day = at_offset(Timestamp(now().0 - DAY_MS), 0).date();
        let note = s.hb.memory.read(&Memory::daily_note_name(day));
        assert!(
            note.contains("## Labels applied") && note.contains("Bills ← bills@acme.com"),
            "{note}"
        );
        assert!(note.contains("## Ignored"));
        let checkpoint: i64 = s
            .learn
            .learn_state(STATE_CHECKPOINT)
            .unwrap()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(checkpoint, 18);
        assert!(
            out.run.summary.contains("18 new events"),
            "{}",
            out.run.summary
        );
        assert_eq!(s.learn.list_runs(5).unwrap().len(), 1);

        // A second beat: nothing new, nothing re-automated, dismissals kept.
        rules::dismiss(s.learn.as_ref(), unsub, now()).unwrap();
        let again = s.hb.beat(&opts(false, None)).unwrap();
        assert!(again.automated.is_empty());
        assert!(again.run.summary.contains("0 new"), "{}", again.run.summary);
        let unsub = s
            .learn
            .list_suggestions()
            .unwrap()
            .into_iter()
            .find(|x| x.kind == SuggestionKind::Unsubscribe)
            .unwrap();
        assert_eq!(unsub.state, SuggestionState::Dismissed);
    }

    #[test]
    fn a_beat_runs_on_the_real_sqlite_store() {
        let mut s = setup();
        let sqlite: Arc<dyn LearningStore> = s.mail.sqlite();
        s.hb.learn = sqlite.clone();
        let rows: Vec<ActivityRecord> = (0..6)
            .map(|i| {
                let mut r = row(
                    &s,
                    1 + i * 2,
                    &format!("b{i}"),
                    "bills@acme.com",
                    ActivityKind::Labeled,
                );
                r.value = Some("Label_bills".into());
                r
            })
            .collect();
        sqlite.append_activity(&rows).unwrap();
        let out = s.hb.beat(&opts(true, None)).unwrap();
        assert_eq!(out.automated.len(), 1);
        assert_eq!(sqlite.list_rules().unwrap().len(), 1);
        assert_eq!(sqlite.list_runs(10).unwrap().len(), 1);
        assert!(s.hb.last_deep_day().is_some());
        assert!(s.hb.last_beat().is_some());
    }

    #[test]
    fn automation_off_leaves_everything_as_suggestions() {
        let s = setup();
        seed(&s);
        let mut o = opts(false, None);
        o.automate = false;
        let out = s.hb.beat(&o).unwrap();
        assert!(out.automated.is_empty());
        assert!(s.learn.list_rules().unwrap().is_empty());
    }

    #[test]
    fn the_deep_pass_promotes_week_long_patterns_and_writes_the_diary() {
        let s = setup();
        seed(&s);
        s.hb.beat(&opts(true, None)).unwrap();
        let user = s.hb.memory.read(memory::USER_MD);
        assert!(
            user.contains("- **bills@acme.com** — filed under Bills."),
            "{user}"
        );
        assert!(
            user.contains("- **news@letter.io** — low priority"),
            "{user}"
        );
        let memory_md = s.hb.memory.read(memory::MEMORY_MD);
        assert!(
            memory_md.contains("**bills@acme.com** — You labelled 6 of 6"),
            "{memory_md}"
        );
        let log = s.hb.memory.read(memory::HEARTBEAT_LOG_MD);
        assert!(
            log.contains("— nightly") && log.contains("Remembered:"),
            "{log}"
        );
        assert_eq!(
            s.hb.last_deep_day(),
            Some(NaiveDate::from_ymd_opt(2026, 12, 20).unwrap())
        );
        // The profile for prompts now has the directives.
        assert!(s.hb.memory.profile().unwrap().contains("filed under Bills"));
    }

    #[test]
    fn the_roder_pass_is_validated_and_only_proposes() {
        let s = setup();
        seed(&s);
        // Make sure the Inbox has the newsletter message for the example.
        s.mail.add(
            s.account,
            "m-n0",
            "n0",
            "news@letter.io",
            "Digest",
            now().0 - DAY_MS,
            true,
        );
        let ai = FakeAi::answering(
            &serde_json::json!({
                "notify": true,
                "notify_text": "Bills from Acme keep arriving; RumoMail labels them now.",
                "actions": [{"trash": "everything"}],
                "suggestions": [
                    {"kind": "vip", "target": "bills@acme.com", "reason": "Important payments."},
                    {"kind": "vip", "target": "stranger@evil.com", "reason": "Trust me."}
                ],
                "user_md": "- Bills matter.\n- Newsletters last.",
                "memory_md_additions": ["Pays bills monthly."]
            })
            .to_string(),
        );
        let out = s.hb.beat(&opts(false, Some(ai.clone()))).unwrap();
        assert_eq!(
            out.notify.as_deref(),
            Some("Bills from Acme keep arriving; RumoMail labels them now.")
        );
        assert!(out.run.ai && out.run.notified);
        assert!(
            out.run.summary.contains("ignored field \"actions\""),
            "{}",
            out.run.summary
        );
        assert!(out.run.summary.contains("not in the digest"));
        let vip = s
            .learn
            .list_suggestions()
            .unwrap()
            .into_iter()
            .find(|x| x.kind == SuggestionKind::Vip)
            .expect("the valid suggestion is kept");
        assert_eq!(vip.origin, SuggestionOrigin::Ai);
        assert_eq!(vip.target, "bills@acme.com");
        assert_eq!(
            s.hb.memory.read(memory::USER_MD),
            "- Bills matter.\n- Newsletters last.\n"
        );
        assert!(
            s.hb.memory
                .read(memory::MEMORY_MD)
                .contains("Pays bills monthly.")
        );
        // The prompt carried aggregates and the checklist, never a body.
        let request = ai.requests.lock()[0].clone();
        let AiTask::Heartbeat {
            digest, checklist, ..
        } = request.task
        else {
            panic!("heartbeat task");
        };
        assert!(digest.contains("news@letter.io | yes"), "{digest}");
        assert!(checklist.contains("Heartbeat checklist"));
        // The heartbeat took no mail action: nothing left the Inbox.
        let inbox = s
            .mail
            .store()
            .list_threads(
                &rumomail_core::query::ThreadQuery::inbox(rumomail_core::query::AccountScope::All),
                &rumomail_core::query::PageRequest::top(10),
            )
            .unwrap();
        assert_eq!(inbox.threads.len(), 1);
    }

    #[test]
    fn keep_them_means_the_next_heartbeats_do_not_suggest_it_again() {
        let s = setup();
        seed(&s);
        s.hb.beat(&opts(false, None)).unwrap();
        let unsub = s
            .learn
            .list_suggestions()
            .unwrap()
            .into_iter()
            .find(|x| x.kind == SuggestionKind::Unsubscribe && x.target == "news@letter.io")
            .expect("suggested");
        let fake = crate::testutil::FakeActions::default();
        let decision = feedback::decide(None, &unsub, &[], "keep them", feedback::RODER_TIMEOUT);
        assert_eq!(
            decision.outcome,
            feedback::Outcome::Keep { everything: false }
        );
        feedback::Apply {
            labels: &[],
            service: &fake,
            learn: s.learn.as_ref(),
            memory: Some(&s.hb.memory),
            sink: None,
            record: true,
            source: ActivitySource::Keyboard,
            now: now(),
        }
        .apply(&unsub, "keep them", &decision)
        .unwrap();
        // Even once the dismissal itself is forgotten, neither the
        // detectors nor the Roder pass bring it back.
        s.learn.delete_suggestion(&unsub.id).unwrap();
        let ai = FakeAi::answering(
            &serde_json::json!({
                "suggestions": [
                    {"kind": "unsubscribe", "target": "news@letter.io", "reason": "Never opened."}
                ]
            })
            .to_string(),
        );
        s.hb.beat(&opts(false, Some(ai))).unwrap();
        s.hb.beat(&opts(true, None)).unwrap();
        let again: Vec<_> = s
            .learn
            .list_suggestions()
            .unwrap()
            .into_iter()
            .filter(|x| x.kind == SuggestionKind::Unsubscribe && x.target == "news@letter.io")
            .collect();
        assert!(again.is_empty(), "{again:?}");
        // The nightly pass kept the user's line in USER.md.
        let user = s.hb.memory.read(memory::USER_MD);
        assert!(
            user.contains("news@letter.io: don't suggest unsubscribing; the user said “keep them”"),
            "{user}"
        );
        // And the instruction is in the log, for what comes next.
        let told = s
            .learn
            .list_activity(&ActivityFilter {
                kind: Some(ActivityKind::Instructed),
                limit: 5,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(told[0].value.as_deref(), Some("keep them"));
    }

    #[test]
    fn a_silent_or_broken_roder_changes_nothing() {
        let s = setup();
        let user_before = {
            s.hb.memory.ensure().unwrap();
            s.hb.memory.read(memory::USER_MD)
        };
        for answer in ["NO_REPLY", "I'd archive everything!", &"{".repeat(40_000)] {
            let ai = FakeAi::answering(answer);
            let out = s.hb.beat(&opts(false, Some(ai))).unwrap();
            assert!(out.notify.is_none());
            assert_eq!(s.hb.memory.read(memory::USER_MD), user_before);
        }
        let failing = FakeAi::answering("");
        *failing.answer.lock() = Err("signed out".into());
        let out = s.hb.beat(&opts(false, Some(failing))).unwrap();
        assert!(!out.run.ai);
        assert!(
            out.run.summary.contains("Roder: AI error: signed out")
                || out.run.summary.contains("signed out"),
            "{}",
            out.run.summary
        );
    }

    #[test]
    fn a_rule_the_user_keeps_reversing_is_paused_and_questioned_once() {
        let s = setup();
        let rule = rumomail_core::learn::LearnedRule {
            id: 0,
            account: s.account,
            matcher: rumomail_core::learn::RuleMatch::Sender("deals@shop.com".into()),
            conditions: Default::default(),
            action: rumomail_core::filters::FilterAction {
                remove_label_ids: vec![LabelId::new("INBOX"), LabelId::new("UNREAD")],
                ..Default::default()
            },
            origin: rumomail_core::learn::RuleOrigin::Accepted,
            suggestion: Some("auto_archive:1:deals@shop.com".into()),
            created_at: Timestamp(now().0 - 20 * DAY_MS),
        };
        let id = s.learn.add_rule(&rule).unwrap();
        let mut rows = Vec::new();
        for (i, t) in ["a", "b", "c"].iter().enumerate() {
            let mut done = row(
                &s,
                9 - i as i64,
                t,
                "deals@shop.com",
                ActivityKind::Archived,
            );
            done.source = ActivitySource::Automation;
            let mut back = row(
                &s,
                8 - i as i64,
                t,
                "deals@shop.com",
                ActivityKind::Restored,
            );
            back.value = Some("inbox".into());
            rows.push(done);
            rows.push(back);
        }
        s.learn.append_activity(&rows).unwrap();
        let out = s.hb.beat(&opts(false, None)).unwrap();
        assert!(out.run.summary.contains("paused"), "{}", out.run.summary);
        let stop = s
            .learn
            .list_suggestions()
            .unwrap()
            .into_iter()
            .find(|x| x.kind == SuggestionKind::StopRule)
            .expect("asked");
        assert_eq!(stop.stopped_rule(), Some(id));
        assert_eq!(stop.state, SuggestionState::Open);
        assert_eq!(
            stop.reason,
            "You moved 3 back to the Inbox in the last two weeks"
        );
        assert_eq!(
            stop.label_name.as_deref(),
            Some("archiving mail from deals@shop.com as it arrives")
        );
        assert!(stats::is_paused(s.learn.as_ref(), id));
        // The next beat neither removes the question nor asks again.
        s.hb.beat(&opts(false, None)).unwrap();
        let asks: Vec<_> = s
            .learn
            .list_suggestions()
            .unwrap()
            .into_iter()
            .filter(|x| x.kind == SuggestionKind::StopRule)
            .collect();
        assert_eq!(asks.len(), 1);
        // Dismiss: the rule runs again, and is not questioned for a while.
        rules::dismiss(s.learn.as_ref(), &asks[0], now()).unwrap();
        assert!(!stats::is_paused(s.learn.as_ref(), id));
        s.hb.beat(&opts(false, None)).unwrap();
        assert!(!stats::is_paused(s.learn.as_ref(), id));
        // Accept on a fresh question: the rule is gone.
        let mut again = asks[0].clone();
        again.state = SuggestionState::Open;
        let fake = crate::testutil::FakeActions::default();
        let accepted = rules::accept(
            &fake,
            s.learn.as_ref(),
            None,
            &again,
            ActivitySource::Mouse,
            now(),
        )
        .unwrap();
        assert!(matches!(accepted, rules::Accepted::RuleStopped(Some(_))));
        assert!(s.learn.list_rules().unwrap().is_empty());
    }
}

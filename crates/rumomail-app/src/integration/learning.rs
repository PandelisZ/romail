//! The learning stack: the activity recorder, the heartbeat, suggestions
//! and learned rules, composed from the backend's store and service.
//! Everything here blocks; the UI calls it through
//! `cx.background_spawn` (`crate::ui::learn`), the pipeline from its own
//! thread.
//!
//! ```text
//! UI actions ── ActivityNote ──┐
//! MCP / Canvas agent ──────────┼─> ActivityRecorder ─> activity (SQLite)
//! learned rules (pipeline) ────┘                         │
//!                                       heartbeat (timer in crate::ui::learn)
//!                     memory/*.md <── consolidate · detect · Roder · deep pass
//!                                          │
//!                          suggestions ──> Canvas "Suggestions" ─> accept/dismiss
//! ```

use super::SharedConfig;
use chrono::Timelike;
use parking_lot::{Mutex, RwLock};
use rumomail_core::ai::{AiEngine, AiStatus};
use rumomail_core::error::Result;
use rumomail_core::ids::{AccountId, LabelId, MessageId, ThreadId, ThreadKey};
use rumomail_core::learn::{
    ActivityFilter, ActivityKind, ActivityRecord, ActivitySink, ActivitySource, HeartbeatRun,
    LearnedRule, LearningStore, Suggestion, SuggestionOrigin, SuggestionState,
};
use rumomail_core::model::{LabelKind, Message};
use rumomail_core::otp::OneTimeCodeScanner;
use rumomail_core::query::MailboxView;
use rumomail_core::query::{AccountScope, PageRequest, ThreadQuery};
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::time::Timestamp;
use rumomail_learn::existing::{self, EXISTING_DAYS, EXISTING_MAX};
use rumomail_learn::feedback::{self, Applied, Decision, Preference};
use rumomail_learn::heartbeat::{BeatOptions, BeatOutcome, Heartbeat, STATE_CHECKPOINT};
use rumomail_learn::rules::{self, Accepted};
use rumomail_learn::schedule::{self, Moment};
use rumomail_learn::stats::{self, RuleStats};
use rumomail_learn::{ActivityRecorder, Memory, RecorderDeps, suggest};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

/// Automations are announced in Canvas for this many days.
pub const ANNOUNCE_DAYS: u64 = 7;
/// Run history rows shown in Settings.
pub const RUNS_SHOWN: u32 = 20;

/// What the UI shows: open suggestions, recent automations, recent runs,
/// the rules with where they came from, and the "don't suggest" list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LearnSnapshot {
    pub open: Vec<Suggestion>,
    pub automated: Vec<Suggestion>,
    pub runs: Vec<HeartbeatRun>,
    pub rules: Vec<LearnedRule>,
    /// The rules as Settings lists them.
    pub rule_rows: Vec<RuleRow>,
    /// What the user said not to suggest.
    pub preferences: Vec<Preference>,
}

/// A rule as Settings › Learning lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct RuleRow {
    pub rule: LearnedRule,
    /// "Labelling mail from X as Rides and marking it read".
    pub what: String,
    /// "You asked: “…”", "You accepted a suggestion", "Learned".
    pub origin: String,
    pub stats: RuleStats,
    /// Whether it can also be saved as a Gmail filter.
    pub gmail: GmailFilter,
}

/// "Also save as a Gmail filter" for a rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GmailFilter {
    Available,
    /// Already saved (the filter's id).
    Saved(String),
    /// Why it cannot be.
    Unavailable(String),
}

/// What a typed instruction did, beyond its line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExistingMail {
    /// Nothing to apply to mail the user already has.
    #[default]
    None,
    /// This many conversations would match: offer it.
    Offer(usize),
    /// Applied to this many.
    Applied(usize),
}

/// What [`LearningStack::tell`] did.
#[derive(Clone, Debug)]
pub struct Told {
    pub decision: Option<Decision>,
    pub applied: Applied,
    pub existing: ExistingMail,
}

/// The learned rules, and the ones the pipeline applies.
#[derive(Clone, Default)]
struct Rules {
    all: Vec<LearnedRule>,
    /// Not paused.
    active: Vec<LearnedRule>,
}

pub struct LearningStack {
    pub learn: Arc<dyn LearningStore>,
    pub mail: Arc<dyn MailStore>,
    pub service: Arc<dyn MailService>,
    pub recorder: Arc<ActivityRecorder>,
    pub memory: Memory,
    config: SharedConfig,
    /// Roder for the heartbeat's optional pass (`None`: never asked, as in
    /// the demo).
    ai: Option<Arc<dyn AiEngine>>,
    /// Whether Roder is busy with something the user asked for.
    busy: Arc<dyn Fn() -> bool + Send + Sync>,
    /// The learned rules, and the ones the pipeline applies (not paused);
    /// reloaded after every change. `None` until first read or
    /// [`Self::reload_rules`], so startup never blocks on SQLite before the
    /// first frame.
    rules: RwLock<Option<Rules>>,
    /// One beat at a time.
    beating: Mutex<()>,
    /// Signalled after a beat changed what is shown (the UI listens; at
    /// most one signal waits).
    changed: (async_channel::Sender<()>, async_channel::Receiver<()>),
}

impl LearningStack {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        learn: Arc<dyn LearningStore>,
        mail: Arc<dyn MailStore>,
        service: Arc<dyn MailService>,
        scanner: Option<Arc<dyn OneTimeCodeScanner>>,
        config: SharedConfig,
        ai: Option<Arc<dyn AiEngine>>,
        busy: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        let (record, memory_dir) = {
            let c = config.read();
            (c.learning.record, c.paths.memory_dir())
        };
        let recorder = ActivityRecorder::spawn(
            RecorderDeps {
                mail: mail.clone(),
                learn: learn.clone(),
                scanner,
            },
            record,
        );
        Self {
            learn,
            mail,
            service,
            recorder,
            memory: Memory::new(memory_dir),
            config,
            ai,
            busy,
            rules: RwLock::new(None),
            beating: Mutex::new(()),
            changed: async_channel::bounded(1),
        }
    }

    /// Fires after a heartbeat ran (whoever started it).
    pub fn changes(&self) -> async_channel::Receiver<()> {
        self.changed.1.clone()
    }

    pub fn sink(&self) -> Arc<dyn ActivitySink> {
        self.recorder.clone()
    }

    /// Follow `[learning] record` (Settings).
    pub fn reconfigure(&self) {
        self.recorder
            .set_enabled(self.config.read().learning.record);
    }

    fn heartbeat(&self) -> Heartbeat {
        Heartbeat {
            mail: self.mail.clone(),
            learn: self.learn.clone(),
            memory: self.memory.clone(),
            recorder: Some(self.recorder.clone()),
        }
    }

    /// What the scheduler needs to decide.
    pub fn moment(
        &self,
        now: Timestamp,
        since_last_key: Option<Duration>,
        first_since_launch: bool,
    ) -> Moment {
        let hb = self.heartbeat();
        Moment {
            now: schedule::local(now),
            last_beat: hb.last_beat().map(schedule::local),
            last_deep: hb.last_deep_day(),
            since_last_key,
            roder_busy: (self.busy)(),
            first_since_launch,
        }
    }

    pub fn heartbeat_config(&self) -> rumomail_core::learn::HeartbeatConfig {
        self.config.read().heartbeat.clone()
    }

    /// Run one heartbeat. Blocking.
    pub fn beat(&self, now: Timestamp, deep: bool) -> Result<BeatOutcome> {
        let _one = self.beating.lock();
        let learning = self.config.read().learning.clone();
        let ai = self
            .ai
            .clone()
            .filter(|_| learning.ai_pass)
            .filter(|ai| matches!(ai.status(), AiStatus::Available { .. }));
        let outcome = self.heartbeat().beat(&BeatOptions {
            now,
            utc_offset_secs: schedule::local_offset_secs(now),
            deep,
            automate: learning.automate,
            ai,
        })?;
        self.reload_rules();
        let _ = self.changed.0.try_send(());
        Ok(outcome)
    }

    /// Read the rules again (after a change made elsewhere).
    pub fn reload_rules(&self) {
        if let Ok(all) = self.learn.list_rules() {
            let active = stats::active(self.learn.as_ref(), &all);
            *self.rules.write() = Some(Rules { all, active });
        }
    }

    /// The rules, read from the store on first use.
    fn current_rules(&self) -> Rules {
        if let Some(rules) = self.rules.read().as_ref() {
            return rules.clone();
        }
        let all = self.learn.list_rules().unwrap_or_default();
        let active = stats::active(self.learn.as_ref(), &all);
        let loaded = Rules { all, active };
        *self.rules.write() = Some(loaded.clone());
        loaded
    }

    pub fn snapshot(&self, now: Timestamp) -> LearnSnapshot {
        let all = self.learn.list_suggestions().unwrap_or_default();
        let rules = self.current_rules().all;
        let mut capabilities = std::collections::HashMap::new();
        let rule_rows = rules
            .iter()
            .map(|rule| {
                let caps = *capabilities
                    .entry(rule.account)
                    .or_insert_with(|| self.service.account_capabilities(rule.account).ok());
                self.rule_row(rule, &all, caps.as_ref())
            })
            .collect();
        LearnSnapshot {
            open: suggest::open_for_display(&all),
            automated: suggest::recent_automations(&all, now, ANNOUNCE_DAYS),
            runs: self.learn.list_runs(RUNS_SHOWN).unwrap_or_default(),
            rules,
            rule_rows,
            preferences: feedback::preferences(self.learn.as_ref()),
        }
    }

    fn rule_row(
        &self,
        rule: &LearnedRule,
        all: &[Suggestion],
        caps: Option<&rumomail_core::account::Capabilities>,
    ) -> RuleRow {
        let from = rule
            .suggestion
            .as_deref()
            .and_then(|id| all.iter().find(|s| s.id == id));
        let label = rule
            .action
            .add_label_ids
            .first()
            .and_then(|id| label_name(self.mail.as_ref(), rule.account, id));
        let mut what = feedback::rule_phrase(rule, label.as_deref());
        if let Some(first) = what.get(..1) {
            what = format!("{}{}", first.to_uppercase(), &what[1..]);
        }
        let origin = match (from, rule.origin) {
            (Some(s), _) if s.origin == SuggestionOrigin::User => s.reason.clone(),
            (_, rumomail_core::learn::RuleOrigin::Accepted) => "You accepted a suggestion".into(),
            (_, rumomail_core::learn::RuleOrigin::Auto) => "Learned from what you do".into(),
        };
        let gmail = match stats::gmail_filter(self.learn.as_ref(), rule.id) {
            Some(id) => GmailFilter::Saved(id),
            None => gmail_availability(caps),
        };
        RuleRow {
            rule: rule.clone(),
            what,
            origin,
            stats: stats::stats(self.learn.as_ref(), rule.id),
            gmail,
        }
    }

    fn find(&self, id: &str) -> Result<Suggestion> {
        self.learn
            .list_suggestions()?
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| rumomail_core::Error::NotFound("that suggestion is gone".into()))
    }

    /// Accept (the user pressed Accept). For a new rule, also how many
    /// conversations the user already has it would apply to (offered).
    pub fn accept(
        &self,
        id: &str,
        source: ActivitySource,
    ) -> Result<(Suggestion, Accepted, ExistingMail)> {
        let suggestion = self.find(id)?;
        let sink = self.sink();
        let accepted = rules::accept(
            self.service.as_ref(),
            self.learn.as_ref(),
            Some(sink.as_ref()),
            &suggestion,
            source,
            Timestamp::now(),
        )?;
        self.reload_rules();
        let existing = match &accepted {
            Accepted::Rule(rule) => self.offer_existing(rule),
            _ => ExistingMail::None,
        };
        Ok((suggestion, accepted, existing))
    }

    /// How many conversations the user already has `rule` would change.
    fn offer_existing(&self, rule: &LearnedRule) -> ExistingMail {
        match existing::plan(rule, &self.existing_candidates(rule)).len() {
            0 => ExistingMail::None,
            n => ExistingMail::Offer(n),
        }
    }

    /// The conversations of the last [`EXISTING_DAYS`] days from the
    /// rule's sender (the Inbox only, for a rule without a label).
    fn existing_candidates(&self, rule: &LearnedRule) -> Vec<existing::Candidate> {
        let since = Timestamp::now().minus(Duration::from_secs(EXISTING_DAYS * 24 * 3600));
        let mut query = format!("from:{} newer_than:{EXISTING_DAYS}d", rule.matcher.target());
        if rule.action.add_label_ids.is_empty() {
            query.push_str(" in:inbox");
        }
        let page = match self.mail.list_threads(
            &ThreadQuery::new(AccountScope::One(rule.account), MailboxView::Search(query)),
            &PageRequest::top(EXISTING_MAX as u32),
        ) {
            Ok(page) => page,
            Err(error) => {
                tracing::warn!(%error, "learning: could not look up existing mail");
                return Vec::new();
            }
        };
        page.threads
            .iter()
            .filter_map(|summary| {
                let detail = self.mail.get_thread(&summary.key).ok()??;
                Some(existing::Candidate {
                    key: summary.key.clone(),
                    labels: summary.label_ids.clone(),
                    messages: detail
                        .messages
                        .into_iter()
                        .map(|m| m.message)
                        .filter(|m| m.date >= since)
                        .collect(),
                })
            })
            .collect()
    }

    /// "Also apply to the N you already have": the rule made from
    /// suggestion `id` (accepted or typed), applied once; undone with it.
    pub fn apply_existing(&self, id: &str) -> Result<usize> {
        let rules: Vec<LearnedRule> = self
            .current_rules()
            .all
            .into_iter()
            .filter(|r| r.suggestion.as_deref() == Some(id))
            .collect();
        if rules.is_empty() {
            return Err(rumomail_core::Error::NotFound("that rule is gone".into()));
        }
        let sink = self.sink();
        let mut changed = 0;
        for rule in &rules {
            let changes = existing::plan(rule, &self.existing_candidates(rule));
            changed += existing::apply(
                self.service.as_ref(),
                self.learn.as_ref(),
                Some(sink.as_ref()),
                id,
                &changes,
            )?;
        }
        Ok(changed)
    }

    pub fn dismiss(&self, id: &str) -> Result<()> {
        let suggestion = self.find(id)?;
        rules::dismiss(self.learn.as_ref(), &suggestion, Timestamp::now())
    }

    /// The user labels of an account, for reading "label these as X".
    fn user_labels(&self, account: Option<AccountId>) -> Vec<(LabelId, String)> {
        let Some(account) = account else {
            return Vec::new();
        };
        self.mail
            .list_labels(account)
            .unwrap_or_default()
            .into_iter()
            .filter(|l| l.kind == LabelKind::User)
            .map(|l| (l.id, l.name))
            .collect()
    }

    /// "Tell RumoMail what you want instead": read the user's words about an
    /// open suggestion (Roder when it is available, else the parser) and do
    /// what they say (`rumomail_learn::feedback`). Blocking: Roder may take
    /// up to [`feedback::RODER_TIMEOUT`].
    pub fn tell(&self, id: &str, instruction: &str, source: ActivitySource) -> Result<Told> {
        let suggestion = self.find(id)?;
        if suggestion.state != SuggestionState::Open {
            return Err(rumomail_core::Error::Invalid(
                "that suggestion was already answered".into(),
            ));
        }
        self.tell_about(&suggestion, instruction, source)
    }

    /// "Tell RumoMail" not tied to a suggestion ("always label mail from
    /// uber.com as Rides"): the sender comes from the words; without one,
    /// RumoMail asks back ([`feedback::ASK_SENDER`]).
    pub fn tell_free(&self, instruction: &str, source: ActivitySource) -> Result<Told> {
        let known = self.known_domains();
        let Some(target) = feedback::find_target(instruction, &known) else {
            return Ok(Told {
                decision: None,
                applied: Applied::ask_sender(),
                existing: ExistingMail::None,
            });
        };
        let account = self.account_for(&target)?;
        let subject = feedback::free_subject(account, &target, Timestamp::now());
        self.tell_about(&subject, instruction, source)
    }

    fn tell_about(
        &self,
        suggestion: &Suggestion,
        instruction: &str,
        source: ActivitySource,
    ) -> Result<Told> {
        let labels = self.user_labels(suggestion.account);
        let ai = self
            .ai
            .clone()
            .filter(|ai| matches!(ai.status(), AiStatus::Available { .. }));
        let decision = feedback::decide(
            ai.as_deref(),
            suggestion,
            &labels,
            instruction,
            feedback::RODER_TIMEOUT,
        );
        let sink = self.sink();
        let mut applied = feedback::Apply {
            service: self.service.as_ref(),
            learn: self.learn.as_ref(),
            labels: &labels,
            memory: Some(&self.memory),
            sink: Some(sink.as_ref()),
            record: self.config.read().learning.record,
            source,
            now: Timestamp::now(),
        }
        .apply(suggestion, instruction, &decision)?;
        self.reload_rules();
        // "label these…": the mail the user already has too; otherwise
        // offered in one tap.
        let mut existing_mail = ExistingMail::None;
        if let (Some(rule), Some(feedback::Undo::Revision(id))) = (&applied.rule, &applied.undo) {
            let changes = existing::plan(rule, &self.existing_candidates(rule));
            if applied.existing && !changes.is_empty() {
                let n = existing::apply(
                    self.service.as_ref(),
                    self.learn.as_ref(),
                    Some(sink.as_ref()),
                    id,
                    &changes,
                )?;
                existing_mail = ExistingMail::Applied(n);
                applied.line = format!(
                    "{}, and to the {} you already have",
                    applied.line,
                    plural(n)
                );
            } else if !changes.is_empty() {
                existing_mail = ExistingMail::Offer(changes.len());
            }
        }
        Ok(Told {
            decision: Some(decision),
            applied,
            existing: existing_mail,
        })
    }

    /// Sender domains seen in the activity log (to read "substack" as
    /// `substack.com`).
    fn known_domains(&self) -> Vec<String> {
        let mut domains: Vec<String> = self
            .learn
            .list_activity(&ActivityFilter {
                limit: 5_000,
                ..Default::default()
            })
            .unwrap_or_default()
            .into_iter()
            .filter_map(|r| r.domain)
            .collect();
        domains.sort();
        domains.dedup();
        domains
    }

    /// The account a free instruction is about: the one mail from `target`
    /// was last recorded in, else the first.
    fn account_for(&self, target: &str) -> Result<AccountId> {
        let accounts = self.mail.list_accounts()?;
        if accounts.len() > 1
            && let Some(account) = self
                .learn
                .list_activity(&ActivityFilter {
                    sender: Some(target.to_owned()),
                    limit: 1,
                    ..Default::default()
                })
                .ok()
                .and_then(|rows| rows.first()?.account)
                .filter(|a| accounts.iter().any(|x| x.id == *a))
        {
            return Ok(account);
        }
        accounts
            .first()
            .map(|a| a.id)
            .ok_or_else(|| rumomail_core::Error::Invalid("there is no account yet".into()))
    }

    /// Undo a "keep" (the preference goes, the suggestion is back; a free
    /// instruction's preference just goes).
    pub fn undo_keep(&self, id: &str) -> Result<()> {
        if id.starts_with(feedback::FREE_PREFIX) {
            feedback::remove_preference(self.learn.as_ref(), Some(&self.memory), id)?;
            return Ok(());
        }
        let suggestion = self.find(id)?;
        feedback::undo_preference(
            self.learn.as_ref(),
            Some(&self.memory),
            &suggestion,
            Timestamp::now(),
        )
    }

    /// Take back a "don't suggest" (Settings): its USER.md line and its
    /// suppression go, so the heartbeat may suggest it again.
    pub fn remove_preference(&self, suggestion: &str) -> Result<()> {
        feedback::remove_preference(self.learn.as_ref(), Some(&self.memory), suggestion)?;
        if let Ok(s) = self.find(suggestion)
            && s.state == SuggestionState::Dismissed
        {
            self.learn.delete_suggestion(&s.id)?;
        }
        Ok(())
    }

    /// Let a paused rule run again (Settings): its "stop this rule?" is
    /// dismissed.
    pub fn resume_rule(&self, id: i64) -> Result<()> {
        let question = self
            .learn
            .list_suggestions()?
            .into_iter()
            .find(|s| s.stopped_rule() == Some(id) && s.state == SuggestionState::Open);
        match question {
            Some(s) => rules::dismiss(self.learn.as_ref(), &s, Timestamp::now())?,
            None => stats::set_paused(self.learn.as_ref(), id, false)?,
        }
        self.reload_rules();
        Ok(())
    }

    /// "Also save as a Gmail filter": the rule as a server filter on its
    /// Gmail account (only when the user asks; never automatic).
    pub fn save_gmail_filter(&self, id: i64) -> Result<()> {
        let rule = self
            .current_rules()
            .all
            .into_iter()
            .find(|r| r.id == id)
            .ok_or_else(|| rumomail_core::Error::NotFound("that rule is gone".into()))?;
        let caps = self.service.account_capabilities(rule.account).ok();
        if let GmailFilter::Unavailable(why) = gmail_availability(caps.as_ref()) {
            return Err(rumomail_core::Error::Invalid(why));
        }
        let spec = gmail_filter_spec(&rule);
        spec.validate()?;
        let filter = self.service.create_filter(rule.account, &spec)?;
        stats::set_gmail_filter(self.learn.as_ref(), id, filter.id.as_str())
    }

    /// "Undo" on an automation or on a rule the user typed; returns the
    /// conversations changed back.
    pub fn undo(&self, id: &str) -> Result<usize> {
        let suggestion = self.find(id)?;
        let changed = if suggestion.origin == SuggestionOrigin::User {
            feedback::undo_revision(
                self.service.as_ref(),
                self.learn.as_ref(),
                &suggestion,
                Timestamp::now(),
            )?
        } else {
            rules::undo_automation(
                self.service.as_ref(),
                self.learn.as_ref(),
                &suggestion,
                Timestamp::now(),
            )?
        };
        self.reload_rules();
        Ok(changed)
    }

    /// "Stop doing this".
    pub fn stop(&self, id: &str) -> Result<()> {
        let suggestion = self.find(id)?;
        if suggestion.origin == SuggestionOrigin::User {
            feedback::stop_revision(
                self.service.as_ref(),
                self.learn.as_ref(),
                &suggestion,
                Timestamp::now(),
            )?;
        } else {
            rules::stop_automation(self.learn.as_ref(), &suggestion, Timestamp::now())?;
        }
        self.reload_rules();
        Ok(())
    }

    /// Remove a learned rule (Settings). A "stop this rule?" about it
    /// goes too.
    pub fn delete_rule(&self, id: i64) -> Result<()> {
        self.learn.delete_rule(id)?;
        stats::forget(self.learn.as_ref(), id)?;
        for s in self.learn.list_suggestions()? {
            if s.stopped_rule() == Some(id) && s.state == SuggestionState::Open {
                self.learn.delete_suggestion(&s.id)?;
            }
        }
        self.reload_rules();
        Ok(())
    }

    /// Apply the learned rules to mail that just arrived (pipeline thread).
    /// Returns the conversations that left the Inbox (not announced).
    pub fn on_new_mail(&self, messages: &[Message]) -> HashSet<ThreadKey> {
        let rules = self.current_rules().active;
        if rules.is_empty() {
            return HashSet::new();
        }
        let sink = self.sink();
        let done = rules::apply_rules(self.service.as_ref(), &rules, Some(sink.as_ref()), messages);
        if let Err(error) = stats::record_hits(self.learn.as_ref(), &done.fired, Timestamp::now()) {
            tracing::debug!(%error, "learning: could not count rule hits");
        }
        done.quiet.into_iter().collect()
    }

    /// "Clear activity history": the log and the checkpoint (memory files
    /// and suggestions stay; Settings says so).
    pub fn clear_history(&self) -> Result<u64> {
        self.recorder.flush();
        let removed = self.learn.clear_activity()?;
        self.learn.set_learn_state(STATE_CHECKPOINT, "0")?;
        Ok(removed)
    }

    pub fn activity(&self, filter: &ActivityFilter) -> Vec<ActivityRecord> {
        self.recorder.flush();
        self.learn.list_activity(filter).unwrap_or_default()
    }

    /// USER.md and MEMORY.md for a prompt, within the token budget.
    pub fn profile(&self) -> Option<String> {
        self.memory.profile()
    }

    // -----------------------------------------------------------------------
    // Demo
    // -----------------------------------------------------------------------

    /// `--demo`: three weeks of plausible activity over the demo mailbox's
    /// real senders, then a heartbeat (with its nightly pass), so Canvas
    /// and Settings › Learning have something to show. Blocking.
    pub fn seed_demo(&self) {
        let rows = demo_activity(self.mail.as_ref(), Timestamp::now());
        if rows.is_empty() {
            return;
        }
        if let Err(error) = self.learn.append_activity(&rows) {
            tracing::warn!(%error, "demo: could not seed activity");
            return;
        }
        if let Err(error) = self.beat(Timestamp::now(), true) {
            tracing::warn!(%error, "demo: the first heartbeat failed");
        }
    }
}

/// The recorder is the app's sink.
impl ActivitySink for LearningStack {
    fn note(&self, note: rumomail_core::learn::ActivityNote) {
        self.recorder.note(note);
    }
}

/// Synthetic activity for the demo, built on real threads where it can
/// (so an accepted Unsubscribe has a message to work with).
fn demo_activity(mail: &dyn MailStore, now: Timestamp) -> Vec<ActivityRecord> {
    let Ok(accounts) = mail.list_accounts() else {
        return Vec::new();
    };
    let Some(account) = accounts.first() else {
        return Vec::new();
    };
    let Ok(page) = mail.list_threads(
        &ThreadQuery::inbox(AccountScope::One(account.id)),
        &PageRequest::top(400),
    ) else {
        return Vec::new();
    };
    // Newest message per thread, with sender and List-Unsubscribe.
    struct Seen {
        key: ThreadKey,
        message: MessageId,
        sender: String,
        subject: String,
        newsletter: bool,
        list: Option<String>,
    }
    let mut threads = Vec::new();
    for summary in page.threads.iter().take(250) {
        let Ok(Some(detail)) = mail.get_thread(&summary.key) else {
            continue;
        };
        let Some(m) = detail.messages.last().map(|m| &m.message) else {
            continue;
        };
        threads.push(Seen {
            key: summary.key.clone(),
            message: m.id.clone(),
            sender: m.from.email.to_ascii_lowercase(),
            subject: summary.subject.chars().take(120).collect(),
            newsletter: m.unsubscribe.is_some(),
            list: m
                .unsubscribe
                .as_ref()
                .and_then(|u| u.url.as_deref())
                .and_then(rumomail_core::unsubscribe::url_host)
                .map(str::to_owned),
        });
    }
    let mut by_sender: Vec<(String, Vec<&Seen>)> = Vec::new();
    for t in &threads {
        match by_sender.iter_mut().find(|(s, _)| *s == t.sender) {
            Some((_, list)) => list.push(t),
            None => by_sender.push((t.sender.clone(), vec![t])),
        }
    }
    // None of the user's own addresses (aliases included) is a sender to
    // learn about.
    let own = mail
        .me()
        .unwrap_or_else(|_| rumomail_core::identity::Me::single(&account.email));
    by_sender.retain(|(s, _)| !own.is_me(s));
    let newsletters: Vec<&(String, Vec<&Seen>)> = by_sender
        .iter()
        .filter(|(_, list)| list.iter().any(|t| t.newsletter))
        .collect();
    let people: Vec<&(String, Vec<&Seen>)> = by_sender
        .iter()
        .filter(|(_, list)| list.iter().all(|t| !t.newsletter))
        .collect();
    let user_labels: Vec<LabelId> = mail
        .list_labels(account.id)
        .unwrap_or_default()
        .into_iter()
        .filter(|l| l.kind == LabelKind::User && !l.name.starts_with("Romail/"))
        .map(|l| l.id)
        .collect();

    let day = 24 * 3600 * 1000;
    let mut rows: Vec<ActivityRecord> = Vec::new();
    let mut n = 0u32;
    // One row; `t` is a real thread when there is one to point at.
    let mut make = |days_ago: f64,
                    t: Option<&Seen>,
                    sender: &str,
                    kind: ActivityKind,
                    value: Option<&str>,
                    unread: bool,
                    source: ActivitySource| {
        n += 1;
        let ts = Timestamp(now.0 - (days_ago * day as f64) as i64 - i64::from(n) * 7_000);
        let mut r = ActivityRecord::new(ts, kind, source);
        r.account = Some(account.id);
        match t {
            Some(t) => {
                r.thread = Some(t.key.thread_id.clone());
                r.message = Some(t.message.clone());
                r.subject = t.subject.clone();
                r.newsletter = t.newsletter;
                r.list = t.list.clone();
            }
            None => {
                r.thread = Some(ThreadId::new(format!("demo-{n}")));
                r.subject = "(an earlier message)".into();
            }
        }
        r.sender = Some(sender.to_owned());
        r.domain = sender.rsplit_once('@').map(|(_, d)| d.to_owned());
        r.value = value.map(str::to_owned);
        r.labels = if unread {
            vec![LabelId::new("INBOX"), LabelId::new("UNREAD")]
        } else {
            vec![LabelId::new("INBOX")]
        };
        r.msg_date = Some(Timestamp(ts.0 - 20 * 60 * 1000));
        r
    };
    use ActivityKind as K;
    use ActivitySource as S;

    // Newsletters archived unread, never opened: Unsubscribe.
    for (sender, list) in newsletters.iter().take(2) {
        let real = list.iter().find(|t| t.newsletter).copied();
        let list_host = real.and_then(|t| t.list.clone());
        for i in 0..9 {
            let t = if i == 0 { real } else { None };
            let mut r = make(
                1.0 + f64::from(i) * 2.2,
                t,
                sender,
                K::Archived,
                None,
                true,
                S::Keyboard,
            );
            r.newsletter = true;
            r.list = list_host.clone();
            rows.push(r);
        }
    }
    // A colleague: replied to and read closely. VIP.
    if let Some((sender, list)) = people.first() {
        for i in 0..4 {
            let t = list.get(i).copied();
            let mut seen = make(
                0.5 + i as f64 * 3.0,
                t,
                sender,
                K::Seen,
                Some("48000"),
                false,
                S::Mouse,
            );
            let mut reply = make(
                0.4 + i as f64 * 3.0,
                t,
                sender,
                K::Replied,
                None,
                false,
                S::Keyboard,
            );
            reply.thread = seen.thread.clone();
            seen.msg_date = Some(Timestamp(seen.ts.0 - 10 * 60 * 1000));
            rows.push(seen);
            rows.push(reply);
        }
    }
    // Filed under the same label every time: one automated, one suggested.
    if let Some(label) = user_labels.first() {
        if let Some((sender, _)) = people.get(1) {
            for i in 0..7 {
                rows.push(make(
                    1.0 + f64::from(i) * 1.7,
                    None,
                    sender,
                    K::Labeled,
                    Some(label.as_str()),
                    false,
                    S::Keyboard,
                ));
            }
        }
        if let Some((sender, _)) = people.get(2) {
            let label = user_labels.get(1).unwrap_or(label);
            for i in 0..4 {
                rows.push(make(
                    2.0 + f64::from(i) * 2.5,
                    None,
                    sender,
                    K::Labeled,
                    Some(label.as_str()),
                    false,
                    S::Mouse,
                ));
            }
        }
    }
    // Alerts archived within a second of a glance: skip the Inbox.
    if let Some((sender, _)) = people.get(3) {
        for i in 0..6 {
            let glance = make(
                0.8 + f64::from(i) * 1.4,
                None,
                sender,
                K::Seen,
                Some("900"),
                true,
                S::Keyboard,
            );
            let mut archive = make(
                0.8 + f64::from(i) * 1.4,
                None,
                sender,
                K::Archived,
                None,
                true,
                S::Keyboard,
            );
            archive.thread = glance.thread.clone();
            archive.ts = Timestamp(glance.ts.0 + 1_500);
            rows.push(glance);
            rows.push(archive);
        }
    }
    // Ordinary reading (not of the newsletters the user ignores: one open
    // would rightly keep them from being suggested).
    let ignored: Vec<&str> = newsletters
        .iter()
        .take(2)
        .map(|(s, _)| s.as_str())
        .collect();
    for (i, t) in threads
        .iter()
        .filter(|t| !ignored.contains(&t.sender.as_str()))
        .skip(20)
        .take(25)
        .enumerate()
    {
        let dwell = (2_000 + (i as u64 * 3_700) % 60_000).to_string();
        let source = if i % 3 == 0 { S::Mouse } else { S::Keyboard };
        rows.push(make(
            i as f64 * 0.6,
            Some(t),
            &t.sender,
            K::Seen,
            Some(&dwell),
            false,
            source,
        ));
    }
    // Snoozes to eight in the morning: a habit.
    let eight = {
        let local = schedule::local(now);
        let offset = schedule::local_offset_secs(now);
        let at_eight = local.date().and_hms_opt(8, 0, 0).unwrap_or(local);
        at_eight.and_utc().timestamp_millis() - i64::from(offset) * 1000
            + if local.hour() >= 8 { day } else { 0 }
    }
    .to_string();
    for (i, t) in threads.iter().skip(5).take(4).enumerate() {
        rows.push(make(
            1.0 + i as f64 * 2.5,
            Some(t),
            &t.sender,
            K::Snoozed,
            Some(&eight),
            false,
            S::Keyboard,
        ));
    }
    // Searches.
    for (i, q) in ["invoice", "flight", "from:priya", "contract"]
        .iter()
        .enumerate()
    {
        let mut r = ActivityRecord::new(
            Timestamp(now.0 - (i as i64 + 1) * day / 2),
            K::Searched,
            S::Keyboard,
        );
        r.value = Some((*q).to_owned());
        rows.push(r);
    }
    rows.sort_by_key(|r| r.ts);
    rows
}

/// Everything about an account's labels the UI needs to name a label.
pub fn label_name(mail: &dyn MailStore, account: AccountId, id: &LabelId) -> Option<String> {
    mail.list_labels(account)
        .ok()?
        .into_iter()
        .find(|l| &l.id == id)
        .map(|l| l.name)
}

/// "1 conversation", "3 conversations".
pub fn plural(n: usize) -> String {
    if n == 1 {
        "1 conversation".to_owned()
    } else {
        format!("{n} conversations")
    }
}

/// Whether a rule can also be a Gmail filter, and if not, why.
pub fn gmail_availability(caps: Option<&rumomail_core::account::Capabilities>) -> GmailFilter {
    use rumomail_core::account::{Availability, Feature};
    match caps.map(|c| c.availability(Feature::ServerFilters)) {
        Some(Availability::Available) => GmailFilter::Available,
        Some(Availability::NeedsReauthorization) => GmailFilter::Unavailable(
            "RumoMail needs permission to manage Gmail filters: re-authorise the account in \
             Settings › Accounts."
                .into(),
        ),
        _ => GmailFilter::Unavailable(
            "Only accounts connected with \"Sign in with Google\" have Gmail filters; this \
             rule works while RumoMail runs."
                .into(),
        ),
    }
}

/// The Gmail filter that does what `rule` does: from its sender, the
/// subject words as `subject:(a OR b)`, the alias as `to:`.
pub fn gmail_filter_spec(rule: &LearnedRule) -> rumomail_core::filters::FilterSpec {
    use rumomail_core::filters::{FilterCriteria, FilterSpec};
    let words = &rule.conditions.subject_any;
    let quoted = |w: &String| {
        if w.contains(' ') {
            format!("\"{w}\"")
        } else {
            w.clone()
        }
    };
    let (subject, query) = match words.len() {
        0 => (None, None),
        1 => (Some(quoted(&words[0])), None),
        _ => (
            None,
            Some(format!(
                "subject:({})",
                words.iter().map(quoted).collect::<Vec<_>>().join(" OR ")
            )),
        ),
    };
    FilterSpec {
        criteria: FilterCriteria {
            from: Some(rule.matcher.target().to_owned()),
            to: rule.conditions.to.clone(),
            subject,
            query,
            ..Default::default()
        },
        action: rule.action.clone(),
    }
}

/// Whether a suggestion is still waiting for the user.
pub fn is_open(s: &Suggestion) -> bool {
    s.state == SuggestionState::Open
}

#[cfg(test)]
#[path = "learning_tests.rs"]
mod tests;

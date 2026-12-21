//! The parts of Settings added in round 3: what each account can do
//! (capabilities), how much mail it keeps, checking for new mail, snooze and
//! send-later times, the Rules page (Gmail filters, vacation responder,
//! blocked senders) and the shortcut editor.
//!
//! Same shape as the rest of Settings: rows are built from current state
//! (`*_rows`), and every change goes through [`Settings::apply_more`],
//! called first by `Settings::apply`. Anything that touches the store or
//! the network runs on the background executor.

use super::prefs::{self, describe_seconds, presets_with};
use super::rows::{Control, Row, RowId, TextKind, Value};
use super::{Page, Settings};
use crate::format;
use crate::keymap::{self, AddAccount, BindingProblem, Section, display_keys};
use crate::state::AppState;
use crate::ui::accounts;
use crate::ui::components::toast::{self, Toast};
use crate::ui::composer::send::keys as composer_keys;
use chrono::{Local, NaiveDate, TimeZone};
use gpui::{App, AppContext, Context, Keystroke, Subscription, Task, Window};
use rumomail_core::account::{Availability, Capabilities, Connection, Feature};
use rumomail_core::color::ACCOUNT_COLORS;
use rumomail_core::filters::{
    BlockedSender, Filter, FilterAction, FilterCriteria, FilterSpec, VacationSettings,
};
use rumomail_core::ids::FilterId;
use rumomail_core::keys::MAX_SEQUENCE;
use rumomail_core::query::AccountScope;
use rumomail_core::syncpolicy::{BackfillPhase, BackfillPolicy};
use rumomail_core::{
    Account, AccountId, Label, LabelId, LabelKind, ServiceEvent, SyncStatus, Timestamp,
    system_labels,
};
use std::collections::HashMap;
use std::time::Duration;

pub const POLL_ACTIVE: [u64; 5] = [5, 10, 15, 30, 60];
pub const POLL_IDLE: [u64; 5] = [30, 60, 120, 300, 600];
pub const POLL_MAX_IDLE: [u64; 5] = [300, 600, 900, 1800, 3600];
pub const POLL_PUSH_RECONCILE: [u64; 4] = [300, 600, 1800, 3600];
pub const SNOOZE_LATER_HOURS: [u64; 5] = [1, 2, 3, 4, 6];
const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// A recording stops by itself this long after the last key.
pub const RECORD_PAUSE: Duration = Duration::from_millis(1200);

/// After a recording ends, a plain `enter` is swallowed for this long. The
/// row says "`enter` finishes", and a recording also finishes by itself
/// after [`RECORD_PAUSE`]: the `enter` of somebody who was a moment slower
/// than that must not start a second recording (whose next `enter` would
/// then have been taken for the shortcut).
pub const RECORD_SETTLE: Duration = Duration::from_millis(1500);

/// The filter being put together under "New filter".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterDraft {
    pub from: String,
    pub to: String,
    pub subject: String,
    pub query: String,
    pub negated_query: String,
    pub has_attachment: bool,
    pub archive: bool,
    pub mark_read: bool,
    pub star: bool,
    pub important: bool,
    pub trash: bool,
    pub never_spam: bool,
    pub label: Option<LabelId>,
}

impl FilterDraft {
    /// The draft as Gmail's filter resource.
    pub fn spec(&self) -> FilterSpec {
        let text = |value: &str| Some(value.trim().to_owned()).filter(|v| !v.is_empty());
        let mut add = Vec::new();
        let mut remove = Vec::new();
        if let Some(label) = &self.label {
            add.push(label.clone());
        }
        if self.star {
            add.push(LabelId::new(system_labels::STARRED));
        }
        if self.important {
            add.push(LabelId::new(system_labels::IMPORTANT));
        }
        if self.trash {
            add.push(LabelId::new(system_labels::TRASH));
        }
        if self.archive {
            remove.push(LabelId::new(system_labels::INBOX));
        }
        if self.mark_read {
            remove.push(LabelId::new(system_labels::UNREAD));
        }
        if self.never_spam {
            remove.push(LabelId::new(system_labels::SPAM));
        }
        FilterSpec {
            criteria: FilterCriteria {
                from: text(&self.from),
                to: text(&self.to),
                subject: text(&self.subject),
                query: text(&self.query),
                negated_query: text(&self.negated_query),
                has_attachment: self.has_attachment,
                ..FilterCriteria::default()
            },
            action: FilterAction {
                add_label_ids: add,
                remove_label_ids: remove,
                forward: None,
            },
        }
    }
}

/// "From amazon.com · subject \"invoice\"".
pub fn describe_criteria(criteria: &FilterCriteria) -> String {
    let mut parts = Vec::new();
    if let Some(from) = &criteria.from {
        parts.push(format!("From {from}"));
    }
    if let Some(to) = &criteria.to {
        parts.push(format!("To {to}"));
    }
    if let Some(subject) = &criteria.subject {
        parts.push(format!("Subject has \"{subject}\""));
    }
    if let Some(query) = &criteria.query {
        parts.push(format!("Has \"{query}\""));
    }
    if let Some(query) = &criteria.negated_query {
        parts.push(format!("Lacks \"{query}\""));
    }
    if criteria.has_attachment {
        parts.push("Has an attachment".to_owned());
    }
    if let Some(size) = &criteria.size {
        parts.push(format!("{size:?}"));
    }
    if parts.is_empty() {
        "Every message".to_owned()
    } else {
        parts.join(" · ")
    }
}

/// "Skip the Inbox, mark as read, label Receipts".
pub fn describe_action(action: &FilterAction, label_name: impl Fn(&LabelId) -> String) -> String {
    let mut parts = Vec::new();
    for id in &action.remove_label_ids {
        parts.push(match id.as_str() {
            system_labels::INBOX => "skip the Inbox".to_owned(),
            system_labels::UNREAD => "mark as read".to_owned(),
            system_labels::SPAM => "never send to Spam".to_owned(),
            system_labels::IMPORTANT => "never mark important".to_owned(),
            _ => format!("remove {}", label_name(id)),
        });
    }
    for id in &action.add_label_ids {
        parts.push(match id.as_str() {
            system_labels::STARRED => "star".to_owned(),
            system_labels::IMPORTANT => "mark important".to_owned(),
            system_labels::TRASH => "delete".to_owned(),
            _ => format!("label {}", label_name(id)),
        });
    }
    if let Some(forward) = &action.forward {
        parts.push(format!("forward to {forward}"));
    }
    if parts.is_empty() {
        return "Does nothing".to_owned();
    }
    let mut text = parts.join(", ");
    if let Some(first) = text.get(..1) {
        text = format!("{}{}", first.to_uppercase(), &text[1..]);
    }
    text
}

/// `2026-12-24` in local time; empty for `None`.
pub fn date_text(at: Option<Timestamp>) -> String {
    at.and_then(|at| Local.timestamp_millis_opt(at.as_millis()).single())
        .map(|date| date.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// Read `2026-12-24` as the start (or, with `end_of_day`, the last second)
/// of that local day. `Ok(None)` for an empty field.
pub fn parse_date(input: &str, end_of_day: bool) -> Result<Option<Timestamp>, String> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(None);
    }
    let problem = || format!("\"{input}\" is not a date. Write it as 2026-12-24.");
    let date = NaiveDate::parse_from_str(input, "%Y-%m-%d").map_err(|_| problem())?;
    let time = if end_of_day {
        date.and_hms_opt(23, 59, 59)
    } else {
        date.and_hms_opt(0, 0, 0)
    }
    .ok_or_else(problem)?;
    let local = Local
        .from_local_datetime(&time)
        .earliest()
        .ok_or_else(problem)?;
    Ok(Some(Timestamp::from_millis(local.timestamp_millis())))
}

/// One line about the download of older mail.
pub fn backfill_text(status: Option<&SyncStatus>, policy: BackfillPolicy) -> String {
    let Some(status) = status else {
        return "Not started".to_owned();
    };
    let progress = &status.backfill;
    let count = format::count_noun(progress.threads_synced, "conversation", "conversations");
    let percent = progress
        .fraction(policy)
        .map(|fraction| format!(" ({}%)", (fraction * 100.0).round() as u32))
        .unwrap_or_default();
    let oldest = progress
        .oldest_synced
        .map(|at| format!(", back to {}", date_text(Some(at))))
        .unwrap_or_default();
    match progress.phase {
        BackfillPhase::Waiting => "Starts after the first sync".to_owned(),
        BackfillPhase::Running => format!("Downloading: {count}{percent}{oldest}"),
        BackfillPhase::Paused => format!("Paused at {count}{percent}{oldest}"),
        BackfillPhase::Done => format!("Done: {count}{oldest}. Older mail stays on the server."),
        BackfillPhase::Complete => format!("The whole mailbox is here: {count}"),
    }
}

/// How the account learns about new mail.
pub fn new_mail_text(status: Option<&SyncStatus>, capabilities: &Capabilities) -> String {
    match status {
        Some(status) if status.push_connected => "Pushed by the server as it arrives".to_owned(),
        Some(status) => match status.next_poll_at {
            Some(at) => format!(
                "Checked at intervals; next at {}",
                Local
                    .timestamp_millis_opt(at.as_millis())
                    .single()
                    .map(|t| t.format("%H:%M:%S").to_string())
                    .unwrap_or_default()
            ),
            None if capabilities.push => "Push is reconnecting".to_owned(),
            None => "Checked at intervals".to_owned(),
        },
        None => "Not started".to_owned(),
    }
}

fn connection_text(account: &Account) -> String {
    match &account.connection {
        Connection::GmailApi => "Gmail API (signed in with Google)".to_owned(),
        Connection::ImapSmtp { settings } => format!(
            "App password over IMAP and SMTP ({}, {})",
            settings.imap.host, settings.smtp.host
        ),
    }
}

/// A shortcut being recorded.
pub(super) struct Recording {
    action: String,
    strokes: Vec<String>,
    _intercept: Subscription,
    _timer: Task<()>,
}

/// What the shortcut editor last said about an action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutNote {
    pub action: String,
    pub message: String,
    pub refused: bool,
}

#[derive(Default)]
pub(super) struct Extra {
    capabilities: HashMap<AccountId, Capabilities>,
    backfill: HashMap<AccountId, BackfillPolicy>,
    rules_account: Option<AccountId>,
    /// The account the lists below were read for.
    rules_loaded: Option<AccountId>,
    filters: Vec<Filter>,
    blocked: Vec<BlockedSender>,
    vacation: VacationSettings,
    /// The vacation rows were edited and not saved yet.
    vacation_dirty: bool,
    vacation_problem: Option<String>,
    filter_draft: FilterDraft,
    filter_problem: Option<String>,
    recording: Option<Recording>,
    /// Swallows the late `enter` after a recording: see [`RECORD_SETTLE`].
    settling: Option<(Subscription, Task<()>)>,
    shortcut_note: Option<ShortcutNote>,
    /// What the Shortcuts page is filtered by (A23).
    shortcut_filter: String,
}

impl Settings {
    // ---- reading (tests and hosts) ----

    /// What `account` can do: the service's answer once it is in, until
    /// then what its connection kind implies.
    pub fn capabilities(&self, account: &Account) -> Capabilities {
        self.extra
            .capabilities
            .get(&account.id)
            .cloned()
            .unwrap_or_else(|| Capabilities::of(&account.connection))
    }

    /// The account the Rules page shows.
    pub fn rules_account(&self, cx: &App) -> Option<AccountId> {
        let mailbox = self.mailbox.read(cx);
        self.extra
            .rules_account
            .filter(|id| mailbox.account(*id).is_some())
            .or_else(|| mailbox.default_account().map(|a| a.id))
    }

    pub fn filters(&self) -> &[Filter] {
        &self.extra.filters
    }
    pub fn blocked_senders(&self) -> &[BlockedSender] {
        &self.extra.blocked
    }
    pub fn vacation_draft(&self) -> &VacationSettings {
        &self.extra.vacation
    }
    pub fn filter_draft(&self) -> &FilterDraft {
        &self.extra.filter_draft
    }
    pub fn filter_problem(&self) -> Option<&str> {
        self.extra.filter_problem.as_deref()
    }
    pub fn vacation_problem(&self) -> Option<&str> {
        self.extra.vacation_problem.as_deref()
    }

    /// The action whose shortcut is being recorded.
    pub fn recording(&self) -> Option<&str> {
        self.extra.recording.as_ref().map(|r| r.action.as_str())
    }
    pub fn shortcut_note(&self) -> Option<&ShortcutNote> {
        self.extra.shortcut_note.as_ref()
    }

    // ---- loading ----

    /// Ask the service what each account can do and how much mail it keeps.
    pub(super) fn load_extra(&mut self, cx: &mut Context<Self>) {
        let service = AppState::service(cx);
        let accounts: Vec<AccountId> = self
            .mailbox
            .read(cx)
            .accounts()
            .iter()
            .map(|a| a.id)
            .collect();
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async move {
                    accounts
                        .into_iter()
                        .map(|id| {
                            (
                                id,
                                service.account_capabilities(id).ok(),
                                service.backfill_policy(id).ok(),
                            )
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |this, cx| {
                for (id, capabilities, policy) in found {
                    if let Some(capabilities) = capabilities {
                        this.extra.capabilities.insert(id, capabilities);
                    }
                    if let Some(policy) = policy {
                        this.extra.backfill.insert(id, policy);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Read the filters, vacation responder and blocked senders of the
    /// Rules account from the store, and (with `refresh`) ask the service
    /// to fetch them from Gmail again; the answer arrives as
    /// `MailSettingsChanged`.
    pub(super) fn load_rules(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let Some(account) = self.rules_account(cx) else {
            return;
        };
        let store = AppState::store(cx);
        let service = AppState::service(cx);
        let can_refresh = refresh
            && self
                .mailbox
                .read(cx)
                .account(account)
                .is_some_and(|a| self.capabilities(a).server_filters);
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_spawn(async move {
                    (
                        store.list_filters(account).unwrap_or_default(),
                        store.vacation(account).ok().flatten(),
                        store
                            .list_blocked_senders(AccountScope::One(account))
                            .unwrap_or_default(),
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                if this.rules_account(cx) != Some(account) {
                    return;
                }
                let (filters, vacation, blocked) = read;
                let switched = this.extra.rules_loaded != Some(account);
                this.extra.rules_loaded = Some(account);
                this.extra.filters = filters;
                this.extra.blocked = blocked;
                if switched || !this.extra.vacation_dirty {
                    this.extra.vacation = vacation.unwrap_or_default();
                    this.extra.vacation_dirty = false;
                    this.extra.vacation_problem = None;
                }
                if switched {
                    this.extra.filter_draft = FilterDraft::default();
                    this.extra.filter_problem = None;
                }
                cx.notify();
            })
            .ok();
            if can_refresh {
                // Failure (offline) leaves what the store has; nothing to say.
                cx.background_spawn(async move { service.refresh_mail_settings(account) })
                    .await
                    .ok();
            }
        })
        .detach();
    }

    pub(super) fn on_service_event(&mut self, event: &ServiceEvent, cx: &mut Context<Self>) {
        match event {
            ServiceEvent::CapabilitiesChanged { .. } | ServiceEvent::AccountsChanged => {
                self.load_extra(cx);
            }
            ServiceEvent::MailSettingsChanged { account_id }
                if self.page == Page::Rules && self.rules_account(cx) == Some(*account_id) =>
            {
                self.load_rules(false, cx);
            }
            _ => {}
        }
    }

    // ---- rows ----

    pub(super) fn mail_rows(&self, cx: &App) -> Vec<Row> {
        let config = &AppState::get(cx).config;
        let polling = &config.sync.polling;
        let snooze = &config.snooze;
        let send_later = prefs::send_later(cx);
        let seconds = |id: RowId, label: &str, current: u64, presets: &[u64]| {
            let (values, selected) = presets_with(current, presets);
            Row::choice(
                id,
                label,
                values.iter().map(|v| describe_seconds(*v, "Never")),
                selected,
            )
        };
        let hours: Vec<String> = (0..24).map(|h| format!("{h:02}:00")).collect();
        let hour_of = |minute: u32| ((minute / 60) as usize).min(23);
        let (later, later_at) = presets_with(u64::from(snooze.later_hours), &SNOOZE_LATER_HOURS);
        vec![
            Row::header("Checking for new mail"),
            Row::note(
                "Accounts with push hear about new mail at once. The others are checked more \
                 often while you use RumoMail and less often while it sits idle.",
            ),
            seconds(
                RowId::PollActive,
                "While you use RumoMail",
                polling.active_secs,
                &POLL_ACTIVE,
            ),
            seconds(
                RowId::PollIdle,
                "When idle, starting at",
                polling.idle_secs,
                &POLL_IDLE,
            )
            .help("Doubles each time nothing new is found."),
            seconds(
                RowId::PollMaxIdle,
                "When idle, at least every",
                polling.max_idle_secs,
                &POLL_MAX_IDLE,
            ),
            seconds(
                RowId::PollPushReconcile,
                "Double-check push accounts every",
                polling.push_reconcile_secs,
                &POLL_PUSH_RECONCILE,
            ),
            Row::header("Snooze"),
            Row::choice(
                RowId::SnoozeLater,
                "\"Later today\" means in",
                later
                    .iter()
                    .map(|h| format::count_noun(*h, "hour", "hours")),
                later_at,
            )
            .help(format!(
                "{} snoozes the selected conversations.",
                keymap::hint::<keymap::Snooze>()
            )),
            Row::choice(
                RowId::SnoozeMorning,
                "Morning starts at",
                hours.clone(),
                hour_of(snooze.morning_minute),
            )
            .help("For \"tomorrow\", \"this weekend\" and \"next week\"."),
            Row::choice(
                RowId::SnoozeEvening,
                "Evening starts at",
                hours.clone(),
                hour_of(snooze.evening_minute),
            ),
            Row::choice(
                RowId::SnoozeWeekStart,
                "The week starts on",
                WEEKDAYS,
                usize::from(snooze.week_start.min(6)),
            ),
            Row::header("Send later"),
            Row::choice(
                RowId::SendLaterMorning,
                "\"Morning\" is",
                hours.clone(),
                hour_of(send_later.morning_minute),
            )
            .help(format!(
                "{} in the composer picks a time.",
                keymap::hint::<keymap::SendLater>()
            )),
            Row::choice(
                RowId::SendLaterAfternoon,
                "\"Afternoon\" is",
                hours,
                hour_of(send_later.afternoon_minute),
            ),
        ]
    }

    /// Rows inside an opened account: how it connects, what it lacks, how
    /// much mail it keeps.
    pub(super) fn account_more_rows(&self, account: &Account, cx: &App) -> Vec<Row> {
        let mailbox = self.mailbox.read(cx);
        let id = account.id;
        let capabilities = self.capabilities(account);
        let status = mailbox.sync_status(id);
        let mut rows = vec![Row::info("Connection", connection_text(account))];
        if let Some(other) =
            accounts::color_clash(&account.tag_color(), Some(id), mailbox.accounts())
        {
            let free = accounts::unused_color(
                &mailbox
                    .accounts()
                    .iter()
                    .filter(|a| a.id != id)
                    .cloned()
                    .collect::<Vec<_>>(),
            );
            let text = format!("{} has the same colour.", other.label());
            rows.push(match free {
                Some(_) => Row::button(RowId::AccountColorSuggest(id), "Use an unused colour")
                    .help(format!("{text} Their mail is hard to tell apart.")),
                None => Row::note(format!("{text} Every colour is in use.")),
            });
        }
        if capabilities.needs_reauthorization {
            rows.push(
                Row::button(RowId::AccountReauthorize(id), "Re-authorise with Google…").help(
                    "This account was signed in before RumoMail could manage filters and the \
                     vacation responder. Signing in once more grants that; nothing else changes.",
                ),
            );
        } else if let Availability::Unsupported { reason } =
            capabilities.availability(Feature::ServerFilters)
        {
            rows.push(Row::note(reason));
        }
        rows.push(Row::info("New mail", new_mail_text(status, &capabilities)));
        let policy = self
            .extra
            .backfill
            .get(&id)
            .copied()
            .unwrap_or(AppState::get(cx).config.sync.backfill);
        let (options, selected) = backfill_options(policy);
        rows.push(
            Row::choice(
                RowId::AccountBackfill(id),
                "Mail to keep on this Mac",
                options.iter().map(|p| p.describe()),
                selected,
            )
            .help(backfill_text(status, policy)),
        );
        match status.map(|s| s.backfill.phase) {
            Some(BackfillPhase::Running) => rows.push(Row::button(
                RowId::AccountBackfillPause(id),
                "Pause downloading older mail",
            )),
            Some(BackfillPhase::Paused) => rows.push(Row::button(
                RowId::AccountBackfillPause(id),
                "Resume downloading older mail",
            )),
            _ => {}
        }
        rows
    }

    pub(super) fn rules_rows(&self, cx: &App) -> Vec<Row> {
        let mailbox = self.mailbox.read(cx);
        let accounts = mailbox.accounts();
        let Some(account) = self.rules_account(cx).and_then(|id| mailbox.account(id)) else {
            return vec![Row::note(
                "Add an account to manage its filters and vacation responder.",
            )];
        };
        let id = account.id;
        let capabilities = self.capabilities(account);
        let mut rows = Vec::new();
        if accounts.len() > 1 {
            rows.push(Row::choice(
                RowId::RulesAccount,
                "Account",
                accounts.iter().map(|a| a.tag().to_owned()),
                accounts.iter().position(|a| a.id == id).unwrap_or(0),
            ));
        }
        let labels = mailbox.labels(id);
        let label_name = |label: &LabelId| {
            labels
                .iter()
                .find(|l| &l.id == label)
                .map_or_else(|| label.as_str().to_owned(), |l| l.name.clone())
        };

        // ---- filters ----
        rows.push(Row::header("Gmail filters"));
        match capabilities.availability(Feature::ServerFilters) {
            Availability::Unsupported { reason } => rows.push(Row::note(reason)),
            Availability::NeedsReauthorization => {
                rows.push(Row::note(
                    "RumoMail needs your permission to manage Gmail filters for this account.",
                ));
                rows.push(Row::button(
                    RowId::RulesReauthorize,
                    "Re-authorise with Google…",
                ));
            }
            Availability::Available => {
                if self.extra.filters.is_empty() {
                    rows.push(Row::note(if self.extra.rules_loaded == Some(id) {
                        "No filters yet."
                    } else {
                        "Loading…"
                    }));
                }
                for filter in &self.extra.filters {
                    let key = filter.id.as_str().to_owned();
                    let open = self.expanded.contains(&RowId::Filter(key.clone()));
                    rows.push(Row::disclosure(
                        RowId::Filter(key.clone()),
                        describe_criteria(&filter.spec.criteria),
                        open,
                        describe_action(&filter.spec.action, label_name),
                        None,
                    ));
                    if open {
                        rows.push(
                            Row::info("Does", describe_action(&filter.spec.action, label_name))
                                .indent(1),
                        );
                        let confirm = self.confirm == Some(RowId::FilterDelete(key.clone()));
                        rows.push(
                            Row::danger(
                                RowId::FilterDelete(key),
                                if confirm {
                                    "Press again to delete this filter in Gmail"
                                } else {
                                    "Delete filter…"
                                },
                            )
                            .indent(1),
                        );
                    }
                }
                rows.extend(self.new_filter_rows(labels));
                rows.push(Row::button(RowId::RulesRefresh, "Fetch from Gmail again"));
            }
        }

        // ---- vacation responder ----
        rows.push(Row::header("Vacation responder"));
        match capabilities.availability(Feature::VacationResponder) {
            Availability::Unsupported { reason } => rows.push(Row::note(reason)),
            Availability::NeedsReauthorization => {
                rows.push(Row::note(
                    "RumoMail needs your permission to change the vacation responder.",
                ));
                if capabilities.availability(Feature::ServerFilters)
                    != Availability::NeedsReauthorization
                {
                    rows.push(Row::button(
                        RowId::RulesReauthorize,
                        "Re-authorise with Google…",
                    ));
                }
            }
            Availability::Available => rows.extend(self.vacation_rows()),
        }

        // ---- blocked senders ----
        rows.push(Row::header("Blocked senders"));
        rows.push(Row::note(if capabilities.server_filters {
            "Mail from a blocked sender goes straight to the Bin, here and in Gmail."
        } else {
            "Mail from a blocked sender is moved to the Bin when RumoMail sees it. The rule is \
             kept on this Mac; Gmail itself does not know about it."
        }));
        rows.push(
            Row::text(
                RowId::BlockSender,
                "Block a sender",
                "",
                "someone@example.com",
                TextKind::Plain,
            )
            .help(format!(
                "Or press {} on a conversation.",
                display_keys_or_palette::<keymap::BlockSender>()
            )),
        );
        for sender in &self.extra.blocked {
            let row_id = RowId::Blocked(sender.account_id, sender.email.clone());
            let confirm = self.confirm.as_ref() == Some(&row_id);
            rows.push(
                Row::button(
                    row_id,
                    if confirm {
                        format!("Press again to unblock {}", sender.email)
                    } else {
                        sender.email.clone()
                    },
                )
                .help(if sender.on_server() {
                    "Blocked in Gmail too. Enter unblocks."
                } else {
                    "Blocked on this Mac. Enter unblocks."
                }),
            );
        }
        rows
    }

    fn new_filter_rows(&self, labels: &[Label]) -> Vec<Row> {
        let draft = &self.extra.filter_draft;
        let open = self.expanded.contains(&RowId::NewFilter);
        let mut rows = vec![Row::disclosure(
            RowId::NewFilter,
            "New filter",
            open,
            if *draft == FilterDraft::default() {
                String::new()
            } else {
                "Not created yet".to_owned()
            },
            None,
        )];
        if !open {
            return rows;
        }
        let text = |id: RowId, label: &str, value: &str, placeholder: &str| {
            Row::text(id, label, value, placeholder, TextKind::Plain)
        };
        let user_labels: Vec<&Label> = labels
            .iter()
            .filter(|l| l.kind == LabelKind::User)
            .collect();
        let label_at = draft
            .label
            .as_ref()
            .and_then(|id| user_labels.iter().position(|l| &l.id == id))
            .map_or(0, |at| at + 1);
        let mut inner = vec![
            Row::note("When a message matches all of these:"),
            text(RowId::NewFilterFrom, "From", &draft.from, "amazon.com"),
            text(RowId::NewFilterTo, "To", &draft.to, "me+shop@example.com"),
            text(
                RowId::NewFilterSubject,
                "Subject has",
                &draft.subject,
                "invoice",
            ),
            text(
                RowId::NewFilterQuery,
                "Has the words",
                &draft.query,
                "A Gmail search, e.g. list:announce",
            ),
            text(
                RowId::NewFilterNegatedQuery,
                "Doesn't have",
                &draft.negated_query,
                "A Gmail search",
            ),
            Row::toggle(
                RowId::NewFilterHasAttachment,
                "Has an attachment",
                draft.has_attachment,
            ),
            Row::note("Do this:"),
            Row::toggle(RowId::NewFilterArchive, "Skip the Inbox", draft.archive),
            Row::toggle(RowId::NewFilterMarkRead, "Mark as read", draft.mark_read),
            Row::toggle(RowId::NewFilterStar, "Star it", draft.star),
            Row::toggle(
                RowId::NewFilterImportant,
                "Mark it important",
                draft.important,
            ),
            Row::choice(
                RowId::NewFilterLabel,
                "Apply the label",
                std::iter::once("None".to_owned())
                    .chain(user_labels.iter().map(|l| l.name.clone())),
                label_at,
            ),
            Row::toggle(
                RowId::NewFilterNeverSpam,
                "Never send it to Spam",
                draft.never_spam,
            ),
            Row::toggle(RowId::NewFilterTrash, "Delete it", draft.trash),
        ];
        if let Some(problem) = &self.extra.filter_problem {
            inner.push(Row::note(problem.clone()));
        }
        inner.push(
            Row::button(RowId::NewFilterCreate, "Create filter")
                .help("Applies to mail that arrives from now on."),
        );
        rows.extend(inner.into_iter().map(|row| row.indent(1)));
        rows
    }

    fn vacation_rows(&self) -> Vec<Row> {
        let vacation = &self.extra.vacation;
        let mut rows = vec![
            Row::toggle(
                RowId::VacationEnabled,
                "Answer automatically",
                vacation.enabled,
            )
            // What Gmail does now, which is what was saved: an edit that is
            // not saved yet changes nothing there.
            .help(if self.extra.vacation_dirty {
                match vacation.enabled {
                    true if vacation.subject.trim().is_empty()
                        && vacation.body.trim().is_empty() =>
                    {
                        "Write a subject or a message, then save to switch it on."
                    }
                    true => "Answers once saved.",
                    false => "Stops answering once saved.",
                }
            } else if vacation.active_at(Timestamp::now()) {
                "The responder is answering now."
            } else if vacation.enabled {
                "Switched on; outside its dates at the moment."
            } else {
                "Off."
            }),
            Row::text(
                RowId::VacationSubject,
                "Subject",
                vacation.subject.clone(),
                "Out of office",
                TextKind::Plain,
            ),
            Row::text(
                RowId::VacationBody,
                "Message",
                vacation.body.clone(),
                "I am away until…",
                TextKind::Multiline,
            ),
            Row::text(
                RowId::VacationStart,
                "First day",
                date_text(vacation.start),
                "From now (or 2026-12-24)",
                TextKind::Plain,
            ),
            Row::text(
                RowId::VacationEnd,
                "Last day",
                date_text(vacation.end),
                "Until switched off (or 2027-01-02)",
                TextKind::Plain,
            ),
            Row::toggle(
                RowId::VacationContactsOnly,
                "Only answer people in my contacts",
                vacation.contacts_only,
            ),
            Row::toggle(
                RowId::VacationDomainOnly,
                "Only answer people in my organisation",
                vacation.domain_only,
            ),
        ];
        if let Some(problem) = &self.extra.vacation_problem {
            rows.push(Row::note(problem.clone()));
        }
        if self.extra.vacation_dirty {
            rows.push(
                Row::button(RowId::VacationSave, "Save to Gmail")
                    .help("Your changes are not saved yet."),
            );
        }
        rows
    }

    pub(super) fn shortcut_rows(&self) -> Vec<Row> {
        let effective = keymap::effective_shortcuts();
        let defaults = keymap::default_shortcuts();
        let sections = [
            Section::Navigation,
            Section::Actions,
            Section::Compose,
            Section::Labels,
            Section::Ai,
            Section::Integrations,
            Section::Application,
        ];
        let mut rows = vec![Row::text(
            RowId::ShortcutsFilter,
            "Filter",
            self.extra.shortcut_filter.clone(),
            "Type / to filter by action, section or key",
            TextKind::Plain,
        )];
        rows.push(Row::note(format!(
            "{} on a shortcut records a new one: press the keys (up to {MAX_SEQUENCE} in a row, \
             like G then I), then {} or wait a moment. {} puts the default back, {} removes the \
             shortcut.",
            display_keys("enter"),
            display_keys("enter"),
            display_keys("backspace"),
            display_keys("shift-backspace"),
        )));
        if !keymap::overrides().is_empty() {
            rows.push(Row::button(
                RowId::ShortcutsResetAll,
                if self.confirm == Some(RowId::ShortcutsResetAll) {
                    "Press again to put every shortcut back to its default"
                } else {
                    "Reset all shortcuts…"
                },
            ));
        }
        for section in sections {
            rows.push(Row::header(section.title()));
            let mut seen: Vec<&str> = Vec::new();
            for shortcut in effective.iter().filter(|s| s.section == section) {
                if seen.contains(&shortcut.action) {
                    continue;
                }
                seen.push(shortcut.action);
                // One action can have the same key in two contexts (`down`
                // in the lists and in the reader): shown once.
                let mut all: Vec<String> = Vec::new();
                let mut of_action: Vec<&keymap::EffectiveShortcut> = effective
                    .iter()
                    .filter(|s| s.action == shortcut.action && !s.keys.is_empty())
                    .collect();
                // The primary key first (`cmd-1`, then the alias `cmd-0`).
                of_action.sort_by_key(|s| s.alias);
                for keys in of_action.into_iter().map(|s| s.display_keys()) {
                    if !all.contains(&keys) {
                        all.push(keys);
                    }
                }
                let keys =
                    if shortcut.action == gpui::Action::name(&keymap::SwitchAccount { index: 0 }) {
                        // `cmd-2`…`cmd-9`, one per account: one range.
                        keymap::switch_account_range()
                    } else {
                        all.join("  or  ")
                    };
                let customizable = defaults
                    .iter()
                    .any(|d| d.id() == shortcut.action && d.customizable());
                if !customizable {
                    rows.push(Row::info(shortcut.title, keys));
                    continue;
                }
                let recording = self
                    .extra
                    .recording
                    .as_ref()
                    .filter(|r| r.action == shortcut.action);
                let mut row = Row::keys(
                    RowId::Shortcut(shortcut.action.to_owned()),
                    shortcut.title,
                    match recording {
                        Some(recording) if !recording.strokes.is_empty() => {
                            display_keys(&recording.strokes.join(" "))
                        }
                        _ => keys,
                    },
                    shortcut.customized,
                    recording.is_some(),
                );
                if recording.is_some() {
                    row = row.help(format!(
                        "Press the new keys. {} finishes, {} cancels.",
                        display_keys("enter"),
                        display_keys("escape")
                    ));
                } else if let Some(note) = self
                    .extra
                    .shortcut_note
                    .as_ref()
                    .filter(|n| n.action == shortcut.action)
                {
                    row = row.help(note.message.clone());
                }
                rows.push(row);
            }
            if section == Section::Compose {
                // The composer's own keys (not in the global keymap).
                for (title, keys) in [
                    ("Choose the From address", composer_keys::CHOOSE_FROM),
                    ("Open the composer in a window", composer_keys::POP_OUT),
                    ("Edit the quoted text", composer_keys::EDIT_QUOTE),
                    (
                        "Remove the last attachment",
                        composer_keys::REMOVE_ATTACHMENT,
                    ),
                    ("Undo send", composer_keys::UNDO_SEND),
                ] {
                    rows.push(Row::info(title, display_keys(keys)));
                }
            }
        }
        rows.push(Row::header("In Settings"));
        for (title, keys) in [
            ("Move", "up"),
            ("Change a value", "left"),
            ("Edit, toggle or press", "enter"),
            ("Next page", "tab"),
            ("Save a multi-line field", "cmd-enter"),
        ] {
            rows.push(Row::info(title, display_keys(keys)));
        }
        filter_shortcut_rows(rows, &self.extra.shortcut_filter)
    }

    /// The Shortcuts filter (A23).
    pub fn shortcut_filter(&self) -> &str {
        &self.extra.shortcut_filter
    }

    pub(super) fn set_shortcut_filter(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.extra.shortcut_filter != text {
            self.extra.shortcut_filter = text.to_owned();
            cx.notify();
        }
    }

    // ---- shortcuts ----

    /// Start recording a new shortcut for `action`: every key press goes to
    /// the recorder until it finishes.
    pub fn start_recording(&mut self, action: &str, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let intercept = cx.intercept_keystrokes(move |event, _window, cx| {
            let keystroke = event.keystroke.clone();
            this.update(cx, |this, cx| this.record_keystroke(&keystroke, cx))
                .ok();
        });
        self.extra.shortcut_note = None;
        self.extra.recording = Some(Recording {
            action: action.to_owned(),
            strokes: Vec::new(),
            _intercept: intercept,
            _timer: Task::ready(()),
        });
        cx.notify();
    }

    fn record_keystroke(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) {
        let Some(recording) = self.extra.recording.as_mut() else {
            return;
        };
        // Nothing else may react to the key while it is being recorded.
        cx.stop_propagation();
        let key = keystroke.key.as_str();
        if matches!(
            key,
            "" | "shift" | "control" | "alt" | "platform" | "function" | "cmd" | "ctrl" | "fn"
        ) {
            return;
        }
        // `enter` and `escape` on their own end the recording; they are
        // never the shortcut. (`enter` with nothing pressed yet changes
        // nothing, like `escape`.)
        let bare = !keystroke.modifiers.modified();
        if bare && key == "escape" {
            self.cancel_recording(cx);
            return;
        }
        if bare && key == "enter" {
            if recording.strokes.is_empty() {
                self.cancel_recording(cx);
            } else {
                self.finish_recording(cx);
            }
            return;
        }
        recording.strokes.push(keymap::keystroke_to_keys(keystroke));
        if recording.strokes.len() >= MAX_SEQUENCE {
            self.finish_unprompted(cx);
            return;
        }
        recording._timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RECORD_PAUSE).await;
            this.update(cx, |this, cx| this.finish_unprompted(cx)).ok();
        });
        cx.notify();
    }

    pub fn cancel_recording(&mut self, cx: &mut Context<Self>) {
        if self.extra.recording.take().is_some() {
            cx.notify();
        }
    }

    /// The recording ended without the user's `enter` (the pause ran out,
    /// or the sequence is as long as it may be): the `enter` that may
    /// still be on its way belongs to it.
    fn finish_unprompted(&mut self, cx: &mut Context<Self>) {
        if self.extra.recording.is_some() {
            self.finish_recording(cx);
            self.settle(cx);
        }
    }

    /// End the recording and bind what was pressed, or say why it cannot be.
    pub fn finish_recording(&mut self, cx: &mut Context<Self>) {
        let Some(recording) = self.extra.recording.take() else {
            return;
        };
        cx.notify();
        if recording.strokes.is_empty() {
            return;
        }
        let keys = recording.strokes.join(" ");
        self.set_shortcut(&recording.action, &keys, cx);
        // The row just gained a line (what it is now, or why not): keep
        // all of it on screen.
        self.reveal_cursor(cx);
    }

    /// For [`RECORD_SETTLE`] after a recording, a plain `enter` does
    /// nothing; any other key ends the wait and works as usual.
    fn settle(&mut self, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let intercept = cx.intercept_keystrokes(move |event, _window, cx| {
            let keystroke = &event.keystroke;
            if matches!(
                keystroke.key.as_str(),
                "" | "shift" | "control" | "alt" | "platform" | "function" | "cmd" | "ctrl" | "fn"
            ) {
                return;
            }
            let late_enter = keystroke.key == "enter" && !keystroke.modifiers.modified();
            this.update(cx, |this, cx| {
                if this.extra.settling.take().is_some() && late_enter {
                    cx.stop_propagation();
                }
            })
            .ok();
        });
        let timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RECORD_SETTLE).await;
            this.update(cx, |this, _| this.extra.settling = None).ok();
        });
        self.extra.settling = Some((intercept, timer));
    }

    /// Scroll so that the cursor row, with the note under it, is on screen.
    fn reveal_cursor(&mut self, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        if let Some(index) = self.cursor_index(&rows) {
            self.scroll.scroll_to_item(index);
        }
    }

    /// Give `action` the shortcut `keys` (binding syntax, e.g. `"g i"` or
    /// `"cmd-shift-e"`), if nothing forbids it. The outcome is in
    /// [`Settings::shortcut_note`].
    pub fn set_shortcut(&mut self, action: &str, keys: &str, cx: &mut Context<Self>) {
        let note = match keymap::check_binding(action, keys) {
            Ok((keys, shadows)) => {
                let is_default = {
                    let defaults: Vec<String> = keymap::default_shortcuts()
                        .iter()
                        .filter(|s| s.id() == action && !s.alias && !s.keys.is_empty())
                        .map(|s| s.spec().keys)
                        .collect();
                    defaults == [keys.clone()]
                };
                let action_name = action.to_owned();
                let shown = display_keys(&keys);
                self.save_keymap(cx, move |overrides| {
                    if is_default {
                        overrides.reset(&action_name);
                    } else {
                        overrides.set(&action_name, vec![keys]);
                    }
                });
                ShortcutNote {
                    action: action.to_owned(),
                    message: if shadows.is_empty() {
                        format!("Now {shown}.")
                    } else {
                        format!(
                            "Now {shown}. Where both apply it takes the place of \"{}\".",
                            shadows.join("\", \"")
                        )
                    },
                    refused: false,
                }
            }
            Err(problem) => ShortcutNote {
                action: action.to_owned(),
                message: match &problem {
                    BindingProblem::Invalid(_) => {
                        format!(
                            "{} cannot be used: {}",
                            display_keys(keys),
                            problem.message()
                        )
                    }
                    _ => problem.message(),
                },
                refused: true,
            },
        };
        self.extra.shortcut_note = Some(note);
        cx.notify();
    }

    /// Put the default shortcut of `action` back.
    pub fn reset_shortcut(&mut self, action: &str, cx: &mut Context<Self>) {
        let action_name = action.to_owned();
        self.save_keymap(cx, move |overrides| {
            overrides.reset(&action_name);
        });
        self.extra.shortcut_note = Some(ShortcutNote {
            action: action.to_owned(),
            message: "Back to the default.".to_owned(),
            refused: false,
        });
        cx.notify();
    }

    /// Leave `action` without a shortcut (it stays in the command palette).
    pub fn remove_shortcut(&mut self, action: &str, cx: &mut Context<Self>) {
        let action_name = action.to_owned();
        self.save_keymap(cx, move |overrides| overrides.set(&action_name, Vec::new()));
        self.extra.shortcut_note = Some(ShortcutNote {
            action: action.to_owned(),
            message: format!(
                "No shortcut. Still in the command palette ({}).",
                keymap::hint::<keymap::ToggleCommandPalette>()
            ),
            refused: false,
        });
        cx.notify();
    }

    fn save_keymap(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut rumomail_core::keys::KeymapOverrides),
    ) {
        prefs::update_config(cx, |config| change(&mut config.keymap));
        let overrides = AppState::get(cx).config.keymap.clone();
        keymap::apply_overrides(&overrides, cx);
        // A4: the menu bar's key equivalents follow the new keys.
        crate::ui::help::menu::refresh(cx);
    }

    /// `backspace` / `shift-backspace` on a shortcut row. True if handled.
    pub(super) fn shortcut_key(&mut self, key: &str, shift: bool, cx: &mut Context<Self>) -> bool {
        if self.page != Page::Shortcuts || !matches!(key, "backspace" | "delete") {
            return false;
        }
        let Some(Row {
            id: RowId::Shortcut(action),
            ..
        }) = self.current_row(cx)
        else {
            return false;
        };
        if shift {
            self.remove_shortcut(&action, cx);
        } else {
            self.reset_shortcut(&action, cx);
        }
        true
    }

    // ---- changing things ----

    fn rules_call<T: Send + 'static>(
        &mut self,
        what: &'static str,
        cx: &mut Context<Self>,
        work: impl FnOnce(&dyn rumomail_core::service::MailService) -> rumomail_core::Result<T>
        + Send
        + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let service = AppState::service(cx);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { work(service.as_ref()) })
                .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(value) => done(this, value, cx),
                    Err(error) => {
                        toast::show(Toast::error(format!("Could not {what}: {error}")), cx);
                    }
                }
                this.load_extra(cx);
                if this.page == Page::Rules {
                    this.load_rules(false, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn edit_vacation(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut VacationSettings),
    ) {
        let before = self.extra.vacation.clone();
        change(&mut self.extra.vacation);
        if self.extra.vacation != before {
            self.extra.vacation_dirty = true;
            self.extra.vacation_problem = None;
        }
        cx.notify();
    }

    fn edit_filter(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut FilterDraft)) {
        change(&mut self.extra.filter_draft);
        self.extra.filter_problem = None;
        cx.notify();
    }

    /// The round-3 rows. `Err` hands back what was not one of them.
    pub(super) fn apply_more(
        &mut self,
        id: RowId,
        value: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), (RowId, Value)> {
        use RowId as R;
        use Value as V;
        let pick = |current: u64, presets: &[u64], index: usize| {
            presets_with(current, presets).0.get(index).copied()
        };
        match (id, value) {
            // ---- general ----
            (R::PollActive, V::Index(i)) => self.config(cx, |c| {
                let p = &mut c.sync.polling;
                if let Some(v) = pick(p.active_secs, &POLL_ACTIVE, i) {
                    p.active_secs = v;
                    // "Recently used" is never checked more often than "in use".
                    p.recent_secs = p.recent_secs.max(v);
                }
            }),
            (R::PollIdle, V::Index(i)) => self.config(cx, |c| {
                let p = &mut c.sync.polling;
                if let Some(v) = pick(p.idle_secs, &POLL_IDLE, i) {
                    p.idle_secs = v;
                    p.max_idle_secs = p.max_idle_secs.max(v);
                }
            }),
            (R::PollMaxIdle, V::Index(i)) => self.config(cx, |c| {
                let p = &mut c.sync.polling;
                if let Some(v) = pick(p.max_idle_secs, &POLL_MAX_IDLE, i) {
                    p.max_idle_secs = v;
                    p.idle_secs = p.idle_secs.min(v);
                }
            }),
            (R::PollPushReconcile, V::Index(i)) => self.config(cx, |c| {
                let p = &mut c.sync.polling;
                if let Some(v) = pick(p.push_reconcile_secs, &POLL_PUSH_RECONCILE, i) {
                    p.push_reconcile_secs = v;
                }
            }),
            (R::SnoozeLater, V::Index(i)) => self.config(cx, |c| {
                if let Some(v) = pick(u64::from(c.snooze.later_hours), &SNOOZE_LATER_HOURS, i) {
                    c.snooze.later_hours = v as u32;
                }
            }),
            (R::SnoozeMorning, V::Index(hour)) if hour < 24 => {
                self.config(cx, |c| c.snooze.morning_minute = hour as u32 * 60);
            }
            (R::SnoozeEvening, V::Index(hour)) if hour < 24 => {
                self.config(cx, |c| c.snooze.evening_minute = hour as u32 * 60);
            }
            (R::SnoozeWeekStart, V::Index(day)) if day < 7 => {
                self.config(cx, |c| c.snooze.week_start = day as u8);
            }
            (R::SendLaterMorning, V::Index(hour)) if hour < 24 => {
                let mut times = prefs::send_later(cx);
                times.morning_minute = hour as u32 * 60;
                prefs::set_send_later(times, cx);
                cx.notify();
            }
            (R::SendLaterAfternoon, V::Index(hour)) if hour < 24 => {
                let mut times = prefs::send_later(cx);
                times.afternoon_minute = hour as u32 * 60;
                prefs::set_send_later(times, cx);
                cx.notify();
            }

            // ---- accounts ----
            (R::AccountReauthorize(id), V::Press) => {
                accounts::request_reauthorize(id, cx);
                self.leave_for(Box::new(AddAccount), window, cx);
            }
            (R::AccountColorSuggest(id), V::Press) => {
                let others: Vec<Account> = self
                    .mailbox
                    .read(cx)
                    .accounts()
                    .iter()
                    .filter(|a| a.id != id)
                    .cloned()
                    .collect();
                if let Some(color) = accounts::unused_color(&others).map(|at| ACCOUNT_COLORS[at]) {
                    self.update_account(id, cx, |a| a.color = Some(color.to_owned()));
                }
            }
            (R::AccountBackfill(id), V::Index(i)) => {
                let current = self
                    .extra
                    .backfill
                    .get(&id)
                    .copied()
                    .unwrap_or(AppState::get(cx).config.sync.backfill);
                let Some(policy) = backfill_options(current).0.get(i).copied() else {
                    return Ok(());
                };
                // Shown at once; the service's answer confirms or corrects it.
                self.extra.backfill.insert(id, policy);
                self.rules_call(
                    "change how much mail is kept",
                    cx,
                    move |service| service.set_backfill_policy(id, policy),
                    |_, (), _| {},
                );
                cx.notify();
            }
            (R::AccountBackfillPause(id), V::Press) => {
                let paused = self
                    .mailbox
                    .read(cx)
                    .sync_status(id)
                    .is_some_and(|s| s.backfill.phase == BackfillPhase::Paused);
                self.rules_call(
                    "change the download",
                    cx,
                    move |service| service.set_backfill_paused(id, !paused),
                    |_, (), _| {},
                );
            }
            (R::AddGoogleAccount, V::Press) => {
                accounts::request_oauth(cx);
                self.leave_for(Box::new(AddAccount), window, cx);
            }

            // ---- rules ----
            (R::RulesAccount, V::Index(i)) => {
                let account = self.mailbox.read(cx).accounts().get(i).map(|a| a.id);
                if account.is_some() && account != self.rules_account(cx) {
                    self.extra.rules_account = account;
                    self.extra.filters.clear();
                    self.extra.blocked.clear();
                    self.load_rules(true, cx);
                    cx.notify();
                }
            }
            (R::RulesReauthorize, V::Press) => {
                if let Some(account) = self.rules_account(cx) {
                    accounts::request_reauthorize(account, cx);
                    self.leave_for(Box::new(AddAccount), window, cx);
                }
            }
            (R::RulesRefresh, V::Press) => {
                self.load_rules(true, cx);
                toast::show(Toast::new("Fetching filters from Gmail…"), cx);
            }
            (R::FilterDelete(key), V::Press) => {
                let Some(account) = self.rules_account(cx) else {
                    return Ok(());
                };
                if self.confirmed(&R::FilterDelete(key.clone()), cx) {
                    self.expanded.remove(&R::Filter(key.clone()));
                    self.cursor = None;
                    let filter = FilterId::new(&key);
                    self.rules_call(
                        "delete the filter",
                        cx,
                        move |service| service.delete_filter(account, &filter),
                        |_, (), cx| {
                            toast::show(Toast::new("Filter deleted"), cx);
                        },
                    );
                }
            }
            (R::NewFilterFrom, V::Text(text)) => self.edit_filter(cx, |d| d.from = text),
            (R::NewFilterTo, V::Text(text)) => self.edit_filter(cx, |d| d.to = text),
            (R::NewFilterSubject, V::Text(text)) => self.edit_filter(cx, |d| d.subject = text),
            (R::NewFilterQuery, V::Text(text)) => self.edit_filter(cx, |d| d.query = text),
            (R::NewFilterNegatedQuery, V::Text(text)) => {
                self.edit_filter(cx, |d| d.negated_query = text);
            }
            (R::NewFilterHasAttachment, V::Bool(on)) => {
                self.edit_filter(cx, |d| d.has_attachment = on);
            }
            (R::NewFilterArchive, V::Bool(on)) => self.edit_filter(cx, |d| d.archive = on),
            (R::NewFilterMarkRead, V::Bool(on)) => self.edit_filter(cx, |d| d.mark_read = on),
            (R::NewFilterStar, V::Bool(on)) => self.edit_filter(cx, |d| d.star = on),
            (R::NewFilterImportant, V::Bool(on)) => self.edit_filter(cx, |d| d.important = on),
            (R::NewFilterTrash, V::Bool(on)) => self.edit_filter(cx, |d| d.trash = on),
            (R::NewFilterNeverSpam, V::Bool(on)) => self.edit_filter(cx, |d| d.never_spam = on),
            (R::NewFilterLabel, V::Index(i)) => {
                let label = self.rules_account(cx).and_then(|account| {
                    i.checked_sub(1).and_then(|at| {
                        self.mailbox
                            .read(cx)
                            .labels(account)
                            .iter()
                            .filter(|l| l.kind == LabelKind::User)
                            .nth(at)
                            .map(|l| l.id.clone())
                    })
                });
                self.edit_filter(cx, |d| d.label = label);
            }
            (R::NewFilterCreate, V::Press) => {
                let Some(account) = self.rules_account(cx) else {
                    return Ok(());
                };
                let spec = self.extra.filter_draft.spec();
                if let Err(error) = spec.validate() {
                    self.extra.filter_problem = Some(error.to_string());
                    cx.notify();
                    return Ok(());
                }
                self.rules_call(
                    "create the filter",
                    cx,
                    move |service| service.create_filter(account, &spec),
                    |this, _filter, cx| {
                        this.extra.filter_draft = FilterDraft::default();
                        this.expanded.remove(&RowId::NewFilter);
                        this.cursor = Some(RowId::NewFilter);
                        toast::show(Toast::success("Filter created"), cx);
                    },
                );
            }
            (R::VacationEnabled, V::Bool(on)) => self.edit_vacation(cx, |v| v.enabled = on),
            (R::VacationSubject, V::Text(text)) => {
                self.edit_vacation(cx, |v| v.subject = text.trim().to_owned());
            }
            (R::VacationBody, V::Text(text)) => {
                self.edit_vacation(cx, |v| v.body = text.trim_end().replace("\r\n", "\n"));
            }
            (R::VacationContactsOnly, V::Bool(on)) => {
                self.edit_vacation(cx, |v| v.contacts_only = on);
            }
            (R::VacationDomainOnly, V::Bool(on)) => self.edit_vacation(cx, |v| v.domain_only = on),
            (R::VacationStart, V::Text(text)) => match parse_date(&text, false) {
                Ok(at) => self.edit_vacation(cx, |v| v.start = at),
                Err(problem) => {
                    self.extra.vacation_problem = Some(problem);
                    cx.notify();
                }
            },
            (R::VacationEnd, V::Text(text)) => match parse_date(&text, true) {
                Ok(at) => self.edit_vacation(cx, |v| v.end = at),
                Err(problem) => {
                    self.extra.vacation_problem = Some(problem);
                    cx.notify();
                }
            },
            (R::VacationSave, V::Press) => {
                let Some(account) = self.rules_account(cx) else {
                    return Ok(());
                };
                let settings = self.extra.vacation.clone();
                if let Err(error) = settings.validate() {
                    self.extra.vacation_problem = Some(error.to_string());
                    cx.notify();
                    return Ok(());
                }
                self.rules_call(
                    "save the vacation responder",
                    cx,
                    move |service| service.set_vacation(account, &settings),
                    |this, (), cx| {
                        this.extra.vacation_dirty = false;
                        this.cursor = Some(RowId::VacationEnabled);
                        toast::show(Toast::success("Vacation responder saved"), cx);
                    },
                );
            }
            (R::BlockSender, V::Text(text)) => {
                let (Some(account), false) = (self.rules_account(cx), text.trim().is_empty())
                else {
                    return Ok(());
                };
                let email = text.trim().to_owned();
                self.rules_call(
                    "block the sender",
                    cx,
                    move |service| service.block_sender(account, &email),
                    |_, outcome, cx| {
                        toast::show(
                            Toast::new(if outcome.server_filter {
                                format!("Blocked {}", outcome.sender.email)
                            } else {
                                format!("Blocked {} on this Mac", outcome.sender.email)
                            }),
                            cx,
                        );
                    },
                );
            }
            (R::Blocked(account, email), V::Press) => {
                if self.confirmed(&R::Blocked(account, email.clone()), cx) {
                    self.cursor = Some(RowId::BlockSender);
                    self.rules_call(
                        "unblock the sender",
                        cx,
                        move |service| service.unblock_sender(account, &email).map(|_| email),
                        |_, email, cx| {
                            toast::show(Toast::new(format!("Unblocked {email}")), cx);
                        },
                    );
                }
            }

            // ---- shortcuts ----
            (R::Shortcut(action), V::Press) => self.start_recording(&action, cx),
            (R::ShortcutsFilter, V::Text(text)) => self.set_shortcut_filter(&text, cx),
            (R::ShortcutsResetAll, V::Press) => {
                if self.confirmed(&R::ShortcutsResetAll, cx) {
                    self.save_keymap(cx, |overrides| *overrides = Default::default());
                    self.extra.shortcut_note = None;
                    self.cursor = None;
                    toast::show(Toast::new("Every shortcut is back to its default"), cx);
                    cx.notify();
                }
            }
            other => return Err(other),
        }
        Ok(())
    }
}

/// The retention choices, with `current` added when it is not a preset.
pub fn backfill_options(current: BackfillPolicy) -> (Vec<BackfillPolicy>, usize) {
    let current = current.normalized();
    let mut options = BackfillPolicy::PRESETS.to_vec();
    let selected = options
        .iter()
        .position(|p| *p == current)
        .unwrap_or_else(|| {
            options.push(current);
            options.len() - 1
        });
    (options, selected)
}

/// An action's key, or where to find it when it has none.
fn display_keys_or_palette<A: gpui::Action + Default>() -> String {
    let hint = keymap::hint::<A>();
    if hint.is_empty() {
        format!(
            "{} and type its name",
            keymap::hint::<keymap::ToggleCommandPalette>()
        )
    } else {
        hint
    }
}

/// Keep the shortcut rows that match `filter` (case-insensitive, by title,
/// keys or section title) and the section headers that still have a row;
/// the filter field itself always stays. An empty filter keeps everything.
pub fn filter_shortcut_rows(rows: Vec<Row>, filter: &str) -> Vec<Row> {
    let needle = filter.trim().to_lowercase();
    if needle.is_empty() {
        return rows;
    }
    let needle_keys = display_keys(&needle).to_lowercase();
    let matches = |row: &Row, section: &str| {
        let text = row.spoken().to_lowercase();
        text.contains(&needle)
            || (!needle_keys.is_empty() && text.contains(&needle_keys))
            || section.contains(&needle)
    };
    let mut out: Vec<Row> = Vec::new();
    let mut header: Option<Row> = None;
    let mut section = String::new();
    for row in rows {
        match (&row.id, &row.control) {
            (RowId::ShortcutsFilter, _) => out.push(row),
            (_, Control::Header) => {
                section = row.label.to_lowercase();
                header = Some(row);
            }
            (_, Control::Note) | (RowId::ShortcutsResetAll, _) => {}
            _ if matches(&row, &section) => {
                if let Some(header) = header.take() {
                    out.push(header);
                }
                out.push(row);
            }
            _ => {}
        }
    }
    if out.len() == 1 {
        out.push(Row::note(format!(
            "No shortcut matches \"{}\".",
            filter.trim()
        )));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draft_becomes_gmails_filter_resource() {
        let draft = FilterDraft {
            from: " shop@example.com ".into(),
            subject: "invoice".into(),
            archive: true,
            mark_read: true,
            star: true,
            label: Some(LabelId::new("Label_7")),
            ..FilterDraft::default()
        };
        let spec = draft.spec();
        assert_eq!(spec.criteria.from.as_deref(), Some("shop@example.com"));
        assert_eq!(spec.criteria.subject.as_deref(), Some("invoice"));
        assert_eq!(spec.criteria.to, None, "empty fields are not criteria");
        assert_eq!(
            spec.action.add_label_ids,
            [
                LabelId::new("Label_7"),
                LabelId::new(system_labels::STARRED)
            ]
        );
        assert_eq!(
            spec.action.remove_label_ids,
            [
                LabelId::new(system_labels::INBOX),
                LabelId::new(system_labels::UNREAD)
            ]
        );
        assert!(spec.validate().is_ok());
        // Nothing to match, or nothing to do, is refused by the core.
        assert!(FilterDraft::default().spec().validate().is_err());
        let no_action = FilterDraft {
            from: "a@example.com".into(),
            ..FilterDraft::default()
        };
        assert!(no_action.spec().validate().is_err());
    }

    #[test]
    fn filters_read_as_sentences() {
        let draft = FilterDraft {
            from: "shop@example.com".into(),
            has_attachment: true,
            archive: true,
            label: Some(LabelId::new("Label_7")),
            ..FilterDraft::default()
        };
        let spec = draft.spec();
        assert_eq!(
            describe_criteria(&spec.criteria),
            "From shop@example.com · Has an attachment"
        );
        assert_eq!(
            describe_action(&spec.action, |_| "Receipts".to_owned()),
            "Skip the Inbox, label Receipts"
        );
        assert_eq!(
            describe_criteria(&FilterCriteria::default()),
            "Every message"
        );
        assert_eq!(
            describe_action(&FilterAction::default(), |_| String::new()),
            "Does nothing"
        );
    }

    #[test]
    fn dates_round_trip_through_the_text_field() {
        assert_eq!(parse_date("", false), Ok(None));
        assert_eq!(parse_date("   ", true), Ok(None));
        let start = parse_date("2026-12-24", false).unwrap();
        assert_eq!(date_text(start), "2026-12-24");
        let end = parse_date(" 2026-12-24 ", true).unwrap();
        assert_eq!(date_text(end), "2026-12-24");
        assert!(end > start, "the last day runs to its end");
        assert!(parse_date("24/12/2026", false).is_err());
        assert!(parse_date("2026-02-30", false).is_err());
        assert_eq!(date_text(None), "");
    }

    #[test]
    fn a_custom_retention_is_offered_alongside_the_presets() {
        let (options, selected) = backfill_options(BackfillPolicy::Months(12));
        assert_eq!(options.len(), BackfillPolicy::PRESETS.len());
        assert_eq!(options[selected], BackfillPolicy::Months(12));
        let (options, selected) = backfill_options(BackfillPolicy::Months(7));
        assert_eq!(options.len(), BackfillPolicy::PRESETS.len() + 1);
        assert_eq!(options[selected], BackfillPolicy::Months(7));
    }

    #[test]
    fn backfill_progress_is_one_line() {
        use rumomail_core::syncpolicy::BackfillProgress;
        assert_eq!(
            backfill_text(None, BackfillPolicy::Everything),
            "Not started"
        );
        let status = |phase, synced, total| SyncStatus {
            backfill: BackfillProgress {
                phase,
                threads_synced: synced,
                estimated_total: total,
                oldest_synced: None,
            },
            ..SyncStatus::default()
        };
        assert_eq!(
            backfill_text(
                Some(&status(BackfillPhase::Running, 250, 1000)),
                BackfillPolicy::Everything
            ),
            "Downloading: 250 conversations (25%)"
        );
        assert_eq!(
            backfill_text(
                Some(&status(BackfillPhase::Paused, 250, 0)),
                BackfillPolicy::Months(3)
            ),
            "Paused at 250 conversations"
        );
        assert!(
            backfill_text(
                Some(&status(BackfillPhase::Done, 10, 0)),
                BackfillPolicy::Months(1)
            )
            .contains("Older mail stays on the server")
        );
    }
}

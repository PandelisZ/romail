//! Settings › Learning: what RumoMail records, the heartbeat, what it has
//! learned (USER.md, MEMORY.md, editable), its suggestions and rules, the
//! run history and the activity log itself (with filters, and a way to
//! clear it).

use super::Settings;
use super::rows::{Row, RowId, TextKind, Value};
use crate::integration::learning::{GmailFilter, RuleRow};
use crate::state::AppState;
use crate::ui::components::toast::{self, Toast};
use crate::ui::learn::band;
use crate::ui::learn::{FREE_ID, FeedbackNote};
use gpui::{App, AppContext as _, Context};
use rumomail_core::learn::{
    ActivityFilter, ActivityKind, ActivityRecord, ActivitySource, HeartbeatRun,
};
use rumomail_core::time::Timestamp;
use rumomail_learn::feedback::{Preference, Undo};
use rumomail_learn::memory;

/// Activity rows shown.
pub const ACTIVITY_ROWS: u32 = 60;
/// Heartbeat runs shown.
pub const RUN_ROWS: usize = 10;
/// The interval choices.
pub const EVERY: [&str; 5] = ["15m", "30m", "1h", "2h", "4h"];

/// Activity kinds the viewer filters by (index 0 = all).
pub const KIND_FILTERS: [Option<ActivityKind>; 12] = [
    None,
    Some(ActivityKind::Seen),
    Some(ActivityKind::Archived),
    Some(ActivityKind::Trashed),
    Some(ActivityKind::Labeled),
    Some(ActivityKind::Snoozed),
    Some(ActivityKind::Replied),
    Some(ActivityKind::Ignored),
    Some(ActivityKind::Searched),
    Some(ActivityKind::LinkClicked),
    Some(ActivityKind::MarkedRead),
    Some(ActivityKind::Unsubscribed),
];

/// Sources the viewer filters by (index 0 = any).
pub const SOURCE_FILTERS: [Option<ActivitySource>; 7] = [
    None,
    Some(ActivitySource::Keyboard),
    Some(ActivitySource::Mouse),
    Some(ActivitySource::Canvas),
    Some(ActivitySource::Mcp),
    Some(ActivitySource::Automation),
    Some(ActivitySource::Derived),
];

/// What the page shows beyond the configuration.
#[derive(Clone, Debug, Default)]
pub struct PageState {
    pub activity: Vec<ActivityRecord>,
    pub user_md: String,
    pub memory_md: String,
    pub checklist: String,
    pub kind_filter: usize,
    pub source_filter: usize,
    pub memory_dir: String,
}

fn source_name(source: ActivitySource) -> &'static str {
    match source {
        ActivitySource::Keyboard => "keyboard",
        ActivitySource::Mouse => "mouse",
        ActivitySource::Canvas => "Canvas agent",
        ActivitySource::Mcp => "agent (MCP)",
        ActivitySource::Automation => "learned rule",
        ActivitySource::Derived => "worked out",
    }
}

fn when(ts: Timestamp) -> String {
    let local = rumomail_learn::schedule::local(ts);
    let today = rumomail_learn::schedule::local(Timestamp::now()).date();
    if local.date() == today {
        local.format("Today %H:%M").to_string()
    } else {
        local.format("%a %-d %b %H:%M").to_string()
    }
}

fn run_line(run: &HeartbeatRun) -> (String, String) {
    let mut label = format!("{} · {} ms", when(run.started_at), run.duration_ms);
    if run.deep {
        label.push_str(" · nightly");
    }
    if run.ai {
        label.push_str(" · Roder");
    }
    if run.notified {
        label.push_str(" · notified");
    }
    (label, run.summary.clone())
}

/// "Fired 12 times · last Today 09:14", "Hasn't fired yet".
fn fired(row: &RuleRow) -> String {
    match (row.stats.hits, row.stats.last) {
        (0, _) => "Hasn't fired yet".to_owned(),
        (1, Some(last)) => format!("Fired once · {}", when(last)),
        (n, Some(last)) => format!("Fired {n} times · last {}", when(last)),
        (n, None) => format!("Fired {n} times"),
    }
}

/// "Don't suggest unsubscribing from X" for a preference.
fn preference_line(p: &Preference) -> String {
    let who = if p.target.contains('@') {
        p.target.clone()
    } else {
        format!("anyone at {}", p.target)
    };
    let what: Vec<&str> = p
        .kinds
        .iter()
        .map(|k| match k {
            rumomail_core::learn::SuggestionKind::Unsubscribe => "unsubscribing",
            rumomail_core::learn::SuggestionKind::AutoLabel => "labels",
            rumomail_core::learn::SuggestionKind::AutoArchive => "archiving",
            rumomail_core::learn::SuggestionKind::SkipInbox => "skipping the Inbox",
            rumomail_core::learn::SuggestionKind::MarkRead => "marking read",
            rumomail_core::learn::SuggestionKind::Vip => "VIP",
            rumomail_core::learn::SuggestionKind::StopRule => "stopping rules",
        })
        .collect();
    if what.is_empty() {
        format!("Don't suggest anything about {who}")
    } else {
        format!("Don't suggest {} for {who}", what.join(" or "))
    }
}

/// "You said “keep them” (19 Dec)." from a preference's USER.md line.
fn said(line: &str) -> String {
    match line
        .split_once('“')
        .and_then(|(_, rest)| rest.split_once('”'))
    {
        Some((words, _)) => format!("You said “{words}”."),
        None => String::new(),
    }
}

/// The note's buttons: the offer and Undo.
fn note_buttons(rows: &mut Vec<Row>, note: &FeedbackNote, indent: u8) {
    if let Some(offer) = note.offer() {
        rows.push(Row::button(RowId::LearnExisting, offer).indent(indent));
    }
    if note.undo.is_some() {
        rows.push(Row::button(RowId::LearnNoteUndo, "Undo").indent(indent));
    }
}

fn activity_line(r: &ActivityRecord) -> (String, String) {
    let mut label = format!(
        "{} · {} · {}",
        when(r.ts),
        r.kind.label(),
        source_name(r.source)
    );
    if let Some(ms) = r.dwell_ms() {
        label.push_str(&format!(" · {:.1} s", ms as f64 / 1000.0));
    } else if let Some(value) = r.value.as_deref().filter(|v| !v.is_empty())
        && r.kind != ActivityKind::Snoozed
    {
        label.push_str(&format!(" · {value}"));
    }
    let who = r.sender.clone().unwrap_or_default();
    let detail = match (who.is_empty(), r.subject.is_empty()) {
        (false, false) => format!("{who} — {}", r.subject),
        (false, true) => who,
        (true, false) => r.subject.clone(),
        (true, true) => String::new(),
    };
    (label, detail)
}

/// Whether the free "Tell RumoMail" is being read.
fn thinking_free(cx: &App) -> bool {
    crate::ui::learn::hub(cx).is_some_and(|hub| hub.read(cx).is_pending(FREE_ID))
}

impl Settings {
    pub(super) fn learning_rows(&self, cx: &App) -> Vec<Row> {
        let config = &AppState::get(cx).config;
        let learning = &config.learning;
        let heartbeat = &config.heartbeat;
        let state = &self.learning;
        let snapshot = crate::ui::learn::hub(cx)
            .map(|hub| hub.read(cx).snapshot.clone())
            .unwrap_or_default();
        let available = crate::ui::learn::stack(cx).is_some();

        let mut rows = vec![
            Row::header("Learning"),
            Row::art(
                crate::brand::Illustration::CalloutAi,
                "RumoMail keeps a private log of what you do with mail on this Mac: what you open \
                 and for how long, what you archive, delete, label, snooze and answer. A \
                 heartbeat looks at it every half hour and suggests what you keep doing by \
                 hand. Never message bodies, one-time codes, passwords or tokens; kept for 90 \
                 days.",
            ),
            Row::toggle(RowId::LearnRecord, "Learn from what I do", learning.record),
            Row::toggle(
                RowId::LearnAutomate,
                "Automate what RumoMail is sure about",
                learning.automate,
            )
            .help(
                "Only label rules, after six consistent labellings by hand in 30 days with no \
                 exception. Announced in Canvas with Undo. Never unsubscribes, deletes or sends.",
            ),
            Row::toggle(
                RowId::LearnAiPass,
                "Let Roder look during heartbeats",
                learning.ai_pass,
            )
            .help(
                "Counts per sender, with senders and subjects as data. It can only propose; it \
                 never acts on mail.",
            ),
            Row::header("Heartbeat"),
            Row::toggle(RowId::HeartbeatEnabled, "Heartbeat", heartbeat.enabled),
            Row::choice(
                RowId::HeartbeatEvery,
                "Every",
                EVERY,
                EVERY
                    .iter()
                    .position(|e| *e == heartbeat.every.trim())
                    .unwrap_or(1),
            ),
            Row::text(
                RowId::HeartbeatHours,
                "Active hours",
                heartbeat.active_hours.clone(),
                "07:00-23:00",
                TextKind::Plain,
            )
            .help("Local time. The nightly pass runs at the first heartbeat after 03:00."),
            Row::text(
                RowId::HeartbeatChecklist,
                "Heartbeat checklist",
                state.checklist.clone(),
                "What should the heartbeat look out for?",
                TextKind::Multiline,
            )
            .help("HEARTBEAT.md: what Roder checks for at each heartbeat."),
            Row::button(RowId::HeartbeatNow, "Run a heartbeat now").disabled(!available),
        ];

        // Suggestions waiting (Canvas shows the first few).
        let (note, thinking) = crate::ui::learn::hub(cx)
            .map(|hub| {
                let hub = hub.read(cx);
                let thinking: Vec<String> = snapshot
                    .open
                    .iter()
                    .filter(|s| hub.is_pending(&s.id))
                    .map(|s| s.id.clone())
                    .collect();
                (hub.note.clone(), thinking)
            })
            .unwrap_or_default();
        if !snapshot.open.is_empty() || !snapshot.automated.is_empty() || note.is_some() {
            rows.push(Row::header("Suggestions"));
            // What the last typed instruction did (a revised rule is
            // listed below with its own undo).
            if let Some(note) = note.as_ref().filter(|n| {
                n.id != FREE_ID && n.resolved && !matches!(n.undo, Some(Undo::Revision(_)))
            }) {
                rows.push(Row::note(note.line.clone()));
                note_buttons(&mut rows, note, 1);
            }
            for s in &snapshot.automated {
                let typed = note
                    .as_ref()
                    .filter(|n| n.undo == Some(Undo::Revision(s.id.clone())));
                let line =
                    typed.map_or_else(|| band::learned(s, &snapshot.rules), |n| n.line.clone());
                rows.push(
                    Row::button(RowId::LearnUndo(s.id.clone()), line).help(format!(
                        "{} Press to undo.",
                        band::sentence(&band::announcement_reason(s))
                    )),
                );
                if let Some(offer) = typed.and_then(FeedbackNote::offer) {
                    rows.push(Row::button(RowId::LearnExisting, offer).indent(1));
                }
            }
            for s in &snapshot.open {
                rows.push(
                    Row::button(RowId::LearnAccept(s.id.clone()), band::title(s))
                        .help(format!("{} Press to accept.", band::sentence(&s.reason))),
                );
                rows.push(Row::button(RowId::LearnDismiss(s.id.clone()), "Dismiss").indent(1));
                let busy = thinking.contains(&s.id);
                rows.push(
                    Row::text(
                        RowId::LearnTell(s.id.clone()),
                        if busy {
                            "RumoMail is reading what you wrote…"
                        } else {
                            "Tell RumoMail what you want instead"
                        },
                        "",
                        crate::ui::learn::REPLY_PLACEHOLDER,
                        TextKind::Plain,
                    )
                    .indent(1)
                    .disabled(busy),
                );
                if let Some(note) = note.as_ref().filter(|n| n.id == s.id && !n.resolved) {
                    rows.push(Row::note(note.line.clone()).indent(1));
                }
            }
        }
        rows.push(Row::header("Rules"));
        rows.push(Row::note(
            "RumoMail files new mail by these as it arrives. To change one, remove it and tell \
             RumoMail again.",
        ));
        let free_busy = thinking_free(cx);
        rows.push(
            Row::text(
                RowId::LearnTellFree,
                if free_busy {
                    "RumoMail is reading what you wrote…"
                } else {
                    "Tell RumoMail a new rule"
                },
                "",
                crate::ui::learn::FREE_PLACEHOLDER,
                TextKind::Plain,
            )
            .help("Name a sender or a domain. Rules only file mail; they never delete or send.")
            .disabled(free_busy || !available),
        );
        if let Some(note) = note.as_ref().filter(|n| n.id == FREE_ID) {
            rows.push(Row::note(note.line.clone()).indent(1));
            note_buttons(&mut rows, note, 1);
        }
        for row in &snapshot.rule_rows {
            let id = row.rule.id;
            let confirming = self.confirm == Some(RowId::LearnRuleDelete(id));
            let mut help = format!(
                "{}. {}.",
                band::sentence(&row.origin).trim_end_matches('.'),
                fired(row)
            );
            if row.stats.paused {
                help.push_str(" Paused because you kept undoing it.");
            }
            // The rule itself, in the normal text colour (a paused one says
            // so on the right); what can be done with it sits under it.
            rows.push(
                Row::info(
                    row.what.clone(),
                    if row.stats.paused { "Paused" } else { "" },
                )
                .help(help),
            );
            if row.stats.paused {
                rows.push(Row::button(RowId::LearnRuleResume(id), "Let it run again").indent(1));
            }
            match &row.gmail {
                GmailFilter::Saved(_) => {
                    rows.push(Row::note("Also saved as a Gmail filter").indent(1));
                }
                GmailFilter::Available => rows.push(
                    Row::button(RowId::LearnRuleGmail(id), "Also save as a Gmail filter")
                        .indent(1)
                        .help("Gmail then files this mail even when RumoMail isn't running."),
                ),
                GmailFilter::Unavailable(why) => rows.push(
                    Row::button(RowId::LearnRuleGmail(id), "Also save as a Gmail filter")
                        .indent(1)
                        .disabled(true)
                        .help(why.clone()),
                ),
            }
            rows.push(
                Row::danger(
                    RowId::LearnRuleDelete(id),
                    if confirming {
                        "Press again to remove this rule"
                    } else {
                        "Remove"
                    },
                )
                .indent(1),
            );
        }
        if !snapshot.preferences.is_empty() {
            rows.push(Row::header("Don't suggest"));
            rows.push(Row::note(
                "What you told RumoMail not to suggest. Remove one and RumoMail may suggest it again.",
            ));
            for p in &snapshot.preferences {
                rows.push(
                    Row::button(
                        RowId::LearnPrefRemove(p.suggestion.clone()),
                        preference_line(p),
                    )
                    .help(format!("{} Press to remove.", said(&p.line))),
                );
            }
        }

        rows.push(Row::header("What RumoMail has learned"));
        rows.push(Row::note(format!(
            "Plain Markdown in {}. RumoMail keeps the lines with a bold subject up to date; \
             edit anything, or add your own.",
            state.memory_dir
        )));
        rows.push(
            Row::text(
                RowId::LearnUserMd,
                "USER.md",
                state.user_md.clone(),
                "Nothing learned yet",
                TextKind::Multiline,
            )
            .help("How you handle mail. Goes into Canvas briefings and the assistant."),
        );
        rows.push(
            Row::text(
                RowId::LearnMemoryMd,
                "MEMORY.md",
                state.memory_md.clone(),
                "Nothing remembered yet",
                TextKind::Multiline,
            )
            .help("Durable facts, dated."),
        );
        rows.push(Row::header("Heartbeat runs"));
        if snapshot.runs.is_empty() {
            rows.push(Row::note("No heartbeat has run yet."));
        }
        for run in snapshot.runs.iter().take(RUN_ROWS) {
            let (label, summary) = run_line(run);
            rows.push(Row::info(label, summary));
        }

        rows.push(Row::header("Activity"));
        rows.push(Row::choice(
            RowId::LearnFilterKind,
            "Show",
            KIND_FILTERS.iter().map(|k| match k {
                None => "Everything".to_owned(),
                Some(kind) => kind.label().to_owned(),
            }),
            state.kind_filter,
        ));
        rows.push(Row::choice(
            RowId::LearnFilterSource,
            "From",
            SOURCE_FILTERS.iter().map(|s| match s {
                None => "Anyone".to_owned(),
                Some(source) => {
                    let name = source_name(*source);
                    let mut chars = name.chars();
                    chars
                        .next()
                        .map(|c| c.to_uppercase().chain(chars).collect())
                        .unwrap_or_default()
                }
            }),
            state.source_filter,
        ));
        if state.activity.is_empty() {
            rows.push(Row::note(if learning.record {
                "Nothing recorded yet."
            } else {
                "Recording is off."
            }));
        }
        for r in &state.activity {
            let (label, detail) = activity_line(r);
            rows.push(Row::info(label, detail));
        }
        rows.push(
            Row::danger(
                RowId::LearnClear,
                if self.confirm == Some(RowId::LearnClear) {
                    "Press again to clear the activity history"
                } else {
                    "Clear activity history"
                },
            )
            .help("Removes the log. What RumoMail learned (the files above) and its rules stay.")
            .disabled(!available),
        );
        rows
    }

    /// Read the files and the activity log for the page (off the UI thread).
    pub(super) fn load_learning(&mut self, cx: &mut Context<Self>) {
        let Some(stack) = crate::ui::learn::stack(cx) else {
            return;
        };
        if let Some(hub) = crate::ui::learn::hub(cx) {
            hub.update(cx, |hub, cx| hub.refresh(cx));
        }
        let filter = ActivityFilter {
            kind: KIND_FILTERS[self.learning.kind_filter.min(KIND_FILTERS.len() - 1)],
            source: SOURCE_FILTERS[self.learning.source_filter.min(SOURCE_FILTERS.len() - 1)],
            limit: ACTIVITY_ROWS,
            ..Default::default()
        };
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    let _ = stack.memory.ensure();
                    (
                        stack.activity(&filter),
                        stack.memory.read(memory::USER_MD),
                        stack.memory.read(memory::MEMORY_MD),
                        stack.memory.read(memory::HEARTBEAT_MD),
                        stack.memory.dir.display().to_string(),
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                let state = &mut this.learning;
                (
                    state.activity,
                    state.user_md,
                    state.memory_md,
                    state.checklist,
                    state.memory_dir,
                ) = loaded;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn write_memory_file(&mut self, name: &'static str, text: String, cx: &mut Context<Self>) {
        let Some(stack) = crate::ui::learn::stack(cx) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { stack.memory.write(name, &text) })
                .await;
            this.update(cx, |this, cx| {
                if let Err(error) = result {
                    toast::show(Toast::error(format!("Could not save {name}: {error}")), cx);
                }
                this.load_learning(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Run a change to what was learned off the UI thread; a toast says
    /// how it went, then the page reloads.
    fn learn_call(
        &mut self,
        what: &'static str,
        cx: &mut Context<Self>,
        work: impl FnOnce(
            &crate::integration::learning::LearningStack,
        ) -> rumomail_core::Result<Option<String>>
        + Send
        + 'static,
    ) {
        let Some(stack) = crate::ui::learn::stack(cx) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { work(&stack) }).await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(Some(line)) => {
                        toast::show(Toast::success(line), cx);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        toast::show(Toast::error(format!("Could not {what}: {error}")), cx);
                    }
                }
                this.load_learning(cx);
            })
            .ok();
        })
        .detach();
    }

    /// The Learning page's rows; `Err` hands anything else back.
    pub(super) fn apply_learning(
        &mut self,
        id: RowId,
        value: Value,
        cx: &mut Context<Self>,
    ) -> Result<(), (RowId, Value)> {
        use RowId as R;
        use Value as V;
        let hub = crate::ui::learn::hub(cx);
        match (id, value) {
            (R::LearnRecord, V::Bool(on)) => self.config(cx, |c| c.learning.record = on),
            (R::LearnAutomate, V::Bool(on)) => self.config(cx, |c| c.learning.automate = on),
            (R::LearnAiPass, V::Bool(on)) => self.config(cx, |c| c.learning.ai_pass = on),
            (R::HeartbeatEnabled, V::Bool(on)) => self.config(cx, |c| c.heartbeat.enabled = on),
            (R::HeartbeatEvery, V::Index(i)) => {
                let every = EVERY.get(i).copied().unwrap_or("30m").to_owned();
                self.config(cx, |c| c.heartbeat.every = every);
            }
            (R::HeartbeatHours, V::Text(text)) => {
                let probe = rumomail_core::learn::HeartbeatConfig {
                    active_hours: text.trim().to_owned(),
                    ..Default::default()
                };
                if rumomail_core::learn::parse_window(&probe.active_hours).is_none() {
                    toast::show(
                        Toast::error("Active hours look like 07:00-23:00".to_owned()),
                        cx,
                    );
                } else {
                    self.config(cx, |c| c.heartbeat.active_hours = probe.active_hours);
                }
            }
            (R::HeartbeatChecklist, V::Text(text)) => {
                self.write_memory_file(memory::HEARTBEAT_MD, text, cx);
            }
            (R::LearnUserMd, V::Text(text)) => {
                self.write_memory_file(memory::USER_MD, memory::cap_user_md(&text), cx);
            }
            (R::LearnMemoryMd, V::Text(text)) => {
                self.write_memory_file(memory::MEMORY_MD, text, cx);
            }
            (R::HeartbeatNow, V::Press) => {
                if let Some(hub) = hub {
                    hub.update(cx, |hub, cx| hub.beat_now(cx));
                    toast::show(Toast::new("Heartbeat started".to_owned()), cx);
                }
            }
            (R::LearnAccept(id), V::Press) => {
                if let Some(hub) = hub {
                    let source = crate::ui::learn::source(cx);
                    hub.update(cx, |hub, cx| hub.accept(&id, source, cx));
                }
            }
            (R::LearnDismiss(id), V::Press) => {
                if let Some(hub) = hub {
                    hub.update(cx, |hub, cx| hub.dismiss(&id, cx));
                }
            }
            (R::LearnTell(id), V::Text(text)) => {
                if let Some(hub) = hub {
                    let source = crate::ui::learn::source(cx);
                    hub.update(cx, |hub, cx| hub.tell(&id, text, source, cx));
                }
            }
            (R::LearnNoteUndo, V::Press) => {
                if let Some(hub) = hub {
                    hub.update(cx, |hub, cx| hub.undo_note(cx));
                }
            }
            (R::LearnUndo(id), V::Press) => {
                if let Some(hub) = hub {
                    hub.update(cx, |hub, cx| hub.undo(&id, cx));
                }
            }
            (R::LearnRuleDelete(rule), V::Press) => {
                if self.confirmed(&R::LearnRuleDelete(rule), cx) {
                    self.learn_call("remove the rule", cx, move |stack| {
                        stack.delete_rule(rule).map(|_| None)
                    });
                }
            }
            (R::LearnTellFree, V::Text(text)) => {
                if let Some(hub) = hub {
                    let source = crate::ui::learn::source(cx);
                    hub.update(cx, |hub, cx| hub.tell_free(text, source, cx));
                }
            }
            (R::LearnExisting, V::Press) => {
                if let Some(hub) = hub {
                    hub.update(cx, |hub, cx| hub.apply_existing(cx));
                }
            }
            (R::LearnRuleResume(rule), V::Press) => {
                self.learn_call("resume the rule", cx, move |stack| {
                    stack
                        .resume_rule(rule)
                        .map(|_| Some("The rule runs again".to_owned()))
                });
            }
            (R::LearnRuleGmail(rule), V::Press) => {
                self.learn_call("save the Gmail filter", cx, move |stack| {
                    stack
                        .save_gmail_filter(rule)
                        .map(|_| Some("Saved as a Gmail filter".to_owned()))
                });
            }
            (R::LearnPrefRemove(suggestion), V::Press) => {
                self.learn_call("remove that", cx, move |stack| {
                    stack
                        .remove_preference(&suggestion)
                        .map(|_| Some("Removed. RumoMail may suggest it again".to_owned()))
                });
            }
            (R::LearnFilterKind, V::Index(i)) => {
                self.learning.kind_filter = i.min(KIND_FILTERS.len() - 1);
                self.load_learning(cx);
            }
            (R::LearnFilterSource, V::Index(i)) => {
                self.learning.source_filter = i.min(SOURCE_FILTERS.len() - 1);
                self.load_learning(cx);
            }
            (R::LearnClear, V::Press) => {
                if self.confirmed(&R::LearnClear, cx)
                    && let Some(stack) = crate::ui::learn::stack(cx)
                {
                    cx.spawn(async move |this, cx| {
                        let result = cx
                            .background_spawn(async move { stack.clear_history() })
                            .await;
                        this.update(cx, |this, cx| {
                            match result {
                                Ok(n) => toast::show(
                                    Toast::success(format!("Cleared {n} activity entries")),
                                    cx,
                                ),
                                Err(error) => toast::show(
                                    Toast::error(format!("Could not clear: {error}")),
                                    cx,
                                ),
                            };
                            this.load_learning(cx);
                        })
                        .ok();
                    })
                    .detach();
                }
            }
            other => return Err(other),
        }
        Ok(())
    }
}

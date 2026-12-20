//! Settings › Learning: what Romail records, the heartbeat, what it has
//! learned (USER.md, MEMORY.md, editable), its suggestions and rules, the
//! run history and the activity log itself (with filters, and a way to
//! clear it).

use super::Settings;
use super::rows::{Row, RowId, TextKind, Value};
use crate::state::AppState;
use crate::ui::components::toast::{self, Toast};
use crate::ui::learn::band;
use gpui::{App, AppContext as _, Context};
use romail_core::learn::{
    ActivityFilter, ActivityKind, ActivityRecord, ActivitySource, HeartbeatRun, RuleOrigin,
    SuggestionKind,
};
use romail_core::time::Timestamp;
use romail_learn::memory;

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
    let local = romail_learn::schedule::local(ts);
    let today = romail_learn::schedule::local(Timestamp::now()).date();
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
                "Romail keeps a private log of what you do with mail on this Mac: what you open \
                 and for how long, what you archive, delete, label, snooze and answer. A \
                 heartbeat looks at it every half hour and suggests what you keep doing by \
                 hand. Never message bodies, one-time codes, passwords or tokens; kept for 90 \
                 days.",
            ),
            Row::toggle(RowId::LearnRecord, "Learn from what I do", learning.record),
            Row::toggle(
                RowId::LearnAutomate,
                "Automate what Romail is sure about",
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
                n.resolved && !matches!(n.undo, Some(romail_learn::feedback::Undo::Revision(_)))
            }) {
                rows.push(Row::note(note.line.clone()));
                if note.undo.is_some() {
                    rows.push(Row::button(RowId::LearnNoteUndo, "Undo").indent(1));
                }
            }
            for s in &snapshot.automated {
                rows.push(
                    Row::button(RowId::LearnUndo(s.id.clone()), band::learned(s)).help(format!(
                        "{} Press to undo.",
                        band::sentence(&band::announcement_reason(s))
                    )),
                );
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
                            "Romail is reading what you wrote…"
                        } else {
                            "Tell Romail what you want instead"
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
        if !snapshot.rules.is_empty() {
            rows.push(Row::header("Learned rules"));
            rows.push(Row::note(
                "Applied by Romail to new mail as it arrives, on every account.",
            ));
            for rule in &snapshot.rules {
                let removes = |id: &str| {
                    rule.action
                        .remove_label_ids
                        .iter()
                        .any(|l| l.as_str() == id)
                };
                let what = if !rule.action.add_label_ids.is_empty() {
                    SuggestionKind::AutoLabel
                } else if removes("INBOX") && removes("UNREAD") {
                    SuggestionKind::AutoArchive
                } else if removes("INBOX") {
                    SuggestionKind::SkipInbox
                } else {
                    SuggestionKind::MarkRead
                };
                let origin = match rule.origin {
                    RuleOrigin::Accepted => "you accepted",
                    RuleOrigin::Auto => "learned",
                };
                rows.push(
                    Row::danger(
                        RowId::LearnRuleDelete(rule.id),
                        format!("{}: {}", what.verb(), rule.matcher.describe()),
                    )
                    .help(format!("{origin}. Press twice to remove.")),
                );
            }
        }

        rows.push(Row::header("What Romail has learned"));
        rows.push(Row::note(format!(
            "Plain Markdown in {}. Romail keeps the lines with a bold subject up to date; \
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
            .help("Removes the log. What Romail learned (the files above) and its rules stay.")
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
                let probe = romail_core::learn::HeartbeatConfig {
                    active_hours: text.trim().to_owned(),
                    ..Default::default()
                };
                if romail_core::learn::parse_window(&probe.active_hours).is_none() {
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
                if self.confirmed(&R::LearnRuleDelete(rule), cx)
                    && let Some(stack) = crate::ui::learn::stack(cx)
                {
                    cx.spawn(async move |this, cx| {
                        let result = cx
                            .background_spawn(async move { stack.delete_rule(rule) })
                            .await;
                        this.update(cx, |this, cx| {
                            if let Err(error) = result {
                                toast::show(
                                    Toast::error(format!("Could not remove the rule: {error}")),
                                    cx,
                                );
                            }
                            this.load_learning(cx);
                        })
                        .ok();
                    })
                    .detach();
                }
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

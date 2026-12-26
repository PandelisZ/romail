//! What each Settings page shows: current state turned into [`Row`]s.
//! Pure reads; changing a value is `Settings::apply` in the parent module.

use super::prefs::{self, Density, describe_minute, describe_seconds, presets_with};
use super::rows::{Row, RowId, TextKind, ThemeOption};
use super::{Page, Settings};
use crate::brand::Illustration;
use crate::format;
use crate::integration::cloud;
use crate::keymap::display_keys;
use crate::state::AppState;
use crate::theme::{Theme, ThemeMode};
use crate::ui::composer::send::keys as composer_keys;
use gpui::App;
use rumomail_core::account::{Availability, Feature};
use rumomail_core::ai::AiStatus;
use rumomail_core::color::{ACCOUNT_COLORS, normalize_hex};
use rumomail_core::identity::IdentitySource;
use rumomail_core::mcp::{ActionPolicy, McpServerStatus};
use rumomail_core::notify::NotifyRule;
use rumomail_core::otp::OtpPostAction;
use rumomail_core::{Account, Label, SyncPhase, SyncStatus, Timestamp};

pub const UNDO_WINDOWS: [u64; 5] = [0, 5, 10, 20, 30];
pub const FONT_SIZES: [u32; 7] = [12, 13, 14, 15, 16, 17, 18];
pub const CLEAR_DELAYS: [u64; 5] = [0, 30, 60, 120, 300];
pub const NOTCH_DURATIONS_MS: [u64; 5] = [3000, 4000, 6000, 8000, 10_000];
pub const POLICIES: [ActionPolicy; 3] =
    [ActionPolicy::Allow, ActionPolicy::Ask, ActionPolicy::Deny];
pub const POST_ACTIONS: [OtpPostAction; 3] = [
    OtpPostAction::None,
    OtpPostAction::MarkRead,
    OtpPostAction::Archive,
];
/// How many audit entries the Agents page shows.
pub const AUDIT_ROWS: u32 = 40;

/// The colours offered for accounts.
pub fn account_swatches() -> Vec<Option<String>> {
    ACCOUNT_COLORS
        .iter()
        .map(|c| Some((*c).to_owned()))
        .collect()
}

/// The colours offered for a label: "none", the palette, and the label's
/// current colour if it is not in the palette (a Gmail colour).
pub fn label_swatches(current: Option<&str>) -> (Vec<Option<String>>, Option<usize>) {
    let mut colors: Vec<Option<String>> = vec![None];
    colors.extend(account_swatches());
    let current = current.and_then(normalize_hex);
    let selected = match &current {
        None => Some(0),
        Some(hex) => {
            let found = colors
                .iter()
                .position(|c| c.as_deref().and_then(normalize_hex).as_ref() == Some(hex));
            Some(found.unwrap_or_else(|| {
                colors.push(Some(hex.clone()));
                colors.len() - 1
            }))
        }
    };
    (colors, selected)
}

/// "just now", "4 min ago", "2 h ago".
fn ago(at: Timestamp, now: Timestamp) -> String {
    match (now.0 - at.0).max(0) / 60_000 {
        0 => "just now".to_owned(),
        minutes @ 1..60 => format!("{minutes} min ago"),
        minutes => format!("{} h ago", minutes / 60),
    }
}

/// One line describing an account's sync worker.
pub fn sync_text(account: &Account, status: Option<&SyncStatus>) -> String {
    if !account.authenticated {
        return "Sign-in required".to_owned();
    }
    let Some(status) = status else {
        return "Not started".to_owned();
    };
    let with_error = |text: &str| match &status.error {
        Some(error) => format!("{text}: {error}"),
        None => text.to_owned(),
    };
    match status.phase {
        SyncPhase::Idle => match &status.error {
            Some(error) => format!("Last sync failed: {error}"),
            None if status.pending_mutations > 0 => format!(
                "Up to date, {} waiting to send",
                format::count_noun(u64::from(status.pending_mutations), "change", "changes")
            ),
            None => "Up to date".to_owned(),
        },
        SyncPhase::Initial if status.threads_total > 0 => format!(
            "Downloading mail: {} of {}",
            status.threads_done, status.threads_total
        ),
        SyncPhase::Initial => format!("Downloading mail: {}", status.threads_done),
        SyncPhase::Incremental => "Checking for new mail".to_owned(),
        SyncPhase::Backfill => format!(
            "Downloading older mail: {} so far",
            format::count_noun(
                status.backfill.threads_synced,
                "conversation",
                "conversations"
            )
        ),
        SyncPhase::Outbox => format!(
            "Sending {}",
            format::count_noun(u64::from(status.pending_mutations), "change", "changes")
        ),
        SyncPhase::Backoff => with_error("Retrying"),
        SyncPhase::Offline => with_error("Offline"),
        SyncPhase::AuthRequired => "Sign-in required".to_owned(),
        SyncPhase::Stopped => "Stopped".to_owned(),
    }
}

fn policy_label(policy: ActionPolicy) -> &'static str {
    match policy {
        ActionPolicy::Allow => "Allow",
        ActionPolicy::Ask => "Ask in app",
        ActionPolicy::Deny => "Deny",
    }
}

fn post_action_label(action: OtpPostAction) -> &'static str {
    match action {
        OtpPostAction::None => "Leave it",
        OtpPostAction::MarkRead => "Mark read",
        OtpPostAction::Archive => "Archive",
    }
}

fn seconds_choice(id: RowId, label: &str, current: u64, presets: &[u64], zero: &str) -> Row {
    let (values, selected) = presets_with(current, presets);
    Row::choice(
        id,
        label,
        values.iter().map(|v| describe_seconds(*v, zero)),
        selected,
    )
}

pub fn first_line(text: &str) -> String {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    match (lines.next(), lines.next()) {
        (Some(first), Some(_)) => format!("{first} …"),
        (Some(first), None) => first.to_owned(),
        _ => String::new(),
    }
}

impl Settings {
    /// The rows of the current page.
    pub fn rows(&self, cx: &App) -> Vec<Row> {
        match self.page {
            Page::General => self.general_rows(cx),
            Page::Accounts => self.account_rows(cx),
            Page::Sync => self.sync_rows(cx),
            Page::Sidebar => self.sidebar_rows(cx),
            Page::Labels => self.label_rows(cx),
            Page::Rules => self.rules_rows(cx),
            Page::Notifications => self.notification_rows(cx),
            Page::Assistant => self.assistant_rows(cx),
            Page::Learning => self.learning_rows(cx),
            Page::Agents => self.agent_rows(cx),
            Page::Shortcuts => self.shortcut_rows(),
            Page::Data => self.data_rows(cx),
        }
    }

    fn sync_rows(&self, cx: &App) -> Vec<Row> {
        let status = cloud::status(cx);
        let mut rows = vec![
            Row::header("RumoMail account"),
            Row::note(
                "Sign in on each computer and your mail accounts, settings, labels and channels \
                 are the same on all of them. It is optional: RumoMail works without it.",
            ),
        ];
        if cloud::signing_in(cx) {
            rows.push(Row::info("Signing in", "Go on in your browser"));
            rows.push(Row::button(RowId::SyncCancel, "Cancel"));
        } else if let Some(email) = &status.email {
            rows.push(Row::info("Signed in as", email.clone()));
            let state = match (&status.problem, status.synced_at) {
                (Some(problem), _) => problem.clone(),
                (None, _) if status.syncing => "Syncing…".to_owned(),
                (None, Some(at)) => format!("Synced {}", ago(at, Timestamp::now())),
                (None, None) => "Not synced yet".to_owned(),
            };
            rows.push(Row::info("Status", state));
            rows.push(if status.sign_in_again {
                Row::button(RowId::SyncSignIn, "Sign in again…")
            } else {
                Row::button(RowId::SyncNow, "Sync now")
            });
            rows.push(
                Row::button(RowId::SyncManage, "Manage account…")
                    .help("Your computers and everything that is synced, on rumomail.com."),
            );
            rows.push(
                Row::danger(
                    RowId::SyncSignOut,
                    if self.confirm == Some(RowId::SyncSignOut) {
                        "Press again to sign out"
                    } else {
                        "Sign out…"
                    },
                )
                .help("Everything stays on this computer. It only stops syncing."),
            );
        } else {
            rows.push(
                Row::button(RowId::SyncSignIn, "Sign in…")
                    .help("Opens rumomail.com in your browser. A new address gets an account."),
            );
        }
        rows.push(Row::header("What is synced"));
        rows.push(Row::info(
            "Synced",
            "Accounts, settings, themes, labels, channels",
        ));
        rows.push(Row::info("Never synced", "Mail and passwords"));
        rows.push(Row::note(
            "Each computer asks for the password of a mail account once. For a conversation in a \
             channel only its number and the channel are synced, not who wrote or what about.",
        ));
        rows
    }

    fn general_rows(&self, cx: &App) -> Vec<Row> {
        let config = &AppState::get(cx).config;
        let current_theme = Theme::get(cx);
        let mode = current_theme.mode;
        let modes = [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark];
        let density = prefs::density(cx);
        let theme_options: Vec<ThemeOption> = self
            .themes
            .iter()
            .map(|spec| ThemeOption {
                id: spec.id.clone(),
                name: spec.name.clone(),
                description: spec.description.clone(),
                builtin: spec.builtin,
            })
            .collect();
        let active_theme_idx = self
            .themes
            .iter()
            .position(|spec| spec.id == current_theme.id.as_ref())
            .unwrap_or(0);
        let active_theme_desc = self
            .themes
            .get(active_theme_idx)
            .map(|spec| spec.description.clone())
            .unwrap_or_default();
        let active_is_custom = !current_theme.spec.builtin;
        let active_theme_name = current_theme.name.to_string();
        let mut rows = vec![
            Row::header("Appearance"),
            Row::choice(
                RowId::Theme,
                "Theme",
                modes.iter().map(|m| m.label()),
                modes.iter().position(|m| *m == mode).unwrap_or(0),
            ),
            Row::choice(
                RowId::Density,
                "List density",
                Density::ALL.iter().map(|d| d.label()),
                Density::ALL.iter().position(|d| *d == density).unwrap_or(0),
            )
            .help("Height of the rows in the conversation list."),
            Row::themes(
                RowId::ColorTheme,
                "Colour theme",
                theme_options,
                active_theme_idx,
            )
            .help(active_theme_desc),
        ];
        if let Some(draft) = &self.theme_draft {
            let dark = draft.editing_dark(current_theme.dark);
            let colors = draft.colors(current_theme.dark);
            let accent_swatches: Vec<Option<String>> = crate::theme::ACCENT_SWATCHES
                .iter()
                .map(|c| Some((*c).to_owned()))
                .collect();
            let accent_selected = crate::theme::ACCENT_SWATCHES
                .iter()
                .position(|c| c.eq_ignore_ascii_case(&colors.accent));
            let bg_palette = if dark {
                &crate::theme::DARK_BG_SWATCHES
            } else {
                &crate::theme::LIGHT_BG_SWATCHES
            };
            let bg_swatches: Vec<Option<String>> =
                bg_palette.iter().map(|c| Some((*c).to_owned())).collect();
            let bg_selected = bg_palette
                .iter()
                .position(|c| c.eq_ignore_ascii_case(&colors.background));
            let polarity_idx = super::theme_builder::ThemePolarity::ALL
                .iter()
                .position(|p| *p == draft.polarity)
                .unwrap_or(0);
            let heading = if draft.editing_id.is_some() {
                "Editing custom theme"
            } else {
                "New custom theme"
            };
            rows.push(Row::note(format!(
                "{heading} — changes preview live across the window."
            )));
            rows.extend(
                [
                    Row::text(
                        RowId::DraftThemeName,
                        "Name",
                        draft.name.clone(),
                        "My Theme",
                        TextKind::Plain,
                    ),
                    Row::text(
                        RowId::DraftThemeDescription,
                        "Description",
                        draft.description.clone(),
                        "Short description",
                        TextKind::Plain,
                    ),
                    Row::choice(
                        RowId::DraftThemeAppearance,
                        "Appearance",
                        super::theme_builder::ThemePolarity::ALL
                            .iter()
                            .map(|p| p.label()),
                        polarity_idx,
                    )
                    .help(match draft.polarity {
                        super::theme_builder::ThemePolarity::Adaptive => {
                            "Editing the currently active light/dark variant; flip Theme above to edit the other."
                        }
                        _ => "Dark-only, Light-only, or Adaptive (separate light & dark palettes).",
                    }),
                    Row::swatches(
                        RowId::DraftThemeAccentSwatch,
                        "Accent palette",
                        accent_swatches,
                        accent_selected,
                    ),
                    Row::text(
                        RowId::DraftThemeAccentHex,
                        "Accent hex",
                        colors.accent.clone(),
                        "#0a84ff",
                        TextKind::Plain,
                    ),
                    Row::swatches(
                        RowId::DraftThemeBgSwatch,
                        "Background palette",
                        bg_swatches,
                        bg_selected,
                    )
                    .help("Sets background and automatically steps list and sidebar surfaces."),
                    Row::text(
                        RowId::DraftThemeBgHex,
                        "Background hex",
                        colors.background.clone(),
                        "#1c1916",
                        TextKind::Plain,
                    ),
                    Row::text(
                        RowId::DraftThemeSurfaceHex,
                        "List surface hex",
                        colors.surface.clone(),
                        "Auto from background",
                        TextKind::Plain,
                    ),
                    Row::text(
                        RowId::DraftThemeSidebarHex,
                        "Sidebar hex",
                        colors.sidebar.clone(),
                        "Auto from background",
                        TextKind::Plain,
                    ),
                    Row::text(
                        RowId::DraftThemeTextHex,
                        "Text hex",
                        colors.text.clone(),
                        "Auto (WCAG AA)",
                        TextKind::Plain,
                    ),
                    Row::menu(
                        RowId::DraftThemeFontUi,
                        "Theme UI font",
                        colors
                            .font_ui
                            .clone()
                            .unwrap_or_else(|| "System default".to_owned()),
                        "",
                    ),
                    Row::menu(
                        RowId::DraftThemeFontMono,
                        "Theme monospace font",
                        colors
                            .font_mono
                            .clone()
                            .unwrap_or_else(|| "Menlo (default)".to_owned()),
                        "",
                    ),
                    Row::button(RowId::DraftThemeSave, "Save theme"),
                    Row::button(RowId::DraftThemeCancel, "Cancel"),
                ]
                .map(|r| r.indent(1)),
            );
        } else {
            rows.push(
                Row::button(RowId::CreateCustomTheme, "Create custom theme…").help(
                    "Start from the current theme, pick colours and fonts with live preview, and save it.",
                ),
            );
            if active_is_custom {
                rows.push(Row::button(
                    RowId::EditCustomTheme,
                    format!("Edit \"{active_theme_name}\"…"),
                ));
                rows.push(Row::danger(
                    RowId::DeleteCustomTheme,
                    if self.confirm == Some(RowId::DeleteCustomTheme) {
                        format!("Press again to delete \"{active_theme_name}\"")
                    } else {
                        format!("Delete \"{active_theme_name}\"…")
                    },
                ));
            }
            rows.push(
                Row::button(RowId::OpenThemesFolder, "Open themes folder…").help(
                    "Custom themes are saved as .toml files here; you can also edit or share them directly.",
                ),
            );
        }
        let ui_font_value = config
            .ui
            .font_ui
            .clone()
            .unwrap_or_else(|| "System / theme default".to_owned());
        let mono_font_value = config
            .ui
            .font_mono
            .clone()
            .unwrap_or_else(|| "Menlo / theme default".to_owned());
        let current_font_size = if config.ui.font_size == 14 {
            15
        } else {
            config.ui.font_size.clamp(12, 18)
        };
        let font_size_idx = FONT_SIZES
            .iter()
            .position(|&s| s == current_font_size)
            .unwrap_or(3);
        rows.extend([
            Row::header("Fonts"),
            Row::menu(
                RowId::FontUi,
                "Interface font",
                ui_font_value,
                if config.ui.font_ui.is_some() {
                    "Override"
                } else {
                    ""
                },
            )
            .help("Choose any font installed on this Mac for lists, sidebar, and reading."),
            Row::menu(
                RowId::FontMono,
                "Monospace font",
                mono_font_value,
                if config.ui.font_mono.is_some() {
                    "Override"
                } else {
                    ""
                },
            )
            .help("Used for code blocks, preformatted mail, and technical details."),
            Row::choice(
                RowId::FontSize,
                "Reading text size",
                FONT_SIZES.iter().map(|s| format!("{s} px")),
                font_size_idx,
            )
            .help("Base font size for readable email bodies."),
            Row::toggle(
                RowId::DayHeaders,
                "Group conversations by day",
                config.list.day_headers,
            )
            .help("Today, Yesterday, the days of the last week, then months."),
            Row::header("Sending"),
            seconds_choice(
                RowId::UndoSend,
                "Undo send",
                config.sync.undo_send_secs,
                &UNDO_WINDOWS,
                "Off",
            )
            .help(format!(
                "How long a sent message waits before it leaves. {} takes it back.",
                display_keys(composer_keys::UNDO_SEND)
            )),
        ]);
        rows.extend(self.mail_rows(cx));
        rows.push(Row::header("Signatures"));
        let accounts = self.mailbox.read(cx).accounts();
        if accounts.is_empty() {
            rows.push(Row::note("Add an account to give it a signature."));
        }
        for account in accounts {
            rows.push(Row::text(
                RowId::AccountSignature(account.id),
                account.label(),
                account.signature.clone(),
                "No signature",
                TextKind::Multiline,
            ));
        }
        // A3: opt in to handling mail links; RumoMail never claims them by
        // itself.
        rows.push(Row::header("Mail links"));
        let current = super::default_mail_app_text(cx);
        let is_default = current == "RumoMail";
        rows.push(Row::info("Default mail app", current));
        if !is_default {
            rows.push(
                Row::button(
                    RowId::MakeDefaultMailApp,
                    "Make RumoMail the default mail app…",
                )
                .help(
                    "Mail links (mailto:) then open a new message in RumoMail; nothing is sent \
                     until you send it. macOS may ask you to confirm.",
                ),
            );
        }
        // R1: the reader's choice of part.
        rows.push(Row::header("Reading"));
        rows.push(
            Row::toggle(
                RowId::PreferPlainText,
                "Prefer plain text",
                config.reading.prefer_plain_text,
            )
            .help("Show the plain-text version of a message when it has one."),
        );
        // Full HTML ("Show emails as designed") and its remote images.
        rows.push(
            Row::toggle(
                RowId::FullHtml,
                "Show emails as designed (full HTML)",
                config.reading.full_html,
            )
            .help(
                "HTML mail is laid out as its sender designed it, on a white page. Nothing \
                 in it runs and links open in your browser. Turn this off to read mail in \
                 RumoMail's readable view instead: the text restyled for reading, without \
                 remote images. Each message can switch either way.",
            ),
        );
        rows.push(
            Row::toggle(
                RowId::LoadRemoteImages,
                "Load remote images",
                config.reading.load_remote_images,
            )
            .help(
                "Pictures from the sender's servers in messages shown as designed, over \
                 HTTPS and without cookies. Loading them can tell the sender when and \
                 where a message was opened. Off blocks every remote load.",
            ),
        );
        rows.push(
            Row::toggle(
                RowId::DarkenEmails,
                "Darken emails in dark mode",
                config.reading.darken_emails,
            )
            .help(
                "In dark mode, mail shown as designed gets dark colours so it does not \
                 glare at night: light backgrounds turn dark and dark text light, while \
                 brand colours stay recognisable and pictures are never inverted. Light \
                 mode is unchanged. The sun and moon button in the reader keeps a \
                 sender's mail in its original colours.",
            ),
        );
        // A18 / avatars: where sender pictures come from.
        rows.push(Row::header("Sender pictures"));
        rows.push(
            Row::toggle(
                RowId::AvatarsInList,
                "Show pictures in the conversation list",
                config.avatars.in_list,
            )
            .help("Comfortable density only; Compact rows show no pictures."),
        );
        rows.push(
            Row::toggle(
                RowId::AvatarsRemote,
                "Look up pictures online",
                config.avatars.remote_lookups,
            )
            .help(
                "Brand logos (BIMI), Gravatar and website icons. Only the sender's address \
                 (hashed for Gravatar) or domain leaves this Mac; never the mail itself.",
            ),
        );
        rows.push(
            Row::toggle(
                RowId::AvatarsContacts,
                "Use pictures from Contacts",
                config.avatars.contacts,
            )
            .help("macOS asks for permission the first time."),
        );
        rows.push(Row::button(RowId::AvatarsClear, "Clear saved pictures"));
        // A2: start-up.
        rows.push(Row::header("Start-up"));
        let login = super::login_item_state(cx);
        rows.push(match &login {
            Some(rumomail_platform::login_item::LoginItemStatus::Unavailable { reason }) => {
                Row::info("Open at login", reason.clone())
            }
            Some(status) => {
                let row = Row::toggle(RowId::OpenAtLogin, "Open at login", status.is_on());
                if *status == rumomail_platform::login_item::LoginItemStatus::RequiresApproval {
                    row.help(
                        "Waiting for your approval in System Settings > General > Login Items.",
                    )
                } else {
                    row.help("RumoMail opens in the background when you log in.")
                }
            }
            None => Row::info("Open at login", "Checking…"),
        });
        // Updates (Sparkle; see `crate::updates`).
        rows.push(Row::header("Updates"));
        if let Some(status) = crate::updates::status_text(cx) {
            rows.push(Row::info("Status", status));
        }
        // Off (demo, unbundled builds): the switches would do nothing, so
        // they are dimmed; "Check for updates…" still says why.
        let off = !crate::updates::available(cx);
        rows.push(
            Row::toggle(
                RowId::UpdatesAutoCheck,
                "Check for updates automatically",
                config.updates.automatically_check,
            )
            .disabled(off),
        );
        rows.push(
            Row::toggle(
                RowId::UpdatesAutoDownload,
                "Download updates automatically",
                config.updates.automatically_download,
            )
            .help("A downloaded update installs when you quit RumoMail.")
            .disabled(off),
        );
        rows.push(Row::button(RowId::UpdatesCheckNow, "Check for updates…"));
        rows.push(Row::header("Desktop widget"));
        rows.push(Row::art(
            Illustration::WidgetPlaceholder,
            "Unread counts and the newest conversations on your desktop or in Notification \
             Centre: right-click the desktop, choose Edit Widgets and look for RumoMail. \
             One-time codes never appear in it.",
        ));
        rows.push(Row::header("About"));
        rows.push(Row::about(format!(
            "RumoMail {}. A keyboard-first mail client for the Mac.",
            env!("CARGO_PKG_VERSION")
        )));
        rows
    }

    /// "Send as": the account's addresses. Its own address first; Gmail's
    /// "Send mail as" addresses are read-only here (changed in Gmail, with
    /// a refresh); addresses added here can be edited and removed. Any of
    /// them can be the one new mail starts from.
    fn identity_rows(&self, account: &Account, cx: &App) -> Vec<Row> {
        let mailbox = self.mailbox.read(cx);
        let id = account.id;
        let gmail = account.connection.settings().is_none();
        let mut rows = vec![Row::info("Send as", "").help(if gmail {
            "Addresses this account sends from. Gmail's \"Send mail as\" addresses come \
             from Gmail; others can be added here."
        } else {
            "Addresses this account sends from, through its own SMTP server. The server \
             must allow them."
        })];
        let several = mailbox.identities_of(id).count() > 1;
        for identity in mailbox.identities_of(id) {
            let email = identity.email.clone();
            let key = RowId::Identity(id, email.clone());
            let open = self.expanded.contains(&key);
            let name = identity.display_name(Some(account));
            let label = if name.is_empty() {
                email.clone()
            } else {
                format!("{name} <{email}>")
            };
            let mut detail: Vec<&str> = Vec::new();
            if identity.is_default && several {
                detail.push("Default");
            }
            match identity.source {
                IdentitySource::Gmail if !identity.is_primary_of(account) => {
                    detail.push("from Gmail")
                }
                IdentitySource::Manual => detail.push("added here"),
                _ => detail.push("account address"),
            }
            if !identity.verified {
                detail.push("not verified in Gmail");
            }
            rows.push(Row::disclosure(key, label, open, detail.join(" · "), None));
            if !open {
                continue;
            }
            let mut inner: Vec<Row> = Vec::new();
            if identity.is_editable() {
                inner.push(Row::text(
                    RowId::IdentityName(id, email.clone()),
                    "Name",
                    identity.name.clone(),
                    account.display_name.clone(),
                    TextKind::Plain,
                ));
                inner.push(
                    Row::text(
                        RowId::IdentityReplyTo(id, email.clone()),
                        "Reply-To",
                        identity.reply_to.clone().unwrap_or_default(),
                        "Replies come back to this address",
                        TextKind::Plain,
                    )
                    .help("Optional: where replies to mail from this address go."),
                );
                inner.push(Row::text(
                    RowId::IdentitySignature(id, email.clone()),
                    "Signature",
                    identity.signature.clone().unwrap_or_default(),
                    "The account's signature",
                    TextKind::Multiline,
                ));
            } else if identity.is_primary_of(account) {
                inner.push(Row::note(
                    "The account's own address: its name and signature are set above.",
                ));
            } else {
                inner.push(Row::info("Name", identity.name.clone()));
                if let Some(reply_to) = &identity.reply_to {
                    inner.push(Row::info("Reply-To", reply_to.clone()));
                }
                inner.push(Row::note(
                    "From Gmail's \"Send mail as\" settings: change or remove it in Gmail \
                     (Settings › Accounts), then refresh.",
                ));
            }
            if !identity.is_default {
                inner.push(
                    Row::button(
                        RowId::IdentityDefault(id, email.clone()),
                        "Use for new mail",
                    )
                    .disabled(!identity.verified),
                );
            }
            if identity.is_editable() {
                let remove = RowId::IdentityRemove(id, email.clone());
                inner.push(Row::danger(
                    remove.clone(),
                    if self.confirm.as_ref() == Some(&remove) {
                        format!("Press again to remove {email}")
                    } else {
                        "Remove address…".to_owned()
                    },
                ));
            }
            rows.extend(inner.into_iter().map(|row| row.indent(1)));
        }
        rows.push(
            Row::text(
                RowId::IdentityAdd(id),
                "Add an address",
                String::new(),
                "Name <address@example.com>",
                TextKind::Plain,
            )
            .help("Another address this account sends from (an alias)."),
        );
        if gmail {
            rows.push(
                Row::button(RowId::IdentityRefresh(id), "Refresh from Gmail")
                    .help("Reads \"Send mail as\" again (RumoMail also does every few hours)."),
            );
        }
        rows
    }

    fn account_rows(&self, cx: &App) -> Vec<Row> {
        let mailbox = self.mailbox.read(cx);
        let config = &AppState::get(cx).config;
        let mut rows = vec![Row::header("Accounts")];
        if mailbox.accounts().is_empty() {
            rows.push(Row::art(
                Illustration::EmptyNoAccount,
                "No account yet. Add one with your address and an app password: RumoMail keeps \
                 the password in your Keychain and your mail on this Mac.",
            ));
        }
        for (index, account) in mailbox.accounts().iter().enumerate() {
            let id = account.id;
            let open = self.expanded.contains(&RowId::Account(id));
            let status = sync_text(account, mailbox.sync_status(id));
            // The sidebar's order: cmd-1 is All accounts, cmd-2 the first.
            let key = crate::keymap::switch_account_keys(index)
                .map(|keys| format!("  {keys}"))
                .unwrap_or_default();
            let detail = if account.alias.is_some() {
                format!("{} · {status}{key}", account.email)
            } else {
                format!("{status}{key}")
            };
            rows.push(Row::disclosure(
                RowId::Account(id),
                account.label(),
                open,
                detail,
                Some(account.tag_color()),
            ));
            if !open {
                continue;
            }
            let swatches = account_swatches();
            let current = normalize_hex(&account.tag_color());
            let selected = swatches
                .iter()
                .position(|c| c.as_deref().and_then(normalize_hex) == current);
            rows.extend(
                [
                    Row::text(
                        RowId::AccountAlias(id),
                        "Alias",
                        account.alias.clone().unwrap_or_default(),
                        account.tag(),
                        TextKind::Plain,
                    )
                    .help("A short name shown instead of the address where space is tight."),
                    Row::swatches(RowId::AccountColor(id), "Colour", swatches, selected)
                        .help("Marks this account's mail everywhere."),
                    Row::text(
                        RowId::AccountName(id),
                        "Your name",
                        account.display_name.clone(),
                        "Name on mail you send",
                        TextKind::Plain,
                    ),
                    Row::text(
                        RowId::AccountSignature(id),
                        "Signature",
                        account.signature.clone(),
                        "No signature",
                        TextKind::Multiline,
                    ),
                    Row::choice(
                        RowId::AccountNotify(id),
                        "Notify about",
                        NotifyRule::ALL.iter().map(|rule| rule.describe()),
                        NotifyRule::ALL
                            .iter()
                            .position(|rule| *rule == account.notify)
                            .unwrap_or(0),
                    ),
                    if account.connection.settings().is_some() {
                        Row::button(RowId::AccountReauth(id), "Change app password or servers…")
                            .help(
                                "Paste a new app password (after revoking the old one, or when \
                             sign-in fails) or correct the IMAP and SMTP servers.",
                            )
                    } else {
                        Row::button(RowId::AccountReauth(id), "Sign in again…")
                            .help("Renews access when Google asks for a new sign-in.")
                    },
                    Row::danger(
                        RowId::AccountRemove(id),
                        if self.confirm == Some(RowId::AccountRemove(id)) {
                            let everywhere = cloud::status(cx).email.is_some();
                            format!(
                                "Press again to remove {} {}",
                                account.email,
                                if everywhere {
                                    "here and on your other computers"
                                } else {
                                    "and its cached mail"
                                }
                            )
                        } else {
                            "Remove account…".to_owned()
                        },
                    ),
                ]
                .map(|row| row.indent(1)),
            );
            // The addresses the account sends as.
            let at = rows.len() - 2;
            let identities: Vec<Row> = self
                .identity_rows(account, cx)
                .into_iter()
                .map(|row| {
                    let level = row.indent + 1;
                    row.indent(level)
                })
                .collect();
            rows.splice(at..at, identities);
            // Before "Sign in again" and "Remove": how it connects and
            // what it keeps.
            let at = rows.len() - 2;
            let more: Vec<Row> = self
                .account_more_rows(account, cx)
                .into_iter()
                .map(|row| row.indent(1))
                .collect();
            rows.splice(at..at, more);
        }
        rows.push(
            Row::button(RowId::AddAccount, "Add account…")
                .help("With your e-mail address and an app password."),
        );
        if mailbox.accounts().len() > 1 {
            rows.push(
                Row::button(RowId::AllAccounts, "Show all accounts together").help(format!(
                    "{} shows the unified view; {} switch to one account, in sidebar order.",
                    crate::keymap::display_keys_for(gpui::Action::name(
                        &crate::keymap::SwitchToAllAccounts
                    ))
                    .unwrap_or_else(|| display_keys("cmd-1")),
                    crate::keymap::switch_account_range()
                )),
            );
        }
        let advanced = self.expanded.contains(&RowId::AccountsAdvanced);
        rows.push(Row::disclosure(
            RowId::AccountsAdvanced,
            "Advanced",
            advanced,
            "Sign in with Google (OAuth client)",
            None,
        ));
        if advanced {
            rows.extend(
                [
                    Row::note(
                        "Only needed for Gmail filters, the vacation responder and label \
                         colours in Gmail. It uses the Gmail API with an OAuth client of your \
                         own (type \"Desktop app\", Gmail API enabled); the values are stored \
                         in config.toml on this Mac only.",
                    ),
                    Row::text(
                        RowId::GoogleClientId,
                        "Client ID",
                        config.google.client_id.clone().unwrap_or_default(),
                        "1234-abc.apps.googleusercontent.com",
                        TextKind::Plain,
                    ),
                    Row::text(
                        RowId::GoogleClientSecret,
                        "Client secret",
                        config.google.client_secret.clone().unwrap_or_default(),
                        "GOCSPX-…",
                        TextKind::Secret,
                    ),
                    Row::info(
                        "Status",
                        if config.google.is_configured() {
                            "OAuth client configured"
                        } else {
                            "No OAuth client yet"
                        },
                    ),
                    Row::button(
                        RowId::AddGoogleAccount,
                        "Sign in with Google (OAuth client required)…",
                    ),
                ]
                .map(|row| row.indent(1)),
            );
        }
        if config.demo {
            rows.push(Row::info("Mode", "Demo data (nothing is sent)"));
        }
        rows
    }

    /// Settings › Sidebar: every entry of the sidebar's top part and of
    /// its Mailboxes section, each with a check box and up / down buttons.
    fn sidebar_rows(&self, cx: &App) -> Vec<Row> {
        use crate::ui::sidebar::{customize, layout};
        let config = &AppState::get(cx).config.sidebar;
        let label = |key: &str| {
            customize::entry_label(key, cx)
                .map(|(title, _)| title)
                .unwrap_or_else(|| key.to_owned())
        };
        let shown = |key: &str| !layout::is_hidden(config, key);
        let mut rows = vec![
            Row::note(
                "Choose what the sidebar shows and in what order. A hidden entry keeps its \
                 shortcut, and \"Show hidden\" at the end of the Mailboxes section lists it \
                 again. You can also right-click or drag an entry in the sidebar.",
            ),
            Row::header("Top"),
        ];
        let present = customize::present_keys(cx);
        let accounts: Vec<&String> = present
            .iter()
            .filter(|k| k.starts_with("account:"))
            .collect();
        for key in present.iter().filter(|k| !layout::is_mailbox_key(k)) {
            let (up, down) = match accounts.iter().position(|k| *k == key) {
                Some(at) => (at > 0, at + 1 < accounts.len()),
                None => (false, false),
            };
            rows.push(Row::order(
                RowId::SidebarItem(key.clone()),
                label(key),
                shown(key),
                up,
                down,
            ));
        }
        rows.push(Row::header("Mailboxes"));
        let mailboxes = layout::arranged_mailboxes(config);
        let last = mailboxes.len().saturating_sub(1);
        for (at, key) in mailboxes.iter().enumerate() {
            rows.push(Row::order(
                RowId::SidebarItem(key.clone()),
                label(key),
                shown(key),
                at > 0,
                at < last,
            ));
        }
        rows.push(
            Row::button(RowId::SidebarReset, "Reset to default")
                .help("The default order, with nothing hidden. Accounts keep their order."),
        );
        rows
    }

    fn label_rows(&self, cx: &App) -> Vec<Row> {
        let mailbox = self.mailbox.read(cx);
        let accounts = mailbox.accounts();
        let Some(account) = self
            .labels_account
            .and_then(|id| mailbox.account(id))
            .or_else(|| mailbox.default_account())
        else {
            return vec![Row::note("Add an account to manage its labels.")];
        };
        let mut rows = Vec::new();
        if accounts.len() > 1 {
            rows.push(Row::choice(
                RowId::LabelsAccount,
                "Account",
                accounts.iter().map(|a| a.tag().to_owned()),
                accounts
                    .iter()
                    .position(|a| a.id == account.id)
                    .unwrap_or(0),
            ));
        }
        rows.push(Row::header(format!("Labels in {}", account.label())));
        rows.push(
            Row::text(
                RowId::NewLabel,
                "New label",
                "",
                "Name (use / to nest: Projects/Atlas)",
                TextKind::Plain,
            )
            .help("Created here first, then in Gmail."),
        );
        let labels = mailbox.labels(account.id);
        let (system, user): (Vec<&Label>, Vec<&Label>) =
            labels.iter().partition(|label| label.is_system());
        for label in user {
            self.push_label_rows(&mut rows, account, label, cx);
        }
        rows.push(Row::header("Gmail's own labels"));
        for label in system {
            rows.push(Row::toggle(
                RowId::LabelVisible(label.id.clone()),
                format!("Show {} in the sidebar", label.display_name()),
                label.show_in_sidebar,
            ));
        }

        rows.push(Row::header("Shared labels"));
        rows.push(Row::art(
            Illustration::CalloutSharedLabels,
            "A shared label has one name and colour and is linked to a Gmail label in each \
             account that takes part. Selecting it shows one merged list.",
        ));
        rows.push(Row::text(
            RowId::NewSharedLabel,
            "New shared label",
            "",
            "Name",
            TextKind::Plain,
        ));
        for shared in mailbox.shared_labels() {
            let id = shared.id;
            let open = self.expanded.contains(&RowId::Shared(id));
            rows.push(Row::disclosure(
                RowId::Shared(id),
                shared.name.clone(),
                open,
                format!(
                    "{} · {} unread",
                    format::count_noun(shared.links.len() as u64, "account", "accounts"),
                    shared.threads_unread
                ),
                shared.color.as_ref().map(|c| c.background.clone()),
            ));
            if !open {
                continue;
            }
            let (colors, selected) =
                label_swatches(shared.color.as_ref().map(|c| c.background.as_str()));
            let mut inner = vec![
                Row::text(
                    RowId::SharedName(id),
                    "Name",
                    shared.name.clone(),
                    "Name",
                    TextKind::Plain,
                )
                .help("Renames the linked Gmail labels too."),
                Row::swatches(RowId::SharedColor(id), "Colour", colors, selected),
                Row::button(RowId::SharedPushColor(id), "Use this colour in Gmail too")
                    .help("Applies where the colour is in Gmail's palette."),
            ];
            for account in accounts {
                inner.push(Row::toggle(
                    RowId::SharedLink(id, account.id),
                    format!("Include {}", account.label()),
                    shared.links.iter().any(|l| l.account_id == account.id),
                ));
            }
            inner.push(Row::danger(
                RowId::SharedDelete(id),
                if self.confirm == Some(RowId::SharedDelete(id)) {
                    "Press again to delete (the Gmail labels stay)".to_owned()
                } else {
                    "Delete shared label…".to_owned()
                },
            ));
            rows.extend(inner.into_iter().map(|row| row.indent(1)));
        }
        if !self.suggestions.is_empty() {
            rows.push(Row::header("Suggestions"));
            for (index, suggestion) in self.suggestions.iter().enumerate() {
                let names: Vec<&str> = suggestion
                    .members
                    .iter()
                    .filter_map(|m| mailbox.account(m.account_id))
                    .map(Account::tag)
                    .collect();
                rows.push(Row::button(
                    RowId::Suggestion(index),
                    if suggestion.existing.is_some() {
                        format!(
                            "Add {} to the shared label \"{}\"",
                            names.join(", "),
                            suggestion.name
                        )
                    } else {
                        format!("Merge \"{}\" across {}", suggestion.name, names.join(", "))
                    },
                ));
            }
        }
        rows
    }

    fn push_label_rows(&self, rows: &mut Vec<Row>, account: &Account, label: &Label, cx: &App) {
        let mailbox = self.mailbox.read(cx);
        let id = label.id.clone();
        let open = self.expanded.contains(&RowId::Label(id.clone()));
        let shared = mailbox.shared_label_of(account.id, &label.id);
        let mut detail = Vec::new();
        if label.threads_unread > 0 {
            detail.push(format!("{} unread", label.threads_unread));
        }
        if !label.show_in_sidebar {
            detail.push("hidden".to_owned());
        }
        if shared.is_some() {
            detail.push("shared".to_owned());
        }
        if label.id.is_local() {
            detail.push("waiting for Gmail".to_owned());
        }
        rows.push(Row::disclosure(
            RowId::Label(id.clone()),
            label.name.clone(),
            open,
            detail.join(" · "),
            label.effective_color().map(|c| c.background.clone()),
        ));
        if !open {
            return;
        }
        let (colors, selected) =
            label_swatches(label.effective_color().map(|c| c.background.as_str()));
        let notify_options = std::iter::once("Account setting")
            .chain(NotifyRule::ALL.iter().map(|rule| rule.describe()));
        let notify_selected = label.local.notify.map_or(0, |rule| {
            1 + NotifyRule::ALL.iter().position(|r| *r == rule).unwrap_or(0)
        });
        let remote_colors = self
            .capabilities(account)
            .availability(Feature::RemoteLabelColors);
        let mut inner = vec![
            Row::text(
                RowId::LabelName(id.clone()),
                "Name",
                label.name.clone(),
                "Name",
                TextKind::Plain,
            )
            .help("Nested labels move with it. Parent/Child nests a label."),
            Row::swatches(RowId::LabelColor(id.clone()), "Colour", colors, selected).help(
                match &remote_colors {
                    Availability::Unsupported { reason } => *reason,
                    _ => "Only in RumoMail; Gmail keeps its own colour.",
                },
            ),
        ];
        // Writing the colour to Gmail needs the Gmail API; an IMAP account
        // is told why (above) instead of being offered a button that fails.
        if remote_colors == Availability::Available {
            inner.push(
                Row::button(
                    RowId::LabelPushColor(id.clone()),
                    "Use this colour in Gmail too",
                )
                .help("Works for colours in Gmail's label palette."),
            );
        }
        inner.extend([
            Row::toggle(
                RowId::LabelVisible(id.clone()),
                "Show in the sidebar",
                label.show_in_sidebar,
            ),
            Row::choice(
                RowId::LabelNotify(id.clone()),
                "Notify about",
                notify_options,
                notify_selected,
            ),
        ]);
        if shared.is_none() {
            inner.push(
                Row::button(RowId::LabelShare(id.clone()), "Share across accounts")
                    .help("Makes a shared label of this name, linked to this label."),
            );
        }
        inner.push(Row::danger(
            RowId::LabelDelete(id.clone()),
            if self.confirm == Some(RowId::LabelDelete(id)) {
                // On a plain IMAP server a label is a folder: its mail is
                // moved to Archive before the folder goes (rumomail-imap).
                if self.capabilities(account).multiple_labels {
                    "Press again to delete (conversations keep their other labels)".to_owned()
                } else {
                    "Press again to delete (its mail moves to the Archive folder)".to_owned()
                }
            } else {
                "Delete label…".to_owned()
            },
        ));
        rows.extend(inner.into_iter().map(|row| row.indent(1)));
    }

    fn notification_rows(&self, cx: &App) -> Vec<Row> {
        let config = &AppState::get(cx).config;
        let n = &config.notifications;
        let otp = &config.otp;
        let hours: Vec<String> = (0..24u16).map(|h| describe_minute(h * 60)).collect();
        let hour_of = |minute: u16| usize::from((minute % 1440) / 60);
        let (notch_values, notch_selected) =
            presets_with(config.notch.duration_ms, &NOTCH_DURATIONS_MS);
        vec![
            Row::header("New mail"),
            Row::toggle(RowId::NotificationsEnabled, "Show notifications", n.enabled)
                .help("Which mail notifies is set per account (Accounts) and per label (Labels)."),
            Row::toggle(
                RowId::NotificationPreview,
                "Show sender, subject and a preview",
                n.show_preview,
            ),
            Row::toggle(RowId::NotificationSound, "Play a sound", n.sound),
            Row::toggle(
                RowId::DockBadge,
                "Unread count on the Dock icon",
                n.dock_badge,
            ),
            Row::header("Quiet hours"),
            Row::toggle(
                RowId::QuietHours,
                "Hold notifications back",
                n.quiet_hours.enabled,
            )
            .help("One-time codes are still shown."),
            Row::choice(
                RowId::QuietStart,
                "From",
                hours.clone(),
                hour_of(n.quiet_hours.start_minute),
            ),
            Row::choice(
                RowId::QuietEnd,
                "Until",
                hours,
                hour_of(n.quiet_hours.end_minute),
            ),
            Row::header("Notch popup"),
            Row::toggle(
                RowId::NotchEnabled,
                "Show the popup at the notch",
                config.notch.enabled,
            )
            .help("On displays without a notch it appears as a pill under the menu bar."),
            Row::toggle(
                RowId::NotchNewMail,
                "Also for new mail",
                n.notch_for_new_mail,
            ),
            Row::choice(
                RowId::NotchDuration,
                "Stays for",
                notch_values
                    .iter()
                    .map(|ms| describe_seconds(ms / 1000, "0 s")),
                notch_selected,
            ),
            Row::header("One-time codes"),
            Row::art(
                Illustration::CalloutCodes,
                "When a sign-in code arrives by mail, RumoMail shows it at the top of the screen \
                 and can copy it for you. The code stays on this Mac.",
            ),
            Row::toggle(
                RowId::OtpEnabled,
                "Detect sign-in codes in new mail",
                otp.enabled,
            )
            .help(
                "Found on this Mac. Codes are never sent to the assistant, logged, or shown in \
                 the widget.",
            ),
            Row::toggle(
                RowId::OtpAutoCopy,
                "Copy the code to the clipboard",
                otp.auto_copy,
            )
            .help("Marked so clipboard managers skip it."),
            seconds_choice(
                RowId::OtpAutoClear,
                "Clear it from the clipboard after",
                otp.auto_clear_secs,
                &CLEAR_DELAYS,
                "Never",
            ),
            Row::choice(
                RowId::OtpPostAction,
                "Then the message",
                POST_ACTIONS.iter().map(|a| post_action_label(*a)),
                POST_ACTIONS
                    .iter()
                    .position(|a| *a == otp.post_action)
                    .unwrap_or(0),
            ),
            Row::toggle(
                RowId::OtpNotify,
                "Post a notification for a code",
                otp.notify,
            ),
            Row::toggle(
                RowId::OtpShowCode,
                "Show the code in that notification",
                otp.show_code_in_notification,
            ),
        ]
    }

    fn assistant_rows(&self, cx: &App) -> Vec<Row> {
        let config = &AppState::get(cx).config;
        let status = self
            .ai_status
            .as_ref()
            .or_else(|| self.mailbox.read(cx).ai_status());
        let info = self.roder_info.clone().unwrap_or_default();
        let signed_in = info.sign_in_text(config.ai.model.as_deref());
        let status = if self.ai_checking {
            "Checking…".to_owned()
        } else {
            match status {
                None => "Checking…".to_owned(),
                // A21: which provider it is signed in with, not only that
                // the binary runs.
                Some(AiStatus::Available { version }) if !signed_in.is_empty() => {
                    format!("{signed_in} · Roder {version}")
                }
                Some(AiStatus::Available { version }) => format!("Roder {version} is ready"),
                Some(AiStatus::Disabled) => "Turned off".to_owned(),
                Some(AiStatus::Unavailable { message }) => message.clone(),
            }
        };
        let (model, provider) =
            super::assistant::current_model_text(&info, config.ai.model.as_deref());
        let listed = info.catalog.models.len();
        let model_help = if listed > 0 {
            let providers = info
                .catalog
                .providers
                .iter()
                .filter(|p| info.catalog.models.iter().any(|m| m.provider == p.id))
                .count();
            format!(
                "Choose from the {listed} models of {providers} provider{} Roder offers.",
                if providers == 1 { "" } else { "s" }
            )
        } else if self.roder_info.is_none() || super::assistant::RoderInfoCache::is_loading(cx) {
            "Asking Roder which models it offers…".to_owned()
        } else {
            "Roder listed no models; a reference can still be typed.".to_owned()
        };
        let canvas = &config.canvas;
        let mut rows = vec![
            Row::header("Assistant (no tools)"),
            Row::art(
                Illustration::CalloutAi,
                "Summaries, drafts and search help run through Roder on this Mac with your own \
                 subscription. Mail text is handed over as data, and this assistant runs \
                 without tools: it cannot act on what a message says.",
            ),
            Row::toggle(RowId::AiEnabled, "Use the assistant", config.ai.enabled),
            Row::info("Status", status),
            Row::button(RowId::AiConnect, "Choose your AI…")
                .help("ChatGPT, Claude, Gemini or an API key."),
            Row::menu(RowId::AiModelChoice, "Model", model, provider).help(model_help),
            Row::text(
                RowId::AiModel,
                "Model reference",
                config.ai.model.clone().unwrap_or_default(),
                "roder/<provider>/<model>",
                TextKind::Plain,
            )
            .help("What is passed to Roder; empty uses Roder's default."),
            Row::text(
                RowId::RoderPath,
                "Roder path",
                config
                    .ai
                    .roder_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                "Built in",
                TextKind::Plain,
            ),
            Row::button(RowId::AiRecheck, "Check again"),
            // A21: honest about what the Canvas agent can do.
            Row::header("Canvas agent"),
            Row::note(
                "The Canvas agent acts on your mail (archive, trash, label, organise, draft, \
                 find) and has shell access. It runs through the same Roder sign-in and does \
                 not stop to ask before it acts. These rules always hold:",
            ),
        ];
        for guardrail in rumomail_core::canvas::GUARDRAILS {
            let text = guardrail.trim_end_matches([';', '.']);
            let mut chars = text.chars();
            let text: String = match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            };
            rows.push(Row::note(format!("•  {text}.")));
        }
        rows.extend([
            Row::toggle(RowId::CanvasEnabled, "Use the Canvas", canvas.enabled),
            Row::toggle(
                RowId::CanvasBriefing,
                "Daily briefing",
                canvas.briefing_enabled,
            )
            .help("Written each morning, or when you first open the Canvas that day."),
            Row::toggle(
                RowId::CanvasUnattended,
                "Let the scheduled briefing act on mail",
                canvas.unattended_actions,
            )
            .help("Off: the briefing you did not ask for only reads. What you ask always acts."),
            Row::toggle(RowId::CanvasWebSearch, "Web search", canvas.web_search),
        ]);
        // Home: what the reader shows with no conversation open.
        let reading = &config.reading;
        rows.push(Row::header("Home"));
        rows.push(
            Row::toggle(
                RowId::HomeEnabled,
                "Show Home when no conversation is open",
                reading.home,
            )
            .help(
                "A short look at today in the empty reader: what needs you, Ask, and who \
                 you are waiting on. Showing it never calls the assistant.",
            ),
        );
        if reading.home {
            rows.extend([
                Row::toggle(RowId::HomeSummary, "Briefing summary", reading.home_summary),
                Row::toggle(
                    RowId::HomeSuggestions,
                    "Ask and suggestions",
                    reading.home_suggestions,
                ),
                Row::toggle(
                    RowId::HomeWaitingOnYou,
                    "Waiting on you",
                    reading.home_waiting_on_you,
                ),
                Row::toggle(
                    RowId::HomeWaitingOnThem,
                    "Waiting on them",
                    reading.home_waiting_on_them,
                )
                .help("Conversations where you wrote last and nobody has answered for days."),
            ]);
        }
        rows
    }

    fn agent_rows(&self, cx: &App) -> Vec<Row> {
        let state = AppState::get(cx);
        let mcp = &state.config.mcp;
        let status = match &self.mcp_status {
            Some(McpServerStatus::Listening { port }) => format!("Listening on port {port}"),
            Some(McpServerStatus::Failed { message }) => message.clone(),
            Some(McpServerStatus::Stopped) => "Stopped".to_owned(),
            None if mcp.enabled => "Starts with the app".to_owned(),
            None => "Off".to_owned(),
        };
        let policy = |id: RowId, label: &str, current: ActionPolicy| {
            Row::choice(
                id,
                label,
                POLICIES.iter().map(|p| policy_label(*p)),
                POLICIES.iter().position(|p| *p == current).unwrap_or(1),
            )
        };
        let mut rows = vec![
            Row::header("MCP server for local agents"),
            Row::art(
                Illustration::CalloutMcp,
                "Lets agents on this Mac read and act on your mail through RumoMail. It listens \
                 on 127.0.0.1 only and every client needs the access token.",
            ),
            Row::toggle(RowId::McpEnabled, "Run the MCP server", mcp.enabled),
            Row::info("Status", status),
            Row::button(
                RowId::McpCopyUrl,
                format!("Copy URL  {}", mcp.endpoint_url()),
            ),
            Row::text(
                RowId::McpPort,
                "Port",
                mcp.port.to_string(),
                "47800",
                TextKind::Plain,
            ),
            Row::header("Permissions"),
            Row::toggle(RowId::McpReadOnly, "Read-only", mcp.read_only)
                .help("Agents can search and read; nothing can be changed or sent."),
            policy(RowId::McpSend, "Sending mail", mcp.send),
            policy(RowId::McpTrash, "Moving to Trash", mcp.trash),
            policy(RowId::McpDeleteLabel, "Deleting labels", mcp.delete_label),
            Row::toggle(
                RowId::McpExposeCodes,
                "Let agents see one-time codes",
                mcp.expose_one_time_codes,
            )
            .help("Off: codes are replaced by a placeholder in everything agents read."),
            Row::header("Access token"),
        ];
        match &self.mcp_token {
            Some(Ok(_)) => {
                rows.push(Row::button(RowId::McpCopyToken, "Copy token"));
                rows.push(Row::danger(
                    RowId::McpRegenerateToken,
                    if self.confirm == Some(RowId::McpRegenerateToken) {
                        "Press again: every configured client stops working".to_owned()
                    } else {
                        "Regenerate token…".to_owned()
                    },
                ));
            }
            Some(Err(message)) => rows.push(Row::info("Token", message.clone())),
            None => rows.push(Row::note(
                "The token is created when the server first starts.",
            )),
        }
        if !self.mcp_snippets.is_empty() {
            rows.push(Row::header("Client setup"));
            for (index, (title, _)) in self.mcp_snippets.iter().enumerate() {
                rows.push(Row::button(
                    RowId::McpCopySnippet(index),
                    format!("Copy configuration for {title}"),
                ));
            }
        }
        rows.push(Row::header("Recent agent activity"));
        rows.push(Row::button(RowId::McpRefreshAudit, "Refresh"));
        if self.audit.is_empty() {
            rows.push(Row::note("No agent has called a tool yet."));
        }
        let now = Timestamp::now();
        for entry in &self.audit {
            let who = entry.client.as_deref().unwrap_or("unknown client");
            rows.push(Row::info(
                format!("{}  {}", format::list_date(entry.at, now), entry.tool),
                format!("{:?} · {who} · {}", entry.outcome, entry.summary),
            ));
        }
        rows
    }

    fn data_rows(&self, cx: &App) -> Vec<Row> {
        let config = &AppState::get(cx).config;
        let mut rows = vec![Row::header("Local cache")];
        match &self.stats {
            None => rows.push(Row::info("Cached mail", "Counting…")),
            Some(stats) => {
                rows.push(Row::info(
                    "Cached mail",
                    format!(
                        "{} in {}",
                        format::count_noun(stats.messages, "message", "messages"),
                        format::count_noun(stats.threads, "conversation", "conversations")
                    ),
                ));
                rows.push(Row::info(
                    "Message text kept offline",
                    format::count_noun(stats.bodies, "message", "messages"),
                ));
                rows.push(Row::info(
                    "Database size",
                    if stats.db_bytes == 0 {
                        "In memory".to_owned()
                    } else {
                        format::file_size(stats.db_bytes)
                    },
                ));
                rows.push(Row::info(
                    "Changes waiting to sync",
                    stats.pending_mutations.to_string(),
                ));
            }
        }
        if let Some(bytes) = self.attachment_bytes {
            rows.push(Row::info(
                "Downloaded attachments",
                format::file_size(bytes),
            ));
        }
        rows.push(Row::button(RowId::RefreshStats, "Recount"));
        rows.push(
            Row::danger(
                RowId::ClearCache,
                if self.confirm == Some(RowId::ClearCache) {
                    "Press again to clear the cache".to_owned()
                } else {
                    "Clear cache…".to_owned()
                },
            )
            .help(
                "Removes downloaded mail and attachments from this Mac and downloads it again. \
                 Accounts, labels, drafts and unsent changes stay. Nothing changes in Gmail.",
            ),
        );
        rows.push(Row::header("Storage"));
        rows.push(Row::info(
            "Location",
            if config.demo {
                "Demo data, kept in memory".to_owned()
            } else {
                config.paths.data_dir.display().to_string()
            },
        ));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::AccountId;

    fn account(authenticated: bool) -> Account {
        Account {
            connection: Default::default(),
            id: AccountId(1),
            email: "ada@example.com".into(),
            display_name: "Ada".into(),
            position: 0,
            color_index: 0,
            alias: None,
            color: None,
            notify: NotifyRule::default(),
            signature: String::new(),
            authenticated,
            created_at: Timestamp::from_secs(0),
        }
    }

    #[test]
    fn sync_status_reads_as_a_sentence() {
        let ok = account(true);
        assert_eq!(sync_text(&ok, None), "Not started");
        assert_eq!(sync_text(&ok, Some(&SyncStatus::default())), "Up to date");
        let initial = SyncStatus {
            phase: SyncPhase::Initial,
            threads_done: 120,
            threads_total: 900,
            ..SyncStatus::default()
        };
        assert_eq!(
            sync_text(&ok, Some(&initial)),
            "Downloading mail: 120 of 900"
        );
        let offline = SyncStatus {
            phase: SyncPhase::Offline,
            error: Some("no network".into()),
            ..SyncStatus::default()
        };
        assert_eq!(sync_text(&ok, Some(&offline)), "Offline: no network");
        let outbox = SyncStatus {
            phase: SyncPhase::Outbox,
            pending_mutations: 3,
            ..SyncStatus::default()
        };
        assert_eq!(sync_text(&ok, Some(&outbox)), "Sending 3 changes");
        // A revoked token wins over whatever the worker last said.
        assert_eq!(
            sync_text(&account(false), Some(&SyncStatus::default())),
            "Sign-in required"
        );
    }

    #[test]
    fn label_swatches_offer_none_and_keep_gmail_colours() {
        let (colors, selected) = label_swatches(None);
        assert_eq!(colors[0], None);
        assert_eq!(selected, Some(0));
        assert_eq!(colors.len(), 1 + ACCOUNT_COLORS.len());

        let known = ACCOUNT_COLORS[3].to_uppercase();
        assert_eq!(label_swatches(Some(&known)).1, Some(4));

        let (colors, selected) = label_swatches(Some("#123456"));
        assert_eq!(colors.len(), 2 + ACCOUNT_COLORS.len());
        assert_eq!(colors[selected.unwrap()].as_deref(), Some("#123456"));
    }

    #[test]
    fn signatures_are_summarised_by_their_first_line() {
        assert_eq!(first_line("Ada\nEngine Works"), "Ada …");
        assert_eq!(first_line("\nAda\n"), "Ada");
        assert_eq!(first_line("  \n"), "");
    }
}

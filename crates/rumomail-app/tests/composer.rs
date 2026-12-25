//! The composer, driven by keystrokes through the shell against the
//! in-memory demo provider.

mod stack;

mod hang_guard;
use gpui::{Entity, TestAppContext, VisualTestContext};
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::demo::{DemoAi, DemoProvider};
use rumomail_app::state::{AppState, Services};
use rumomail_app::ui::composer::schedule::{Typed, describe, local_clock};
use rumomail_app::ui::composer::send::KeepUnscheduled;
use rumomail_app::ui::composer::send::{self, RemoveLastAttachment, UndoSend};
use rumomail_app::ui::composer::{
    AUTOSAVE_DELAY, ComposeIntent, Composer, ComposerLayout, SaveState,
};
use rumomail_app::ui::shell::{OverlayKind, Shell};
use rumomail_app::ui::text_input::TextInput;
use rumomail_core::identity::Identity;
use rumomail_core::query::AccountScope;
use rumomail_core::richtext::{BlockStyle, draft_html};
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::{Account, Address, ComposeMode, Draft, ThreadSummary};
use rumomail_core::{BodyBlock, Timestamp};
use std::time::Duration;

fn open_shell(cx: &mut TestAppContext) -> (Entity<Shell>, DemoProvider, &mut VisualTestContext) {
    let provider = DemoProvider::with_size(40);
    cx.update(|cx| {
        AppState::install(Services::from_demo(&provider, DemoAi::instant()), cx);
        app::init(
            &LaunchOptions {
                dark: Some(true),
                ..Default::default()
            },
            cx,
        );
    });
    hang_guard::arm();
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    (shell, provider, cx)
}

fn keys(cx: &mut VisualTestContext, keystrokes: &str) {
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

fn type_text(cx: &mut VisualTestContext, text: &str) {
    cx.simulate_input(text);
    cx.run_until_parked();
}

fn overlay(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<OverlayKind> {
    shell.read_with(cx, |shell, _| shell.overlay())
}

fn toasts(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Vec<String> {
    shell.read_with(cx, |shell, cx| {
        shell
            .toasts()
            .read(cx)
            .messages()
            .iter()
            .map(ToString::to_string)
            .collect()
    })
}

/// The composer that is open (there is exactly one in these tests unless
/// a test says otherwise).
fn composer(cx: &mut VisualTestContext) -> Entity<Composer> {
    let open = cx.update(|_, cx| send::open_composers(cx));
    assert_eq!(open.len(), 1, "one composer is open");
    open.into_iter().next().unwrap()
}

fn draft_of(composer: &Entity<Composer>, cx: &mut VisualTestContext) -> Draft {
    composer.read_with(cx, |composer, cx| {
        composer.draft_lenient(cx).expect("the composer is ready")
    })
}

fn accounts(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Vec<Account> {
    shell.read_with(cx, |shell, cx| shell.mailbox().read(cx).accounts().to_vec())
}

fn cursor_thread(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> ThreadSummary {
    shell.read_with(cx, |shell, cx| {
        shell
            .thread_list()
            .read(cx)
            .selected_thread()
            .cloned()
            .expect("the cursor row is loaded")
    })
}

fn stored_subjects(provider: &DemoProvider) -> Vec<String> {
    provider
        .list_drafts(AccountScope::All)
        .unwrap()
        .into_iter()
        .map(|draft| draft.subject)
        .collect()
}

/// A contact the demo data knows, for autocomplete.
fn known_contact(provider: &DemoProvider) -> rumomail_core::Address {
    provider
        .suggest_contacts(AccountScope::All, "", 1)
        .unwrap()
        .into_iter()
        .next()
        .expect("the demo data has contacts")
}

#[gpui::test]
fn recipients_become_chips_and_autocomplete_from_the_cache(cx: &mut TestAppContext) {
    let (_shell, provider, cx) = open_shell(cx);
    let contact = known_contact(&provider);
    keys(cx, "c");
    let composer = composer(cx);
    let to = composer.read_with(cx, |c, _| c.to().clone());

    // A comma turns what was typed into a chip.
    type_text(cx, "first@example.com,");
    to.read_with(cx, |to, cx| {
        assert_eq!(to.chips().len(), 1);
        assert_eq!(to.chips()[0].email, "first@example.com");
        assert_eq!(to.pending_text(cx), "");
    });

    // Typing a prefix offers contacts from the cache; enter takes the first.
    let prefix: String = contact.email.chars().take(3).collect();
    type_text(cx, &prefix);
    let suggested = to.read_with(cx, |to, _| to.suggestions().to_vec());
    assert!(!suggested.is_empty(), "contacts starting with {prefix:?}");
    assert!(suggested.iter().all(|a| {
        a.email.to_lowercase().starts_with(&prefix.to_lowercase())
            || a.display()
                .to_lowercase()
                .split_whitespace()
                .any(|word| word.starts_with(&prefix.to_lowercase()))
    }));
    keys(cx, "enter");
    to.read_with(cx, |to, cx| {
        assert_eq!(to.chips().len(), 2);
        assert_eq!(to.chips()[1].email, suggested[0].email);
        assert_eq!(to.pending_text(cx), "", "the prefix was replaced");
        assert!(to.suggestions().is_empty());
    });

    // Down moves through the offers. One letter matches more people.
    type_text(cx, &prefix[..1]);
    let suggested = to.read_with(cx, |to, _| to.suggestions().to_vec());
    assert!(
        suggested
            .iter()
            .all(|a| a.email != to.read_with(cx, |to, _| to.chips()[1].email.clone())),
        "people already added are not offered again"
    );
    if suggested.len() > 1 {
        keys(cx, "down");
        assert_eq!(to.read_with(cx, |to, _| to.highlighted()), 1);
        keys(cx, "enter");
        to.read_with(cx, |to, _| {
            assert_eq!(to.chips()[2].email, suggested[1].email)
        });
    } else {
        // Nobody else matches: finish the address by hand.
        type_text(cx, "zz@example.com,");
        assert_eq!(to.read_with(cx, |to, _| to.chips().len()), 3);
    }

    // Backspace in the empty field removes the last chip.
    let before = to.read_with(cx, |to, _| to.chips().len());
    keys(cx, "backspace");
    assert_eq!(to.read_with(cx, |to, _| to.chips().len()), before - 1);

    // Something that is not an address stays as text and blocks sending.
    type_text(cx, "not an address");
    keys(cx, "cmd-enter");
    composer.read_with(cx, |composer, cx| {
        assert!(composer.error().is_some(), "sending was refused");
        assert_eq!(composer.to().read(cx).pending_text(cx), "not an address");
    });
}

#[gpui::test]
fn tab_walks_the_fields_and_cc_bcc_can_be_shown(cx: &mut TestAppContext) {
    let (_shell, provider, cx) = open_shell(cx);
    keys(cx, "c");
    let composer = composer(cx);
    assert!(!composer.read_with(cx, |c, _| c.shows_cc()));

    type_text(cx, "to@example.com");
    // Tab commits the address and moves on to the subject, then the body.
    keys(cx, "tab");
    type_text(cx, "Lunch");
    keys(cx, "tab");
    type_text(cx, "Thursday?");
    let draft = draft_of(&composer, cx);
    assert_eq!(draft.to.len(), 1);
    assert_eq!(draft.to[0].email, "to@example.com");
    assert_eq!(draft.subject, "Lunch");
    assert!(draft.body.starts_with("Thursday?"));

    // cmd-shift-c shows Cc and Bcc and puts the cursor in Cc.
    keys(cx, "cmd-shift-c");
    assert!(composer.read_with(cx, |c, _| c.shows_cc()));
    type_text(cx, "cc@example.com");
    keys(cx, "tab");
    type_text(cx, "hidden@example.com");
    keys(cx, "tab");
    let draft = draft_of(&composer, cx);
    assert_eq!(draft.cc.len(), 1);
    assert_eq!(draft.cc[0].email, "cc@example.com");
    assert_eq!(draft.bcc.len(), 1);
    assert_eq!(draft.bcc[0].email, "hidden@example.com");

    // Escape keeps it as a draft with every field.
    keys(cx, "escape");
    let drafts = provider.list_drafts(AccountScope::All).unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].subject, "Lunch");
    assert_eq!(drafts[0].bcc[0].email, "hidden@example.com");
}

#[gpui::test]
fn drafts_are_saved_while_typing(cx: &mut TestAppContext) {
    let (_shell, provider, cx) = open_shell(cx);
    keys(cx, "c");
    let composer = composer(cx);
    assert_eq!(
        composer.read_with(cx, |c, _| c.save_state().clone()),
        SaveState::Untouched
    );
    // The service may already hold the blank draft it handed out.
    assert!(stored_subjects(&provider).iter().all(String::is_empty));

    type_text(cx, "someone@example.com");
    keys(cx, "tab");
    type_text(cx, "Notes");
    assert_eq!(
        composer.read_with(cx, |c, _| c.save_state().clone()),
        SaveState::Unsaved
    );
    assert!(
        stored_subjects(&provider).iter().all(String::is_empty),
        "nothing is written on every key"
    );

    cx.executor()
        .advance_clock(AUTOSAVE_DELAY + Duration::from_millis(100));
    cx.run_until_parked();
    assert_eq!(
        composer.read_with(cx, |c, _| c.save_state().clone()),
        SaveState::Saved
    );
    let drafts = provider.list_drafts(AccountScope::All).unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].subject, "Notes");

    // Later edits update the same draft.
    type_text(cx, " for Monday");
    cx.executor()
        .advance_clock(AUTOSAVE_DELAY + Duration::from_millis(100));
    cx.run_until_parked();
    let drafts = provider.list_drafts(AccountScope::All).unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].subject, "Notes for Monday");
}

#[gpui::test]
fn the_from_account_can_be_switched_and_brings_its_signature(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let all = accounts(&shell, cx);
    assert!(all.len() >= 2, "the demo data has several accounts");
    for (account, signature) in all
        .iter()
        .zip(["-- \nFirst signature", "-- \nSecond signature"])
    {
        let mut account = account.clone();
        account.signature = signature.to_owned();
        MailService::update_account(&provider, &account).unwrap();
    }
    cx.run_until_parked();

    keys(cx, "c");
    let composer = composer(cx);
    let first = composer.read_with(cx, |c, _| c.from_account()).unwrap();
    let draft = draft_of(&composer, cx);
    assert!(draft.body.ends_with("First signature"), "{:?}", draft.body);

    // Write above the signature, then switch the sender.
    composer.update_in(cx, |composer, _, cx| {
        composer.body().update(cx, |body, cx| {
            body.set_selection(0..0, cx);
            body.insert("Hello", cx);
        });
    });
    // `cmd-shift-f` opens the From picker on the current address; the
    // next one down is the other account's.
    keys(cx, "cmd-shift-f");
    assert!(composer.read_with(cx, |c, _| c.from_menu().is_some()));
    keys(cx, "down enter");
    let second = composer.read_with(cx, |c, _| c.from_account()).unwrap();
    assert_ne!(first, second);
    let draft = draft_of(&composer, cx);
    assert_eq!(draft.account_id, second);
    assert!(draft.body.starts_with("Hello"), "{:?}", draft.body);
    assert!(draft.body.ends_with("Second signature"), "{:?}", draft.body);
    assert!(!draft.body.contains("First signature"));

    // A reply can move to another account too: it leaves the conversation
    // of the old account but keeps the headers that thread it for the
    // recipients.
    drop(composer);
    keys(cx, "escape");
    cx.run_until_parked();
    let thread = cursor_thread(&shell, cx);
    keys(cx, "r");
    let reply = self::composer(cx);
    assert_eq!(
        reply.read_with(cx, |c, _| c.from_account()),
        Some(thread.key.account_id)
    );
    let before = draft_of(&reply, cx);
    assert!(before.thread_id.is_some());
    keys(cx, "cmd-shift-f");
    keys(cx, "down enter");
    let moved = draft_of(&reply, cx);
    assert_ne!(moved.account_id, thread.key.account_id);
    assert_eq!(moved.thread_id, None);
    assert_eq!(moved.in_reply_to, before.in_reply_to);
    assert_eq!(moved.references, before.references);
    assert_eq!(moved.to, before.to);
    assert_eq!(moved.subject, before.subject);
}

/// The demo's first account with a second address ("Ada (Sales)") that has
/// its own Reply-To and signature.
fn add_sales_alias(
    shell: &Entity<Shell>,
    provider: &DemoProvider,
    cx: &mut VisualTestContext,
) -> Identity {
    let first = accounts(shell, cx).remove(0);
    let mut sales = Identity::manual(first.id, "sales@demo.example", "Ada (Sales)");
    sales.reply_to = Some("team@demo.example".into());
    sales.signature = Some("-- \nThe sales team".into());
    MailService::save_identity(provider, &sales).unwrap();
    cx.run_until_parked();
    sales
}

#[gpui::test]
fn the_from_picker_lists_every_identity_and_sends_as_the_chosen_one(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let all = accounts(&shell, cx);
    let sales = add_sales_alias(&shell, &provider, cx);

    keys(cx, "c");
    let composer = composer(cx);
    // New mail starts from the account's default identity.
    let draft = draft_of(&composer, cx);
    assert_eq!(draft.account_id, all[0].id);
    assert_eq!(
        composer
            .read_with(cx, |c, cx| c.from_identity(cx))
            .unwrap()
            .email,
        all[0].email
    );

    // The picker: every identity of every account, grouped by account, the
    // current one highlighted.
    keys(cx, "cmd-shift-f");
    let menu = composer
        .read_with(cx, |c, _| c.from_menu().cloned())
        .expect("the picker is open");
    let labels: Vec<String> = menu.read_with(cx, |m, _| {
        m.labels().iter().map(ToString::to_string).collect()
    });
    assert_eq!(labels.len(), all.len() + 1, "{labels:?}");
    assert!(labels.iter().any(|l| l == "Ada (Sales)"), "{labels:?}");
    let first_name = all[0].display_name.clone();
    assert_eq!(
        menu.read_with(cx, |m, _| m.selected_label().map(|l| l.to_string())),
        Some(if first_name.is_empty() {
            all[0].email.clone()
        } else {
            first_name
        })
    );

    // Same account: only From, Reply-To and the signature change.
    keys(cx, "down enter");
    assert!(composer.read_with(cx, |c, _| c.from_menu().is_none()));
    let draft = draft_of(&composer, cx);
    assert_eq!(draft.account_id, all[0].id);
    assert_eq!(draft.from.as_ref().unwrap().email, sales.email);
    assert_eq!(
        draft.from.as_ref().unwrap().name.as_deref(),
        Some("Ada (Sales)")
    );
    assert_eq!(draft.reply_to.as_ref().unwrap().email, "team@demo.example");
    assert!(draft.body.ends_with("The sales team"), "{:?}", draft.body);

    // The draft remembers it: closed and opened again, it is still the alias.
    type_text(cx, "kenji@studio.example");
    keys(cx, "tab");
    type_text(cx, "Price list");
    drop(composer);
    drop(menu);
    keys(cx, "escape");
    let saved = provider.list_drafts(AccountScope::All).unwrap().remove(0);
    assert_eq!(saved.from.as_ref().unwrap().email, sales.email);
    shell.update_in(cx, |shell, window, cx| {
        shell.open_composer(
            ComposeIntent::Edit {
                account: saved.account_id,
                draft: saved.id.clone(),
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();
    let composer = self::composer(cx);
    assert_eq!(
        composer
            .read_with(cx, |c, cx| c.from_identity(cx))
            .unwrap()
            .email,
        sales.email
    );

    // Sending uses that From and Reply-To.
    keys(cx, "cmd-enter");
    cx.run_until_parked();
    let sent = provider
        .list_threads(
            &rumomail_core::query::ThreadQuery::new(
                AccountScope::One(all[0].id),
                rumomail_core::query::MailboxView::label(rumomail_core::model::system_labels::SENT),
            ),
            &rumomail_core::query::PageRequest::top(10),
        )
        .unwrap()
        .threads
        .into_iter()
        .find(|t| t.subject == "Price list")
        .expect("the message was sent");
    let detail = provider.load_thread(&sent.key).unwrap();
    let message = &detail.messages.last().unwrap().message;
    assert_eq!(message.from.email, sales.email);
    assert_eq!(message.reply_to, vec![Address::bare("team@demo.example")]);
}

#[gpui::test]
fn picking_another_accounts_identity_moves_the_draft(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let all = accounts(&shell, cx);
    let _sales = add_sales_alias(&shell, &provider, cx);
    keys(cx, "c");
    let composer = composer(cx);
    type_text(cx, "kenji@studio.example");
    keys(cx, "tab");
    type_text(cx, "Moving");
    // primary, Sales, then the second account.
    keys(cx, "cmd-shift-f");
    keys(cx, "down down enter");
    let draft = draft_of(&composer, cx);
    assert_eq!(draft.account_id, all[1].id);
    assert_eq!(draft.from.as_ref().unwrap().email, all[1].email);
    assert_eq!(draft.subject, "Moving");
    let stored = provider.list_drafts(AccountScope::All).unwrap();
    assert!(
        stored.iter().all(|d| d.account_id == all[1].id),
        "the draft left the first account's Drafts"
    );
}

#[gpui::test]
fn replies_and_forwards_carry_headers_and_quotes(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let thread = cursor_thread(&shell, cx);
    let detail = provider.load_thread(&thread.key).unwrap();
    let last = &detail.messages.last().unwrap().message;

    keys(cx, "r");
    let reply = composer(cx);
    let draft = draft_of(&reply, cx);
    assert_eq!(draft.mode, ComposeMode::Reply);
    assert_eq!(draft.thread_id.as_ref(), Some(&thread.key.thread_id));
    assert!(draft.subject.starts_with("Re: "));
    assert!(draft.in_reply_to.is_some(), "In-Reply-To is set");
    assert!(!draft.references.is_empty(), "References is set");
    assert!(!draft.to.is_empty());
    let quoted = draft.quoted.clone().unwrap_or_default();
    assert!(
        quoted.contains("wrote:") && quoted.lines().any(|line| line.starts_with('>')),
        "the original is quoted: {quoted:?}"
    );
    // An untouched reply leaves nothing behind.
    drop(reply);
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
    assert!(provider.list_drafts(AccountScope::All).unwrap().is_empty());

    keys(cx, "a");
    let reply_all = composer(cx);
    let draft = draft_of(&reply_all, cx);
    assert_eq!(draft.mode, ComposeMode::ReplyAll);
    let me = accounts(&shell, cx)
        .into_iter()
        .find(|a| a.id == thread.key.account_id)
        .unwrap();
    assert!(
        draft
            .to
            .iter()
            .chain(&draft.cc)
            .all(|a| !a.email.eq_ignore_ascii_case(&me.email)),
        "reply-all does not write to yourself"
    );
    drop(reply_all);
    keys(cx, "escape");

    keys(cx, "f");
    let forward = composer(cx);
    let draft = draft_of(&forward, cx);
    assert_eq!(draft.mode, ComposeMode::Forward);
    assert!(draft.subject.starts_with("Fwd: "));
    assert!(draft.to.is_empty(), "a forward has no recipient yet");
    let quoted = draft.quoted.clone().unwrap_or_default();
    assert!(
        quoted.contains(&last.subject) || quoted.contains("Forwarded"),
        "{quoted:?}"
    );
    // The cursor starts in To for a forward.
    type_text(cx, "next@example.com");
    assert_eq!(
        forward.read_with(cx, |c, cx| c.to().read(cx).pending_text(cx).to_owned()),
        "next@example.com"
    );
    keys(cx, "escape");
}

#[gpui::test]
fn the_quoted_text_can_be_edited(cx: &mut TestAppContext) {
    let (_shell, _provider, cx) = open_shell(cx);
    keys(cx, "r");
    let reply = composer(cx);
    type_text(cx, "Thanks");
    let before = draft_of(&reply, cx);
    let quoted = before.quoted.clone().expect("a reply quotes the original");
    assert_eq!(before.body, "Thanks");

    keys(cx, "cmd-shift-e");
    let after = draft_of(&reply, cx);
    assert!(after.quoted.as_deref().unwrap_or_default().is_empty());
    assert!(after.body.starts_with("Thanks"));
    assert!(after.body.contains(quoted.lines().next().unwrap()));
    keys(cx, "cmd-shift-backspace");
}

#[gpui::test]
fn attachments_are_added_listed_and_removed(cx: &mut TestAppContext) {
    let (_shell, provider, cx) = open_shell(cx);
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes.txt");
    let chart = dir.path().join("chart.png");
    std::fs::write(&notes, b"remember the milk").unwrap();
    std::fs::write(&chart, [0x89, b'P', b'N', b'G', 0, 1, 2, 3]).unwrap();

    keys(cx, "c");
    let composer = composer(cx);
    composer.update_in(cx, |composer, _, cx| {
        composer.add_attachments(
            vec![notes.clone(), chart.clone(), dir.path().join("missing.bin")],
            cx,
        );
    });
    cx.run_until_parked();
    composer.read_with(cx, |composer, _| {
        let names: Vec<&str> = composer
            .attachments()
            .iter()
            .map(|a| a.filename.as_str())
            .collect();
        assert_eq!(names, ["notes.txt", "chart.png"]);
        assert_eq!(composer.attachments()[0].size, 17);
        assert_eq!(composer.attachments()[0].mime_type, "text/plain");
        assert_eq!(composer.attachments()[1].mime_type, "image/png");
        assert!(composer.error().is_some(), "the missing file is reported");
    });

    // The same file twice is one attachment.
    composer.update_in(cx, |composer, _, cx| {
        composer.add_attachments(vec![notes.clone()], cx);
    });
    cx.run_until_parked();
    assert_eq!(composer.read_with(cx, |c, _| c.attachments().len()), 2);

    cx.dispatch_action(RemoveLastAttachment);
    cx.run_until_parked();
    assert_eq!(composer.read_with(cx, |c, _| c.attachments().len()), 1);

    // An attachment alone is worth keeping as a draft.
    keys(cx, "escape");
    let drafts = provider.list_drafts(AccountScope::All).unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].attachments.len(), 1);
    assert_eq!(drafts[0].attachments[0].filename, "notes.txt");
}

#[gpui::test]
fn a_sent_message_can_be_taken_back(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    keys(cx, "c");
    type_text(cx, "someone@example.com");
    keys(cx, "tab");
    type_text(cx, "Plans");
    keys(cx, "tab");
    type_text(cx, "Shall we?");
    keys(cx, "cmd-enter");
    assert_eq!(overlay(&shell, cx), None, "sending closes the composer");
    assert!(toasts(&shell, cx).contains(&"Message sent".to_owned()));
    assert!(cx.update(|_, cx| send::pending_undo(cx)).is_some());
    assert!(provider.list_drafts(AccountScope::All).unwrap().is_empty());

    cx.dispatch_action(UndoSend);
    cx.run_until_parked();
    assert!(toasts(&shell, cx).contains(&"Sending cancelled".to_owned()));
    assert_eq!(
        overlay(&shell, cx),
        Some(OverlayKind::Composer),
        "the message is open for editing again"
    );
    let reopened = composer(cx);
    let draft = draft_of(&reopened, cx);
    assert_eq!(draft.subject, "Plans");
    assert_eq!(draft.to[0].email, "someone@example.com");
    assert!(draft.body.starts_with("Shall we?"));
    assert!(cx.update(|_, cx| send::pending_undo(cx)).is_none());
}

/// `z` undoes the last thing done, and that includes sending.
#[gpui::test]
fn z_takes_back_a_sent_message_before_anything_older(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    keys(cx, "s");
    let starred = cursor_thread(&shell, cx).starred;
    keys(cx, "c");
    type_text(cx, "someone@example.com");
    keys(cx, "tab");
    type_text(cx, "Plans");
    keys(cx, "cmd-enter");
    keys(cx, "z");
    assert!(toasts(&shell, cx).contains(&"Sending cancelled".to_owned()));
    assert_eq!(draft_of(&composer(cx), cx).subject, "Plans");
    assert_eq!(cursor_thread(&shell, cx).starred, starred);

    // Taken back once: the next `z` is for the star.
    keys(cx, "escape");
    keys(cx, "z");
    assert_ne!(cursor_thread(&shell, cx).starred, starred);
}

#[gpui::test]
fn discard_throws_the_draft_away(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    keys(cx, "c");
    type_text(cx, "someone@example.com");
    keys(cx, "tab");
    type_text(cx, "Never mind");
    cx.executor()
        .advance_clock(AUTOSAVE_DELAY + Duration::from_millis(100));
    cx.run_until_parked();
    assert_eq!(provider.list_drafts(AccountScope::All).unwrap().len(), 1);

    keys(cx, "cmd-shift-backspace");
    assert_eq!(overlay(&shell, cx), None);
    assert!(provider.list_drafts(AccountScope::All).unwrap().is_empty());
}

#[gpui::test]
fn a_saved_draft_can_be_opened_again(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    keys(cx, "c");
    type_text(cx, "someone@example.com");
    keys(cx, "tab");
    type_text(cx, "Half written");
    keys(cx, "escape");
    let saved = provider.list_drafts(AccountScope::All).unwrap().remove(0);

    shell.update_in(cx, |shell, window, cx| {
        shell.open_composer(
            ComposeIntent::Edit {
                account: saved.account_id,
                draft: saved.id.clone(),
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();
    let composer = composer(cx);
    let draft = draft_of(&composer, cx);
    assert_eq!(draft.id, saved.id);
    assert_eq!(draft.subject, "Half written");
    assert_eq!(draft.to[0].email, "someone@example.com");
    // Closing it unchanged neither duplicates nor deletes it.
    keys(cx, "escape");
    assert_eq!(provider.list_drafts(AccountScope::All).unwrap().len(), 1);
}

#[gpui::test]
fn a_composer_pops_out_into_its_own_window(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    keys(cx, "c");
    type_text(cx, "someone@example.com");
    keys(cx, "tab");
    type_text(cx, "Long one");
    let windows_before = cx.update(|_, cx| cx.windows().len());

    keys(cx, "cmd-shift-o");
    assert_eq!(overlay(&shell, cx), None, "the modal handed the draft over");
    assert_eq!(cx.update(|_, cx| cx.windows().len()), windows_before + 1);
    let popped = composer(cx);
    assert_eq!(
        popped.read_with(cx, |c, _| c.layout()),
        ComposerLayout::Window
    );
    let draft = draft_of(&popped, cx);
    assert_eq!(draft.subject, "Long one");
    assert_eq!(draft.to[0].email, "someone@example.com");

    // The main window is free for a second message.
    keys(cx, "c");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    assert_eq!(cx.update(|_, cx| send::open_composers(cx)).len(), 2);
}

#[gpui::test]
fn the_assistant_rewrites_the_body_on_request(cx: &mut TestAppContext) {
    let (_shell, _provider, cx) = open_shell(cx);
    keys(cx, "c");
    let composer = composer(cx);
    type_text(cx, "someone@example.com");
    keys(cx, "tab tab");
    type_text(cx, "please   send  the report");
    let before = draft_of(&composer, cx).body;

    cx.dispatch_action(rumomail_app::keymap::AiRewrite);
    cx.run_until_parked();
    let after = draft_of(&composer, cx).body;
    assert_ne!(after, before, "the rewrite replaced the text");
    assert_eq!(after, "please send the report");
    assert!(composer.read_with(cx, |c, _| c.error().is_none()));
}

// ---------------------------------------------------------------------------
// Round 3: rich text, links, titles, inline reply, send later
// ---------------------------------------------------------------------------

/// A new message with a recipient and a subject, the caret in the body.
fn start_message(cx: &mut VisualTestContext, subject: &str) -> Entity<Composer> {
    keys(cx, "c");
    let composer = composer(cx);
    type_text(cx, "someone@example.com");
    keys(cx, "tab");
    type_text(cx, subject);
    keys(cx, "tab");
    composer
}

fn body_of(composer: &Entity<Composer>, cx: &mut VisualTestContext) -> Entity<TextInput> {
    composer.read_with(cx, |composer, _| composer.body().clone())
}

#[gpui::test]
fn formatting_is_saved_as_a_document_and_survives_reopening(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let message = start_message(cx, "Plan");
    type_text(cx, "Hello team");
    let draft = draft_of(&message, cx);
    assert_eq!(draft.body, "Hello team");
    assert_eq!(draft.rich, None, "an unformatted message is plain text");
    assert_eq!(draft_html(&draft), None);
    cx.executor()
        .advance_clock(AUTOSAVE_DELAY + Duration::from_millis(100));
    cx.run_until_parked();
    assert_eq!(
        message.read_with(cx, |c, _| c.save_state().clone()),
        SaveState::Saved
    );

    // Bold alone is an edit worth saving, and the toolbar shows it.
    keys(cx, "alt-shift-left cmd-b");
    assert!(message.read_with(cx, |c, _| c.format_state().bold));
    assert_eq!(
        message.read_with(cx, |c, _| c.save_state().clone()),
        SaveState::Unsaved
    );
    keys(cx, "cmd-down enter");
    keys(cx, "cmd-b");
    type_text(cx, "first");
    keys(cx, "cmd-shift-7 enter");
    type_text(cx, "second");
    assert_eq!(
        message.read_with(cx, |c, _| c.format_state().block),
        BlockStyle::NumberedList
    );
    let draft = draft_of(&message, cx);
    assert_eq!(
        draft.body, "Hello team\n\n1. first\n2. second",
        "the plain mirror"
    );
    assert_eq!(
        draft_html(&draft).as_deref(),
        Some("<p>Hello <b>team</b></p><ol><li>first</li><li>second</li></ol>")
    );
    cx.executor()
        .advance_clock(AUTOSAVE_DELAY + Duration::from_millis(100));
    cx.run_until_parked();
    let stored = provider.list_drafts(AccountScope::All).unwrap().remove(0);
    assert_eq!(stored.rich, draft.rich);
    assert_eq!(stored.body, draft.body);

    // Reopened, the document is back in the editor, formatting included.
    drop(message);
    keys(cx, "escape");
    shell.update_in(cx, |shell, window, cx| {
        shell.open_composer(
            ComposeIntent::Edit {
                account: stored.account_id,
                draft: stored.id.clone(),
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();
    let reopened = composer(cx);
    let again = draft_of(&reopened, cx);
    assert_eq!(again.rich, stored.rich);
    assert_eq!(again.body, stored.body);
    assert_eq!(
        body_of(&reopened, cx).read_with(cx, |body, _| body.text().to_owned()),
        "Hello team\nfirst\nsecond",
        "list numbers are not characters in the editor"
    );
    // Nothing changed, so closing leaves the stored draft alone.
    keys(cx, "escape");
    let after = provider.list_drafts(AccountScope::All).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].rich, stored.rich);
}

#[gpui::test]
fn plain_text_mode_sends_no_formatting(cx: &mut TestAppContext) {
    let (_shell, _provider, cx) = open_shell(cx);
    let composer = start_message(cx, "Plain");
    type_text(cx, "item");
    keys(cx, "cmd-a cmd-b cmd-shift-8");
    assert!(draft_of(&composer, cx).rich.is_some());
    assert!(!composer.read_with(cx, |c, cx| c.is_plain_text(cx)));

    keys(cx, "cmd-shift-t");
    assert!(composer.read_with(cx, |c, cx| c.is_plain_text(cx)));
    assert!(!composer.read_with(cx, |c, _| c.format_state().formatting));
    let draft = draft_of(&composer, cx);
    assert_eq!(draft.rich, None);
    assert_eq!(draft.body, "- item", "the bullet is kept as a character");
    // Formatting keys and the link editor are off.
    keys(cx, "cmd-a cmd-b cmd-shift-u");
    assert_eq!(draft_of(&composer, cx).rich, None);
    assert!(composer.read_with(cx, |c, _| c.link_input().is_none()));

    // Back on: formatting works again; the text is what it was.
    keys(cx, "cmd-shift-t");
    assert!(!composer.read_with(cx, |c, cx| c.is_plain_text(cx)));
    assert_eq!(draft_of(&composer, cx).body, "- item");
    keys(cx, "cmd-a cmd-i");
    assert_eq!(
        draft_html(&draft_of(&composer, cx)).as_deref(),
        Some("<p><i>- item</i></p>")
    );
    keys(cx, "cmd-shift-backspace");
}

#[gpui::test]
fn links_are_edited_in_a_popover(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let composer = start_message(cx, "Link");
    type_text(cx, "read the docs");
    keys(cx, "alt-shift-left cmd-shift-u");
    let field = composer
        .read_with(cx, |c, _| c.link_input().cloned())
        .expect("the link popover is open");
    assert_eq!(field.read_with(cx, |field, _| field.text().to_owned()), "");

    // Something a link must not point to is refused and stays editable.
    type_text(cx, "javascript:alert(1)");
    keys(cx, "enter");
    assert!(composer.read_with(cx, |c, _| c.link_input().is_some()));
    assert_eq!(draft_of(&composer, cx).rich, None);

    // A bare host is completed.
    keys(cx, "cmd-a");
    type_text(cx, "example.com/docs");
    keys(cx, "enter");
    assert!(composer.read_with(cx, |c, _| c.link_input().is_none()));
    assert_eq!(
        draft_html(&draft_of(&composer, cx)).as_deref(),
        Some("<p>read the <a href=\"https://example.com/docs\">docs</a></p>")
    );
    assert!(composer.read_with(cx, |c, _| c.format_state().link));

    // The caret is back in the body, at the link: the popover now edits it.
    type_text(cx, "!");
    assert_eq!(draft_of(&composer, cx).body, "read the docs!");
    keys(cx, "left cmd-shift-u");
    let field = composer
        .read_with(cx, |c, _| c.link_input().cloned())
        .expect("the popover opens for the existing link");
    assert_eq!(
        field.read_with(cx, |field, _| field.text().to_owned()),
        "https://example.com/docs"
    );
    // `escape` closes only the popover.
    keys(cx, "escape");
    assert!(composer.read_with(cx, |c, _| c.link_input().is_none()));
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    assert!(draft_of(&composer, cx).rich.is_some());

    // Emptying the field removes the link.
    keys(cx, "cmd-shift-u cmd-a backspace enter");
    assert_eq!(draft_of(&composer, cx).rich, None);
    assert_eq!(draft_of(&composer, cx).body, "read the docs!");
    keys(cx, "cmd-shift-backspace");
}

#[gpui::test]
fn an_edited_quote_becomes_quote_lines(cx: &mut TestAppContext) {
    let (_shell, _provider, cx) = open_shell(cx);
    keys(cx, "r");
    let reply = composer(cx);
    type_text(cx, "Thanks");
    keys(cx, "cmd-a cmd-b");
    let quoted = draft_of(&reply, cx).quoted.expect("a reply quotes");
    // Untouched, the quote is sent below the text: the attribution, then
    // the original in a cite blockquote.
    let html = draft_html(&draft_of(&reply, cx)).unwrap();
    assert!(html.starts_with("<p><b>Thanks</b></p><p>On "), "{html}");
    assert!(
        html.contains("wrote:</p><blockquote type=\"cite\"><p>"),
        "{html}"
    );

    keys(cx, "cmd-shift-e");
    let draft = draft_of(&reply, cx);
    assert_eq!(draft.quoted.as_deref().unwrap_or_default(), "");
    let document = draft.rich.clone().expect("formatted");
    let quote_lines = quoted.lines().filter(|line| line.starts_with('>')).count();
    assert!(quote_lines > 0);
    assert_eq!(
        document
            .blocks
            .iter()
            .filter(|block| matches!(block, BodyBlock::Quote { .. }))
            .count(),
        quote_lines,
        "every quoted line is a quote line"
    );
    // The words of the original are all still there, in order.
    let words = |text: &str| -> Vec<String> {
        text.split_whitespace()
            .filter(|word| *word != ">")
            .map(|word| word.trim_start_matches('>').to_owned())
            .filter(|word| !word.is_empty())
            .collect()
    };
    assert_eq!(words(&draft.body), words(&format!("Thanks {quoted}")));
    assert!(draft.body.starts_with("Thanks\n\n"));
    // What was written keeps its formatting, and the caret its place.
    assert!(
        draft_html(&draft)
            .unwrap()
            .starts_with("<p><b>Thanks</b></p>")
    );
    type_text(cx, "!");
    assert!(draft_of(&reply, cx).body.starts_with("Thanks!\n\n"));
    keys(cx, "cmd-shift-backspace");
}

#[gpui::test]
fn the_title_follows_the_subject(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    keys(cx, "c");
    let fresh = composer(cx);
    assert_eq!(fresh.read_with(cx, |c, cx| c.title(cx)), "New message");
    type_text(cx, "someone@example.com");
    keys(cx, "tab tab");
    type_text(cx, "text");
    assert_eq!(
        fresh.read_with(cx, |c, cx| c.title(cx)),
        "Draft",
        "no longer a new message once something is written"
    );
    keys(cx, "shift-tab");
    type_text(cx, "Quarterly numbers");
    assert_eq!(
        fresh.read_with(cx, |c, cx| c.title(cx)),
        "Quarterly numbers"
    );
    drop(fresh);
    keys(cx, "escape");

    // A reopened draft is titled by its subject, in the modal and popped out.
    let saved = provider.list_drafts(AccountScope::All).unwrap().remove(0);
    shell.update_in(cx, |shell, window, cx| {
        shell.open_composer(
            ComposeIntent::Edit {
                account: saved.account_id,
                draft: saved.id.clone(),
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();
    let reopened = composer(cx);
    assert_eq!(
        reopened.read_with(cx, |c, cx| c.title(cx)),
        "Quarterly numbers"
    );
    drop(reopened);
    keys(cx, "cmd-shift-o");
    let popped = composer(cx);
    assert_eq!(
        popped.read_with(cx, |c, cx| c.title(cx)),
        "Quarterly numbers"
    );

    // A reply is titled by its subject too.
    keys(cx, "r");
    let open = cx.update(|_, cx| send::open_composers(cx));
    let reply = open
        .iter()
        .find(|c| c.read_with(cx, |c, _| c.layout()) == ComposerLayout::Modal)
        .expect("the reply is open")
        .clone();
    assert!(reply.read_with(cx, |c, cx| c.title(cx)).starts_with("Re: "));
}

#[gpui::test]
fn an_inline_reply_starts_compact_and_pops_out(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let thread = cursor_thread(&shell, cx);
    let intent = ComposeIntent::Respond {
        thread: thread.key.clone(),
        mode: ComposeMode::Reply,
    };
    // What the reader does to dock a reply under the conversation.
    hang_guard::arm();
    let (inline, cx) = cx.add_window_view(|window, cx| Composer::inline(intent, window, cx));
    cx.run_until_parked();
    assert_eq!(
        inline.read_with(cx, |c, _| c.layout()),
        ComposerLayout::Inline
    );
    assert!(inline.read_with(cx, |c, _| c.header_collapsed()));
    assert!(inline.read_with(cx, |c, _| c.is_ready()));

    // Typing goes straight into the body; formatting works there.
    type_text(cx, "On it");
    keys(cx, "cmd-a cmd-i");
    let draft = draft_of(&inline, cx);
    assert_eq!(draft.body, "On it");
    assert_eq!(draft.mode, ComposeMode::Reply);
    assert!(!draft.to.is_empty());
    assert!(
        draft_html(&draft)
            .unwrap()
            .starts_with("<p><i>On it</i></p>")
    );

    // `cmd-shift-c` shows the header fields, focus in To.
    keys(cx, "cmd-shift-c");
    assert!(!inline.read_with(cx, |c, _| c.header_collapsed()));
    type_text(cx, "extra@example.com");
    assert_eq!(
        inline.read_with(cx, |c, cx| c.to().read(cx).pending_text(cx).to_owned()),
        "extra@example.com"
    );

    // Pop out: the same draft, formatting included, in its own window.
    let before = cx.update(|_, cx| cx.windows().len());
    keys(cx, "cmd-shift-o");
    assert_eq!(cx.update(|_, cx| cx.windows().len()), before + 1);
    let popped = cx
        .update(|_, cx| send::open_composers(cx))
        .into_iter()
        .find(|c| c.read_with(cx, |c, _| c.layout()) == ComposerLayout::Window)
        .expect("a composer window opened");
    let moved = popped.read_with(cx, |c, cx| c.draft_lenient(cx).expect("ready"));
    assert_eq!(moved.id, draft.id);
    assert_eq!(moved.rich, draft.rich);
    assert!(moved.to.iter().any(|a| a.email == "extra@example.com"));
}

#[gpui::test]
fn send_later_needs_a_sendable_message_and_a_readable_time(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    keys(cx, "c");
    let composer = composer(cx);
    // Without a recipient there is nothing to schedule.
    keys(cx, "cmd-shift-enter");
    assert!(composer.read_with(cx, |c, _| c.send_later_picker().is_none()));
    assert!(composer.read_with(cx, |c, _| c.error().is_some()));

    type_text(cx, "someone@example.com");
    keys(cx, "tab");
    type_text(cx, "Later");
    keys(cx, "tab");
    type_text(cx, "See you then");
    keys(cx, "cmd-shift-enter");
    let picker = composer
        .read_with(cx, |c, _| c.send_later_picker().cloned())
        .expect("the picker is open");

    // Presets first; the arrow keys walk them.
    let first = picker
        .read_with(cx, |p, cx| p.choice(cx))
        .expect("a preset");
    keys(cx, "down");
    let second = picker
        .read_with(cx, |p, cx| p.choice(cx))
        .expect("a preset");
    assert!(second > first);
    keys(cx, "up");
    assert_eq!(picker.read_with(cx, |p, cx| p.choice(cx)), Some(first));
    assert!(first > Timestamp::now());

    // Typing replaces the presets with the time that was read.
    type_text(cx, "soon");
    assert!(matches!(
        picker.read_with(cx, |p, cx| p.typed(cx)),
        Typed::Problem(_)
    ));
    keys(cx, "enter");
    assert!(
        composer.read_with(cx, |c, _| c.send_later_picker().is_some()),
        "nothing is scheduled for a time that cannot be read"
    );
    keys(cx, "cmd-a");
    type_text(cx, "in 2 hours");
    let typed = picker.read_with(cx, |p, cx| p.choice(cx)).expect("read");
    let two_hours = Timestamp::now().plus(Duration::from_secs(2 * 3600));
    assert!(typed.since(two_hours) < Duration::from_secs(5));
    assert!(two_hours.since(typed) < Duration::from_secs(5));

    // `escape` closes the picker only, and the caret is back in the body.
    keys(cx, "escape");
    assert!(composer.read_with(cx, |c, _| c.send_later_picker().is_none()));
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    type_text(cx, ".");
    assert_eq!(draft_of(&composer, cx).body, "See you then.");

    // The in-memory sample provider cannot schedule: the refusal is shown
    // and the message stays open, nothing is lost or sent.
    keys(cx, "cmd-shift-enter enter");
    assert!(composer.read_with(cx, |c, _| c.send_later_picker().is_none()));
    let error = composer.read_with(cx, |c, _| c.error().map(str::to_owned));
    assert!(
        error
            .as_deref()
            .is_some_and(|e| e.starts_with("Could not schedule")),
        "{error:?}"
    );
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    assert!(!composer.read_with(cx, |c, _| c.is_sending()));
    assert!(
        provider
            .list_mutations(AccountScope::All)
            .unwrap()
            .iter()
            .all(|entry| !entry.mutation.is_send())
    );
    keys(cx, "cmd-shift-backspace");
}

/// Open a composer in a window of its own (the app's `open_window`) and
/// return it with a context that types into that window.
fn open_composer_window(
    cx: &mut TestAppContext,
    intent: ComposeIntent,
) -> (Entity<Composer>, VisualTestContext) {
    cx.update(|cx| rumomail_app::ui::composer::open_window(intent, cx));
    cx.run_until_parked();
    let handle = cx.update(|cx| {
        cx.windows()
            .into_iter()
            .rev()
            .find(|window| window.downcast::<Composer>().is_some())
            .expect("a composer window opened")
    });
    let composer = handle
        .downcast::<Composer>()
        .unwrap()
        .entity(cx)
        .expect("the window shows a composer");
    let window_cx = VisualTestContext::from_window(handle, cx);
    window_cx.run_until_parked();
    (composer, window_cx)
}

/// Send later against the real service, store and outbox (mock Gmail).
#[gpui::test]
fn a_scheduled_message_is_reopened_edited_and_put_back(cx: &mut TestAppContext) {
    use stack::{HOME, Stack};
    let dir = tempfile::tempdir().unwrap();
    let mock = Stack::mock(0);
    let stack = Stack::open(&mock, dir.path(), |_| {});
    let account = stack.sign_in(HOME);
    let service = stack.service().clone();
    let scheduled =
        |service: &rumomail_gmail::GmailService| service.list_scheduled(AccountScope::All).unwrap();
    cx.update(|cx| {
        AppState::install(stack.backend.services(), cx);
        app::init(&LaunchOptions::default(), cx);
    });
    // Windows come and go in this test; this context outlives them.
    let mut app = cx.clone();

    // Write a formatted message and schedule it with the picker.
    let intent = ComposeIntent::New {
        account: account.id,
    };
    hang_guard::arm();
    let (composer, cx) = cx.add_window_view(|window, cx| {
        Composer::with_layout(intent, ComposerLayout::Window, window, cx)
    });
    cx.run_until_parked();
    type_text(cx, "ada@example.com");
    keys(cx, "tab");
    type_text(cx, "Later");
    keys(cx, "tab");
    type_text(cx, "See you then");
    keys(cx, "alt-shift-left cmd-b");
    let draft = draft_of(&composer, cx);
    assert!(scheduled(&service).is_empty());
    keys(cx, "cmd-shift-enter");
    type_text(cx, "in 2 hours");
    keys(cx, "enter");
    let entries = scheduled(&service);
    assert_eq!(entries.len(), 1, "one message is on the schedule");
    assert_eq!(entries[0].draft_id, draft.id);
    let due = entries[0].send_at;
    let two_hours = Timestamp::now().plus(Duration::from_secs(2 * 3600));
    assert!(due.since(two_hours) < Duration::from_secs(10));
    assert!(two_hours.since(due) < Duration::from_secs(10));
    drop(composer);
    app.run_until_parked();
    assert!(
        app.update(|cx| send::open_composers(cx)).is_empty(),
        "the composer closed"
    );
    let stored = stack
        .store()
        .get_draft(account.id, &draft.id)
        .unwrap()
        .expect("the draft waits in Drafts");
    assert_eq!(stored.rich, draft.rich, "formatting is stored with it");
    assert!(
        mock.messages(HOME).iter().all(|m| !m.has_label("SENT")),
        "nothing has been sent"
    );

    // Reopen it: it is off the schedule while it is edited.
    let edit = ComposeIntent::Edit {
        account: account.id,
        draft: draft.id.clone(),
    };
    let (reopened, mut window_cx) = open_composer_window(&mut app, edit.clone());
    let cx = &mut window_cx;
    assert_eq!(reopened.read_with(cx, |c, _| c.scheduled_for()), Some(due));
    assert!(
        scheduled(&service).is_empty(),
        "it cannot leave half-edited"
    );
    assert_eq!(reopened.read_with(cx, |c, cx| c.title(cx)), "Later");
    assert_eq!(
        draft_of(&reopened, cx).rich,
        draft.rich,
        "the formatting came back"
    );

    // Edit and close: back on the schedule for the same time, with the edit.
    reopened.update_in(cx, |c, window, cx| {
        let body = c.body().clone();
        body.update(cx, |body, cx| {
            let end = body.text().len();
            body.set_selection(end..end, cx);
            body.focus(window, cx);
        });
    });
    type_text(cx, " at noon");
    let edited = draft_of(&reopened, cx);
    assert_eq!(edited.body, "See you then at noon");
    cx.dispatch_action(rumomail_app::keymap::Cancel);
    cx.run_until_parked();
    let entries = scheduled(&service);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].send_at, due);
    assert_eq!(entries[0].draft_id, draft.id);
    let stored = stack
        .store()
        .get_draft(account.id, &draft.id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.body, "See you then at noon");

    // Reopen and take it off the schedule for good: it stays a draft.
    let (again, mut window_cx) = open_composer_window(&mut app, edit.clone());
    let cx = &mut window_cx;
    assert_eq!(again.read_with(cx, |c, _| c.scheduled_for()), Some(due));
    cx.dispatch_action(KeepUnscheduled);
    cx.run_until_parked();
    assert_eq!(again.read_with(cx, |c, _| c.scheduled_for()), None);
    cx.dispatch_action(rumomail_app::keymap::Cancel);
    cx.run_until_parked();
    assert!(scheduled(&service).is_empty());
    assert!(
        stack
            .store()
            .get_draft(account.id, &draft.id)
            .unwrap()
            .is_some()
    );
    assert!(mock.messages(HOME).iter().all(|m| !m.has_label("SENT")));
    // The times read the way the user is told them.
    assert!(describe(due, local_clock()).contains(':'));
}

// ---------------------------------------------------------------------------
// A3: mailto links
// ---------------------------------------------------------------------------

#[gpui::test]
fn a_mailto_link_opens_a_prefilled_composer_and_sends_nothing(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let all = accounts(&shell, cx);
    let from = all.last().unwrap().clone();
    let sent_before = provider
        .count_threads(&rumomail_core::query::ThreadQuery::new(
            AccountScope::All,
            rumomail_core::query::MailboxView::Label(rumomail_core::LabelId::new(
                rumomail_core::system_labels::SENT,
            )),
        ))
        .unwrap();
    let opened = cx.update(|window, cx| {
        rumomail_app::ui::composer::open_mailto(
            "mailto:ada@example.com?cc=bob@example.com&bcc=eve@example.com\
             &subject=Hello%20there&body=Line%201%0D%0ALine%202&x-mailer=ignored",
            Some(&from.email),
            window,
            cx,
        )
    });
    assert!(opened);
    cx.run_until_parked();
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    let draft = draft_of(&composer(cx), cx);
    assert_eq!(
        draft.account_id, from.id,
        "written from the receiving account"
    );
    let emails = |list: &[rumomail_core::Address]| -> Vec<String> {
        list.iter().map(|a| a.email.clone()).collect()
    };
    assert_eq!(emails(&draft.to), ["ada@example.com"]);
    assert_eq!(emails(&draft.cc), ["bob@example.com"]);
    assert_eq!(emails(&draft.bcc), ["eve@example.com"]);
    assert_eq!(draft.subject, "Hello there");
    assert!(draft.body.contains("Line 1\nLine 2"), "{:?}", draft.body);
    // Nothing went out.
    let sent_after = provider
        .count_threads(&rumomail_core::query::ThreadQuery::new(
            AccountScope::All,
            rumomail_core::query::MailboxView::Label(rumomail_core::LabelId::new(
                rumomail_core::system_labels::SENT,
            )),
        ))
        .unwrap();
    assert_eq!(sent_after, sent_before);
    keys(cx, "escape");

    // Header injection and other hostile links are refused outright.
    for hostile in [
        "mailto:a@example.com?subject=Hi%0D%0ABcc:%20evil@example.com",
        "mailto:a@example.com%0ABcc:evil@example.com",
        "https://example.com/",
    ] {
        let opened = cx.update(|window, cx| {
            rumomail_app::ui::composer::open_mailto(hostile, None, window, cx)
        });
        assert!(!opened, "{hostile} is refused");
    }
}

// ---- replying to long HTML-only mail: the quote and the scrolling column ----

/// The corpus mail of this kind: a long multilingual notification with an
/// HTML part only.
const MULTILINGUAL_HTML_ONLY: &str = "25-multilingual-notice-html-only.eml";

fn corpus_body(name: &str) -> rumomail_core::MessageBody {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mail_corpus")
        .join(name);
    let raw = std::fs::read(path).unwrap();
    let parsed = rumomail_gmail::mime::parse_rfc822(&raw).unwrap();
    assert!(parsed.body.plain.is_none(), "the sample is HTML only");
    parsed.body
}

/// Reply to the cursor thread's newest message after giving it `body`.
fn reply_to_body(
    shell: &Entity<Shell>,
    provider: &DemoProvider,
    body: &rumomail_core::MessageBody,
    cx: &mut VisualTestContext,
) -> Entity<Composer> {
    let thread = cursor_thread(shell, cx);
    let detail = provider.load_thread(&thread.key).unwrap();
    let last = detail.messages.last().unwrap().message.id.clone();
    provider
        .put_body(thread.key.account_id, &last, body)
        .unwrap();
    keys(cx, "r");
    composer(cx)
}

/// Draw the window again (and once more for what the first frame asked
/// for, such as scrolling the caret into view).
fn redraw(cx: &mut VisualTestContext) {
    for _ in 0..3 {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
}

#[gpui::test]
fn a_reply_to_long_html_only_mail_quotes_its_paragraphs(cx: &mut TestAppContext) {
    use rumomail_app::ui::composer::{QUOTE_FOLD_LINES, QuoteBody};
    use rumomail_core::quote::QuoteBlock;
    let (shell, provider, cx) = open_shell(cx);
    let reply = reply_to_body(&shell, &provider, &corpus_body(MULTILINGUAL_HTML_ONLY), cx);
    let draft = draft_of(&reply, cx);
    let quoted = draft.quoted.clone().expect("a reply quotes the original");
    let mut lines = quoted.lines();
    let attribution = lines.next().unwrap();
    assert!(
        attribution.starts_with("On ") && attribution.ends_with("wrote:"),
        "{attribution}"
    );
    // Plain text (and the text part): `>` on every line, paragraphs apart,
    // the sender's line breaks kept.
    let cited: Vec<&str> = lines.collect();
    assert!(cited.iter().all(|line| line.starts_with('>')), "{quoted}");
    for expected in [
        "> Hello,",
        "> What is changing:",
        "> - The payment schedule moves from monthly to every two weeks.",
        "> Thank you,",
        "> The Appstore Team",
        "> 開発者の皆様",
        "> 主な変更点:",
        "> 尊敬的开发者：",
    ] {
        assert!(cited.contains(&expected), "{expected:?} in {quoted}");
    }
    let paragraph_breaks = cited.iter().filter(|line| **line == ">").count();
    assert!(paragraph_breaks >= 15, "paragraphs stay apart: {quoted}");
    assert!(
        quoted.contains("> Hello,\n>\n> We are writing"),
        "a blank quoted line between paragraphs: {quoted}"
    );

    // Formatted, the quote is shown as paragraphs without `>` markers,
    // folded at first because it is long.
    assert!(QUOTE_FOLD_LINES < cited.len());
    let view = reply.read_with(cx, |c, cx| c.quote_view(cx)).unwrap();
    assert!(view.long && view.collapsed);
    assert_eq!(view.body, QuoteBody::Hidden);
    assert_eq!(view.head, [attribution]);
    keys(cx, "cmd-alt-e");
    let view = reply.read_with(cx, |c, cx| c.quote_view(cx)).unwrap();
    assert!(!view.collapsed);
    let QuoteBody::Rich(blocks) = view.body else {
        panic!("formatted quote: {:?}", view.body);
    };
    let [QuoteBlock::Cited(paragraphs)] = blocks.as_slice() else {
        panic!("one cited original: {blocks:?}");
    };
    let shown: Vec<&Vec<String>> = paragraphs
        .iter()
        .map(|block| match block {
            QuoteBlock::Paragraph(lines) => lines,
            other => panic!("only paragraphs: {other:?}"),
        })
        .collect();
    assert!(shown.len() >= 15, "{shown:?}");
    assert!(
        shown
            .iter()
            .flat_map(|p| p.iter())
            .all(|line| !line.starts_with('>')),
        "no `>` markers in the formatted quote: {shown:?}"
    );
    assert!(shown.iter().any(|p| p.as_slice() == ["Hello,"]));
    assert!(
        shown
            .iter()
            .any(|p| p.first().map(String::as_str) == Some("What is changing:") && p.len() == 4),
        "line breaks inside a paragraph are kept: {shown:?}"
    );
    // Folding again; the whole quote is sent either way.
    keys(cx, "cmd-alt-e");
    assert!(reply.read_with(cx, |c, _| c.quote_collapsed()));
    assert_eq!(
        draft_of(&reply, cx).quoted.as_deref(),
        Some(quoted.as_str())
    );

    // The HTML part: the attribution, then the original in a cite
    // blockquote, paragraph by paragraph.
    type_text(cx, "Noted");
    keys(cx, "cmd-a cmd-b");
    let draft = draft_of(&reply, cx);
    let html = draft_html(&draft).unwrap();
    assert!(
        html.contains("wrote:</p><blockquote type=\"cite\"><p>"),
        "{html}"
    );
    assert!(html.contains("<p>Hello,</p>"), "{html}");
    assert!(
        html.contains("<p>Thank you,<br>The Appstore Team</p>"),
        "{html}"
    );
    let (_, cited_html) = html.split_once("<blockquote").unwrap();
    assert!(
        !cited_html.contains("&gt;"),
        "no markers in the HTML: {html}"
    );
    assert!(!html.contains("<pre>"), "{html}");
    // The text part of the message as it is sent: `>` on every line.
    let raw =
        rumomail_gmail::mime::build_rfc822(&draft, &rumomail_core::Address::bare("me@example.com"))
            .unwrap();
    let sent = rumomail_gmail::mime::parse_rfc822(&raw).unwrap().body;
    let text = sent.plain.expect("a text part");
    let text = text.replace("\r\n", "\n");
    let (written, quote) = text.split_once("wrote:\n").expect("the attribution");
    assert!(written.starts_with("Noted"), "{text}");
    assert!(
        quote.trim_end().lines().all(|line| line.starts_with('>')),
        "{text}"
    );
    assert!(quote.contains("> Hello,\n>\n> We are writing"), "{text}");
    assert!(sent.html.unwrap().contains("<blockquote type=\"cite\">"));

    // Plain-text mode shows exactly the lines that are sent.
    keys(cx, "cmd-shift-t cmd-alt-e");
    let view = reply.read_with(cx, |c, cx| c.quote_view(cx)).unwrap();
    let QuoteBody::Plain(text) = view.body else {
        panic!("plain quote: {:?}", view.body);
    };
    assert!(text.lines().all(|line| line.starts_with('>')), "{text}");
    assert_eq!(text.lines().count(), cited.len());
    keys(cx, "cmd-shift-backspace");
}

#[gpui::test]
fn the_reply_area_is_a_few_lines_above_the_quote(cx: &mut TestAppContext) {
    use rumomail_app::ui::composer::REPLY_ROWS;
    let (shell, provider, cx) = open_shell(cx);
    let reply = reply_to_body(&shell, &provider, &corpus_body(MULTILINGUAL_HTML_ONLY), cx);
    redraw(cx);
    let rows = body_of(&reply, cx).read_with(cx, |input, _| input.min_rows_value());
    assert_eq!(rows, REPLY_ROWS);
    // The quote starts right below those lines, inside the scrolling
    // column, not under a page of empty space.
    let (column, caret) = reply.read_with(cx, |c, cx| {
        (
            c.body_scroll().bounds(),
            c.body().read(cx).caret_bounds().expect("painted"),
        )
    });
    let below_caret = column.bottom() - caret.bottom();
    assert!(
        below_caret > caret.size.height * 8.,
        "most of the column is left for the quote: {column:?} {caret:?}"
    );
    drop(reply);
    keys(cx, "escape");

    // A new message still gets a full page to write on.
    keys(cx, "c");
    let fresh = composer(cx);
    let rows = body_of(&fresh, cx).read_with(cx, |input, _| input.min_rows_value());
    assert!(rows > REPLY_ROWS * 3, "{rows}");
    keys(cx, "escape");
}

#[gpui::test]
fn the_body_and_quote_scroll_with_the_wheel_and_the_caret(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let reply = reply_to_body(&shell, &provider, &corpus_body(MULTILINGUAL_HTML_ONLY), cx);
    keys(cx, "cmd-alt-e");
    redraw(cx);
    let handle = reply.read_with(cx, |c, _| c.body_scroll().clone());
    assert!(
        handle.max_offset().y > gpui::px(100.),
        "the expanded quote is taller than the column: {:?}",
        handle.max_offset()
    );
    assert_eq!(handle.offset().y, gpui::px(0.));

    // The wheel (or trackpad) over the column scrolls it.
    let column = handle.bounds();
    cx.simulate_event(gpui::ScrollEvent {
        position: column.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(-240.))),
        ..Default::default()
    });
    redraw(cx);
    assert!(
        handle.offset().y < gpui::px(-100.),
        "scrolled down: {:?}",
        handle.offset()
    );

    // Typing at the top brings the caret back into view...
    type_text(cx, "Thanks");
    redraw(cx);
    let caret = |cx: &mut VisualTestContext| {
        reply.read_with(cx, |c, cx| c.body().read(cx).caret_bounds().unwrap())
    };
    let column = handle.bounds();
    let at = caret(cx);
    assert!(
        at.top() >= column.top() && at.bottom() <= column.bottom(),
        "the caret is in view: {at:?} in {column:?}"
    );
    // ...and a body longer than the column keeps the caret at its end in
    // view as it grows, scrolling past the top.
    for _ in 0..30 {
        keys(cx, "enter");
        type_text(cx, "more");
    }
    redraw(cx);
    let column = handle.bounds();
    let at = caret(cx);
    assert!(handle.offset().y < gpui::px(0.), "{:?}", handle.offset());
    assert!(
        at.top() >= column.top() && at.bottom() <= column.bottom() + gpui::px(1.),
        "the caret at the end is in view: {at:?} in {column:?}"
    );
    // Keyboard motion: back to the start of the text scrolls up again.
    keys(cx, "cmd-up");
    redraw(cx);
    let column = handle.bounds();
    let at = caret(cx);
    assert!(
        at.top() >= column.top() - gpui::px(1.) && at.bottom() <= column.bottom(),
        "the caret at the start is in view: {at:?} in {column:?}"
    );
    keys(cx, "cmd-shift-backspace");
}

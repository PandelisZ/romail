//! The composer, driven by keystrokes through the shell against the
//! in-memory demo provider.

use gpui::{Entity, TestAppContext, VisualTestContext};
use romail_app::app::{self, LaunchOptions};
use romail_app::demo::{DemoAi, DemoProvider};
use romail_app::state::{AppState, Services};
use romail_app::ui::composer::send::{self, RemoveLastAttachment, UndoSend};
use romail_app::ui::composer::{
    AUTOSAVE_DELAY, ComposeIntent, Composer, ComposerLayout, SaveState,
};
use romail_app::ui::shell::{OverlayKind, Shell};
use romail_core::query::AccountScope;
use romail_core::service::MailService;
use romail_core::store::MailStore;
use romail_core::{Account, ComposeMode, Draft, ThreadSummary};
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
fn known_contact(provider: &DemoProvider) -> romail_core::Address {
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
    keys(cx, "cmd-shift-f");
    let second = composer.read_with(cx, |c, _| c.from_account()).unwrap();
    assert_ne!(first, second);
    let draft = draft_of(&composer, cx);
    assert_eq!(draft.account_id, second);
    assert!(draft.body.starts_with("Hello"), "{:?}", draft.body);
    assert!(draft.body.ends_with("Second signature"), "{:?}", draft.body);
    assert!(!draft.body.contains("First signature"));

    // A reply stays with the account that received the mail.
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
    keys(cx, "cmd-shift-f");
    assert_eq!(
        reply.read_with(cx, |c, _| c.from_account()),
        Some(thread.key.account_id),
        "a reply cannot change accounts"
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

    cx.dispatch_action(romail_app::keymap::AiRewrite);
    cx.run_until_parked();
    let after = draft_of(&composer, cx).body;
    assert_ne!(after, before, "the rewrite replaced the text");
    assert_eq!(after, "please send the report");
    assert!(composer.read_with(cx, |c, _| c.error().is_none()));
}
